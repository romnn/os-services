//! Serves a viewer directly over the network, without a KVM: the screen as
//! WebRTC video, with its sound. The service takes the place of a JetKVM, so a
//! viewer connects to it the same way, once the two know each other (`pairing`).
//!
//! One thread accepts connections so that a new arrival cannot hold up
//! the current viewer. One owns the network connection
//! of the viewer (`viewer`), one the capture and its encoder (`video`), one
//! enters keyboard and mouse input (`input`), one reads and writes the
//! clipboard (`clipboard`), one writes the files that the viewer drops
//! (`files`), one can send what the user copied (`copied`), one lists the displays
//! for the viewer (`displays`), and one looks whether the viewer may still
//! stay (`pairing::watch`). On a system where the service can, one more
//! captures the sound (`sound`), one tracks the pointer (`pointer`), and on
//! macOS one gives programs the viewer's microphone (`microphone`).
//! On a Mac, one passes the real microphone on while no viewer uses it.
//! On Linux, PipeWire has one thread for both directions (`pipewire`).
//! On Linux one asks the desktop to stay awake (`awake`). When
//! the viewer asks, a thread measures CPU usage (`load`). Each shell of the
//! viewer (`shells`) has threads of its own, and each connection has one
//! until it is a viewer's (`newcomer`). At the sign-in screen only the network,
//! video, input and pairing watch run.

mod access;
#[cfg(target_os = "linux")]
mod awake;
#[cfg(target_os = "linux")]
mod burst;
mod clipboard;
#[cfg(windows)]
mod com;
mod copied;
mod displays;
mod files;
mod input;
mod load;
#[cfg(target_os = "linux")]
pub mod logind;
#[cfg_attr(windows, expect(dead_code, reason = "Unix-only backend"))]
pub mod microphone;
mod newcomer;
pub mod pairing;
#[cfg(target_os = "macos")]
pub mod permissions;
#[cfg(target_os = "linux")]
pub(crate) mod pipewire;
mod pointer;
mod power;
#[cfg(target_os = "linux")]
mod pulse;
#[cfg(windows)]
mod screen;
mod shells;
mod signaling;
mod sound;
#[cfg(test)]
mod tests;
mod video;
mod viewer;

#[cfg(windows)]
use crate::supervisor::Service;
use access::{Look, Place};
use jetkvm_desktop_pairing::{service::PasswordTries, Name};
use mio::{
    net::{TcpListener, UdpSocket},
    Events, Interest, Poll, Registry, Token, Waker,
};
use newcomer::{Admission, Arrival, Line};
use pairing::{watch, Codes, Identities, Settings, Store};
use socket2::Type;
use std::{
    error::Error,
    io,
    net::{IpAddr, SocketAddr, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use viewer::{Audio, Desktop, Threads, Viewer};

/// The port without a port in the arguments. Viewers look for the service here.
const PORT: u16 = 8080;
/// How long to wait before the service tries to listen again.
const RETRY: Duration = Duration::from_secs(1);
/// How many connections can wait to be taken.
const BACKLOG: i32 = 16;
/// How many connections there can be at each door that are not a viewer's yet, from
/// `accept` until the network thread has answered the offer. One more is closed.
const MOST_NEWCOMERS: usize = 8;
/// The longest that a thread waits before it looks for a shutdown.
const SHUTDOWN_POLL: Duration = Duration::from_millis(250);

/// What a run of the service is for, from its start to its end: it starts anew when
/// this changes. So one run never has to notice that a desktop came or went, and
/// keeps nothing of the one before.
///
/// Only desktop runs can accept pairing codes and start the threads in
/// [`Desktop`]. A run that starts at boot keeps the seat file that was
/// checked against logind's live sessions. A change stops input and capture
/// before the next check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stage {
    /// An ordinary service, started with the desktop.
    Ordinary,
    /// The service that starts with the computer, on its user's active desktop.
    #[cfg(target_os = "linux")]
    SignedIn(String),
    /// The sign-in screen, even if a desktop is still running behind it.
    /// No screen is available while another user is signed in.
    #[cfg(any(target_os = "linux", test))]
    SignIn(Option<String>),
    /// The macOS session that launchd stops when someone signs in.
    #[cfg(target_os = "macos")]
    LoginWindow,
}

impl Stage {
    pub(crate) fn has_desktop(&self) -> bool {
        match self {
            Self::Ordinary => true,
            #[cfg(target_os = "linux")]
            Self::SignedIn(_) => true,
            #[cfg(any(target_os = "linux", test))]
            Self::SignIn(_) => false,
            #[cfg(target_os = "macos")]
            Self::LoginWindow => false,
        }
    }
}

const WAKE: Token = Token(0);
const PACKETS: Token = Token(1);
const SIGNALS: Token = Token(2);
const CALLERS: Token = Token(3);

/// Serves viewers until the process is asked to stop: at `address` alone, or else
/// at this computer's address in its tailnet, and in its local network too if the
/// settings say so. While none is there, it waits. The service starts with the
/// desktop, which can be before the networks, and each of them can go, come back or
/// change the address at any time.
pub fn run(address: Option<SocketAddr>) -> Result<(), Box<dyn Error>> {
    run_until(address, Store::of_user()?, Stage::Ordinary, || false)
}

/// Does the same for one stage of the computer, until that `is_over`.
#[cfg(target_os = "linux")]
pub fn run_stage(stage: Stage, is_over: impl Fn() -> bool + Sync) -> Result<(), Box<dyn Error>> {
    run_until(None, Store::of_user()?, stage, is_over)
}

/// Serves known viewers with the selected account's identity at the login window.
#[cfg(target_os = "macos")]
pub fn run_login_window(
    store: Store,
    is_over: impl Fn() -> bool + Sync,
) -> Result<(), Box<dyn Error>> {
    run_until(None, store, Stage::LoginWindow, is_over)
}

fn run_until(
    address: Option<SocketAddr>,
    store: Store,
    stage: Stage,
    is_over: impl Fn() -> bool + Sync,
) -> Result<(), Box<dyn Error>> {
    if let Some(ip) = address.map(|address| address.ip()) {
        if !access::may_listen_on(ip) {
            return Err(format!("{ip} is not this computer's address in a tailnet").into());
        }
    }
    let settings = Settings::load(&store.settings);
    if settings.allow_terminal && stage.has_desktop() {
        eprintln!("direct: viewers can open a shell");
    }
    let shutdown = Arc::new(AtomicBool::new(false));
    let asked = shutdown.clone();
    ctrlc::set_handler(move || asked.store(true, Ordering::Relaxed))?;
    #[cfg(windows)]
    crate::supervisor::windows::watch_stop_requests(Service::Direct, &shutdown);
    let done = || shutdown.load(Ordering::Relaxed) || is_over();
    let Some(house) = try_until(done, || House::open(&store, stage.clone())) else {
        return Ok(());
    };
    let port = address.map_or(PORT, |address| address.port());
    // Asked for as often as the networks are looked at.
    let look = || {
        if is_over() {
            shutdown.store(true, Ordering::Relaxed);
            return Ok(Look::default());
        }
        match address {
            Some(address) => access::look_at(address.ip()),
            None => access::look(settings.reachable_from_local_network),
        }
    };
    let house = Arc::new(house);
    serve(look, port, &house, &settings, &shutdown)
}

/// Tries again and again until it works, and says each reason once. None after
/// the run ends.
fn try_until<T>(
    done: impl Fn() -> bool,
    mut attempt: impl FnMut() -> Result<T, Box<dyn Error>>,
) -> Option<T> {
    let mut told = String::new();
    while !done() {
        match attempt() {
            Ok(done) => return Some(done),
            Err(error) => {
                let reason = error.to_string();
                if reason != told {
                    eprintln!("direct: {reason}");
                    told = reason;
                }
                thread::sleep(RETRY);
            }
        }
    }
    None
}

/// What all doors have in common: what this computer is called, and whom it lets in.
struct House {
    stage: Stage,
    name: Name,
    store: Store,
    identities: Arc<Identities>,
    /// The file tells `--pair` that a service can take a code.
    pairing: Option<(Codes, std::fs::File)>,
    /// How often each viewer has tried the password, at whichever door.
    tries: Mutex<PasswordTries>,
}

impl House {
    fn open(store: &Store, stage: Stage) -> Result<Self, Box<dyn Error>> {
        // On some systems, the name goes on with that of the network.
        let name = gethostname::gethostname();
        let name = name.to_string_lossy();
        let name = name.split('.').next().unwrap_or_default().trim();
        // No viewer knows a new key, so none is made at the sign-in screen. On a Mac that
        // would be root's file in the user's folder.
        if stage.has_desktop() {
            store.key()?;
        }
        Ok(Self {
            name: Name::new(name)
                .map_err(|error| format!("this computer has no usable name: {error}"))?,
            store: store.clone(),
            identities: Arc::new(Identities::open(store)?),
            pairing: if stage.has_desktop() {
                Some((Codes::default(), store.say_that_the_service_runs()?))
            } else {
                None
            },
            tries: Mutex::default(),
            stage,
        })
    }

    /// One whose files are all in this folder, for a test.
    #[cfg(test)]
    fn in_folder(folder: &std::path::Path) -> Self {
        Self::open(&Store::in_folder(folder), Stage::Ordinary).unwrap()
    }
}

/// Where viewers get in.
struct Door {
    place: Place,
    listener: TcpListener,
    udp: UdpSocket,
    #[cfg(target_os = "linux")]
    udp_segment: bool,
    /// Where packets arrive.
    address: SocketAddr,
    /// Each connection that came in here and is not a viewer's yet has a clone. Those
    /// of one network, as in a café, keep nobody out of another one.
    admission: Admission,
    /// Nobody gets here any more, for good. Whoever has the place here still keeps
    /// the door, and hears of it by this.
    closed: AtomicBool,
}

impl Door {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

fn send_one(packet: &str0m::net::Transmit, udp: &UdpSocket) {
    // A packet the system does not take is lost like one the network drops,
    // and is asked for again.
    let _ = udp.send_to(&packet.contents, packet.destination);
}

/// Serves one viewer after another until `shutdown`, wherever they get in. The
/// viewer that has the place keeps it until it leaves, or until another one takes
/// over that says so (see `Viewer::admit`).
fn serve(
    look: impl Fn() -> io::Result<Look> + Send,
    port: u16,
    house: &Arc<House>,
    settings: &Settings,
    shutdown: &AtomicBool,
) -> Result<(), Box<dyn Error>> {
    // This thread has the network, and the one for video raises itself too.
    #[cfg(windows)]
    {
        crate::session::raise_thread_priority();
        crate::session::raise_gpu_priority();
    }
    let mut poll = Poll::new()?;
    let waker = Arc::new(Waker::new(poll.registry(), WAKE)?);
    let packets = poll.registry().try_clone()?;
    let (viewers, arrivals) = mpsc::channel();
    // The scope ends once the threads have: `threads` is gone by then, and
    // with it the last capture.
    let (streams, wanted) = mpsc::channel();
    let (inputs, sessions) = mpsc::channel();
    let (seats, taken) = mpsc::channel();
    let mut doors = Doors {
        port,
        open: Vec::new(),
        callers: Poll::new()?,
        packets,
        house: house.clone(),
        viewers,
        waker: waker.clone(),
    };
    thread::scope(|scope| {
        scope.spawn(|| {
            video::run(
                wanted,
                &house.stage,
                #[cfg(not(target_os = "linux"))]
                settings.allow_idle_sleep,
                #[cfg(target_os = "macos")]
                settings.low_bandwidth_video,
                &waker,
            )
        });
        #[cfg(target_os = "linux")]
        scope.spawn(|| input::run(sessions, &house.stage));
        #[cfg(not(target_os = "linux"))]
        scope.spawn(|| input::run(sessions));
        scope.spawn(|| watch::run(taken, &house.store, &house.identities, &waker));
        let threads = Threads {
            streams,
            inputs,
            seats,
            desktop: house
                .stage
                .has_desktop()
                .then(|| Desktop::start(scope, &waker, settings)),
            video_limit: settings.video.direct,
            identities: house.identities.clone(),
            waker: waker.clone(),
        };
        #[cfg(target_os = "linux")]
        let look = after_the_devices(look, threads.desktop.as_ref());
        scope.spawn(move || doors.keep(look, shutdown));
        serve_viewers(&mut poll, &arrivals, &threads, shutdown);
    });
    Ok(())
}

/// The same instance must win the audio routes and the listening port, so there is no
/// place to listen while another one still has the devices.
#[cfg(target_os = "linux")]
fn after_the_devices(
    look: impl Fn() -> io::Result<Look> + Send,
    desktop: Option<&Desktop>,
) -> impl Fn() -> io::Result<Look> + Send {
    let devices = desktop.and_then(|desktop| desktop.audio.devices.clone());
    move || {
        let places = look()?;
        if devices
            .as_ref()
            .is_some_and(pipewire::Devices::waiting_for_owner)
        {
            return Err(io::Error::other("waiting for the PipeWire routes"));
        }
        Ok(places)
    }
}

impl Desktop {
    fn start<'scope>(
        scope: &'scope thread::Scope<'scope, '_>,
        waker: &'scope Arc<Waker>,
        settings: &Settings,
    ) -> Self {
        let (clipboards, shared) = mpsc::channel();
        let (files, received) = mpsc::channel();
        scope.spawn(|| clipboard::run(shared, waker));
        scope.spawn(|| files::run(received, waker));
        Self {
            #[cfg(target_os = "linux")]
            awake: (!settings.allow_idle_sleep).then(|| awake::start(scope)),
            clipboards,
            copies: copied::start(scope, waker),
            allow_file_copy: settings.allow_file_copy,
            displays: displays::start(scope, waker),
            files,
            audio: Audio::start(scope, waker, settings),
            pointers: pointer::start(scope, waker),
            terminal: settings.allow_terminal,
        }
    }
}

fn serve_viewers(
    poll: &mut Poll,
    arrivals: &mpsc::Receiver<Arrival>,
    threads: &Threads,
    shutdown: &AtomicBool,
) {
    let mut next: Option<Viewer> = None;
    while !shutdown.load(Ordering::Relaxed) {
        next = match next {
            Some(viewer) => viewer.run(poll, arrivals, shutdown),
            None => arrivals
                .recv_timeout(SHUTDOWN_POLL)
                .ok()
                .and_then(|arrival| Viewer::admit(arrival, None, threads)),
        };
    }
}

/// The doors that are open, and what they need to pass on those who come in. One
/// thread has them all, so that it alone counts who waits.
struct Doors {
    port: u16,
    open: Vec<Arc<Door>>,
    /// Tells that a connection waits at one of them.
    callers: Poll,
    /// Hears of the packets of all of them.
    packets: Registry,
    house: Arc<House>,
    viewers: mpsc::Sender<Arrival>,
    waker: Arc<Waker>,
}

impl Doors {
    /// Opens and closes them as the networks come and go, and takes the connections,
    /// until `shutdown`. Whoever is connected through a door that stays notices
    /// nothing of the others. All doors depend on this thread, so nothing here waits
    /// but the look at the networks.
    fn keep(&mut self, look: impl Fn() -> io::Result<Look>, shutdown: &AtomicBool) {
        let (mut told, mut failed) = (Vec::new(), Vec::new());
        while !shutdown.load(Ordering::Relaxed) {
            // Nobody knows more than before after a look that failed.
            let mut reasons = match look() {
                Ok(look) => self.follow(look),
                Err(error) => vec![format!("cannot look at the networks: {error}")],
            };
            reasons.append(&mut failed);
            // Says each reason once, for as long as it lasts.
            for reason in reasons.iter().filter(|reason| !told.contains(*reason)) {
                eprintln!("direct: {reason}");
            }
            told = reasons;
            failed = self.take_connections(Instant::now() + SHUTDOWN_POLL);
        }
    }

    /// Has a door at each place that this look found, and returns why there is none
    /// where one is wanted.
    fn follow(&mut self, look: Look) -> Vec<String> {
        // A socket stays bound to the interface and the address it had.
        self.open.retain(|door| {
            let is_gone = look.is_gone(&door.place);
            if is_gone {
                door.closed.store(true, Ordering::Relaxed);
            }
            !is_gone
        });
        let waiting = look
            .missing
            .iter()
            .map(|what| format!("waiting for {what}"));
        let mut reasons: Vec<_> = waiting.collect();
        if let Some(error) = look.local_failed {
            reasons.push(format!("cannot look at the local network: {error}"));
        }
        for place in look.places {
            if self.open.iter().all(|door| door.place != place) {
                match self.open_at(place) {
                    Ok(door) => self.open.push(Arc::new(door)),
                    Err(error) => reasons.push(error.to_string()),
                }
            }
        }
        reasons
    }

    fn open_at(&self, place: Place) -> io::Result<Door> {
        let address = SocketAddr::new(place.ip, self.port);
        let refused = |error| io::Error::other(format!("cannot listen at {address}: {error}"));
        let listener = access::bind(&place, self.port, Type::STREAM).map_err(refused)?;
        listener.listen(BACKLOG)?;
        listener.set_nonblocking(true)?;
        let mut listener = TcpListener::from_std(listener.into());
        let registry = self.callers.registry();
        registry.register(&mut listener, CALLERS, Interest::READABLE)?;
        let udp = access::bind(&place, self.port, Type::DGRAM).map_err(refused)?;
        udp.set_nonblocking(true)?;
        let mut udp = UdpSocket::from_std(udp.into());
        self.packets
            .register(&mut udp, PACKETS, Interest::READABLE)?;
        eprintln!("direct: waiting for a viewer at {address}");
        Ok(Door {
            place,
            listener,
            address: udp.local_addr()?,
            #[cfg(target_os = "linux")]
            udp_segment: burst::supported(&udp),
            udp,
            admission: Admission::default(),
            closed: AtomicBool::new(false),
        })
    }

    /// Takes one connection after another, from each door in turn, until it is time
    /// to look at the networks again. Returns why doors could take none.
    fn take_connections(&mut self, until: Instant) -> Vec<String> {
        use io::ErrorKind::{ConnectionAborted, ConnectionReset, Interrupted, WouldBlock};
        let mut doors = self.open.clone();
        let mut reasons = Vec::new();
        loop {
            let mut is_quiet = true;
            doors.retain(|door| {
                let error = match door.listener.accept() {
                    Ok((stream, _)) => {
                        is_quiet = false;
                        self.welcome(stream.into(), door);
                        return true;
                    }
                    Err(error) => error,
                };
                match error.kind() {
                    WouldBlock => true,
                    // Whoever it was has left already.
                    ConnectionAborted | ConnectionReset | Interrupted => {
                        is_quiet = false;
                        true
                    }
                    // The connection still waits, as when no more files can be open,
                    // so the next try would fail at once.
                    _ => {
                        let ip = door.place.ip;
                        reasons.push(format!("cannot take a connection at {ip}: {error}"));
                        false
                    }
                }
            });
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                return reasons;
            };
            if is_quiet {
                // It tells only of what comes after a look that found nothing.
                let mut events = Events::with_capacity(1);
                let _ = self.callers.poll(&mut events, Some(left));
            }
        }
    }

    /// Has a thread greet whoever this is, and hands it over if it becomes a viewer.
    /// Without one of its own, a connection that says nothing, as a browser opens
    /// ahead of time, would hold up the viewers after it.
    fn welcome(&self, stream: TcpStream, door: &Arc<Door>) {
        // The one of the door counts for none.
        if Arc::strong_count(&door.admission) > MOST_NEWCOMERS {
            eprintln!("direct: refused a connection: {MOST_NEWCOMERS} others wait already");
            return;
        }
        let house = self.house.clone();
        let (viewers, waker) = (self.viewers.clone(), self.waker.clone());
        let (place, admission) = (door.place.clone(), door.admission.clone());
        // Whoever has not made an offer yet does not keep a closed door's port.
        let way_in = Arc::downgrade(door);
        let greet = move || {
            let (line, peer) = match admit(stream, &place) {
                Ok(admitted) => admitted,
                Err(error) => return eprintln!("direct: refused a connection: {error}"),
            };
            match newcomer::greet(line, peer, admission, &house, way_in) {
                Ok(Some(arrival)) => {
                    // The service ends when nobody receives any more.
                    let _ = viewers.send(arrival);
                    let _ = waker.wake();
                }
                Ok(None) => {}
                Err(error) => eprintln!("direct: refused {peer}: {error}"),
            }
        };
        if let Err(error) = thread::Builder::new().spawn(greet) {
            eprintln!("direct: refused a connection: {error}");
        }
    }
}

/// Passes on a connection from a computer that may connect, and its address.
fn admit(stream: TcpStream, place: &Place) -> Result<(Line, IpAddr), Box<dyn Error>> {
    let peer = stream.peer_addr()?.ip();
    if !place.takes(peer)? {
        return Err(format!("{peer} is not another computer of that network").into());
    }
    Ok((Line::new(stream, newcomer::PATIENCE)?, peer))
}
