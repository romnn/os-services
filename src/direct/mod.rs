//! Serves a viewer directly over the network, without a KVM: the screen as
//! WebRTC video, with its sound. The service takes the place of a JetKVM, so a
//! viewer connects to it the same way, once the two know each other (`pairing`).
//!
//! Nine threads share the work. One takes connections, so that nobody who
//! connects can hold up the current viewer. One owns the network connection
//! of the viewer (`viewer`), one the capture and its encoder (`video`), one
//! enters keyboard and mouse input (`input`), one reads and writes the
//! clipboard (`clipboard`), one writes the files that the viewer drops
//! (`files`), and one looks whether the viewer is still known
//! (`pairing::watch`). On a system where the service can, one more captures the
//! sound (`sound`), and one gives programs the viewer's microphone
//! (`microphone`).
//! Each shell of the viewer (`shells`) has threads of its own, and each
//! connection has one until it is a viewer's (`newcomer`).

mod access;
mod clipboard;
mod files;
mod input;
#[cfg(target_os = "linux")]
mod logind;
mod microphone;
mod newcomer;
pub mod pairing;
#[cfg(target_os = "macos")]
pub mod permissions;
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
use jetkvm_desktop_pairing::{KeyPair, Name};
use mio::{
    net::{TcpListener, UdpSocket},
    Events, Interest, Poll, Registry, Token, Waker,
};
use newcomer::{Admission, Arrival, Line};
use pairing::{watch, Codes, Settings, Store};
use socket2::Type;
use std::{
    error::Error,
    io,
    net::{IpAddr, SocketAddr, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};
use viewer::{Threads, Viewer};

/// The port without a port in the arguments. Viewers look for the service here.
const PORT: u16 = 8080;
/// How long to wait before the service tries to listen again.
const RETRY: Duration = Duration::from_secs(1);
/// How many connections can wait to be taken.
const BACKLOG: i32 = 16;
/// How many connections there can be that are not a viewer's yet, from `accept`
/// until the network thread has answered the offer. One more is closed.
const MOST_NEWCOMERS: usize = 8;
/// The longest that a thread waits before it looks for a shutdown.
const SHUTDOWN_POLL: Duration = Duration::from_millis(250);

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
    if let Some(ip) = address.map(|address| address.ip()) {
        if !access::may_listen_on(ip) {
            return Err(format!("{ip} is not this computer's address in a tailnet").into());
        }
    }
    let store = Store::of_user()?;
    let settings = Settings::read(&store.settings).unwrap_or_else(|unreadable| {
        eprintln!("direct: the settings do not count: {unreadable}");
        Settings::default()
    });
    if settings.allow_terminal {
        eprintln!("direct: viewers can open a shell");
    }
    let shutdown = Arc::new(AtomicBool::new(false));
    let asked = shutdown.clone();
    ctrlc::set_handler(move || asked.store(true, Ordering::Relaxed))?;
    #[cfg(windows)]
    crate::supervisor::windows::watch_stop_requests(Service::Direct, &shutdown);
    let Some(house) = try_until(&shutdown, || House::open(&store)) else {
        return Ok(());
    };
    let port = address.map_or(PORT, |address| address.port());
    let places = || match address {
        Some(address) => vec![access::place_at(address.ip())],
        None => access::places(settings.reachable_from_local_network),
    };
    let house = Arc::new(house);
    serve(places, port, &house, settings.allow_terminal, &shutdown)
}

/// Tries again and again until it works, and says each reason once. None after
/// `shutdown`.
fn try_until<T>(
    shutdown: &AtomicBool,
    mut attempt: impl FnMut() -> Result<T, Box<dyn Error>>,
) -> Option<T> {
    let mut told = String::new();
    while !shutdown.load(Ordering::Relaxed) {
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

/// What all doors have in common: who this computer is, and whom it lets in.
struct House {
    key: Arc<KeyPair>,
    name: Name,
    store: Store,
    codes: Codes,
    /// Each connection that is not a viewer's yet has a clone.
    admission: Admission,
    /// Tells the commands that the service runs.
    _runs: std::fs::File,
}

impl House {
    fn open(store: &Store) -> Result<Self, Box<dyn Error>> {
        // On some systems, the name goes on with that of the network.
        let name = gethostname::gethostname();
        let name = name.to_string_lossy();
        let name = name.split('.').next().unwrap_or_default().trim();
        Ok(Self {
            key: Arc::new(store.key()?),
            name: Name::new(name)
                .map_err(|error| format!("this computer has no usable name: {error}"))?,
            store: store.clone(),
            codes: Codes::default(),
            admission: Admission::default(),
            _runs: store.say_that_the_service_runs()?,
        })
    }

    /// One whose files are all in this folder, for a test.
    #[cfg(test)]
    fn in_folder(folder: &std::path::Path) -> Self {
        Self::open(&Store::in_folder(folder)).unwrap()
    }
}

/// Where viewers get in.
struct Door {
    place: access::Place,
    listener: TcpListener,
    udp: UdpSocket,
    /// Where packets arrive.
    address: SocketAddr,
    /// Nobody gets here any more. Whoever has the place here still keeps the door,
    /// and hears of it by this.
    closed: AtomicBool,
}

impl Door {
    /// Opens one, and returns with it what tells that a connection waits there.
    /// `packets` hears of its packets.
    fn open(place: access::Place, port: u16, packets: &Registry) -> io::Result<(Self, Poll)> {
        let address = SocketAddr::new(place.ip, port);
        let refused = |error| io::Error::other(format!("cannot listen at {address}: {error}"));
        let listener = access::bind(&place, port, Type::STREAM).map_err(refused)?;
        listener.listen(BACKLOG)?;
        listener.set_nonblocking(true)?;
        let mut listener = TcpListener::from_std(listener.into());
        let udp = access::bind(&place, port, Type::DGRAM).map_err(refused)?;
        udp.set_nonblocking(true)?;
        let mut udp = UdpSocket::from_std(udp.into());
        packets.register(&mut udp, PACKETS, Interest::READABLE)?;
        let callers = Poll::new()?;
        let registry = callers.registry();
        registry.register(&mut listener, CALLERS, Interest::READABLE)?;
        eprintln!("direct: waiting for a viewer at {address}");
        let door = Self {
            place,
            listener,
            address: udp.local_addr()?,
            udp,
            closed: AtomicBool::new(false),
        };
        Ok((door, callers))
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

/// What all doors need to pass on those who come in.
struct Hall<'a> {
    house: &'a Arc<House>,
    viewers: mpsc::SyncSender<Arrival>,
    waker: &'a Arc<Waker>,
    shutdown: &'a AtomicBool,
}

/// Serves one viewer after another until `shutdown`, wherever they get in. The
/// viewer that has the place keeps it until it leaves, or until another one takes
/// over that says so (see `Viewer::admit`).
fn serve(
    places: impl Fn() -> Vec<io::Result<access::Place>> + Send,
    port: u16,
    house: &Arc<House>,
    terminal: bool,
    shutdown: &AtomicBool,
) -> Result<(), Box<dyn Error>> {
    let mut poll = Poll::new()?;
    let waker = Arc::new(Waker::new(poll.registry(), WAKE)?);
    let packets = poll.registry().try_clone()?;
    let (viewers, arrivals) = mpsc::sync_channel(MOST_NEWCOMERS);
    // The scope ends once the threads have: `threads` is gone by then, and
    // with it the last capture.
    let (streams, wanted) = mpsc::channel();
    let (inputs, sessions) = mpsc::channel();
    let (clipboards, shared) = mpsc::channel();
    let (files, received) = mpsc::channel();
    let (seats, taken) = mpsc::channel();
    let hall = Hall {
        house,
        viewers,
        waker: &waker,
        shutdown,
    };
    thread::scope(|scope| {
        scope.spawn(|| keep_open(scope, places, port, &packets, &hall));
        scope.spawn(|| video::run(wanted, &waker));
        scope.spawn(|| input::run(sessions));
        scope.spawn(|| clipboard::run(shared, &waker));
        scope.spawn(|| files::run(received, &waker));
        scope.spawn(|| watch::run(taken, &house.store, &waker));
        let threads = Threads {
            streams,
            inputs,
            clipboards,
            files,
            seats,
            sounds: sound::start(scope, &waker),
            microphones: microphone::start(scope, &waker),
            terminal,
            waker: waker.clone(),
        };
        serve_viewers(&mut poll, &arrivals, &threads, shutdown);
    });
    Ok(())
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

/// Keeps a door open at each of the `places` as they come and go, until `shutdown`.
/// Whoever is connected through a door that stays notices nothing of the others.
fn keep_open<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    places: impl Fn() -> Vec<io::Result<access::Place>>,
    port: u16,
    packets: &Registry,
    hall: &'scope Hall<'_>,
) {
    let mut doors: Vec<Arc<Door>> = Vec::new();
    let mut told = Vec::new();
    while !hall.shutdown.load(Ordering::Relaxed) {
        let mut reasons = Vec::new();
        let mut there = Vec::new();
        for place in places() {
            match place {
                Ok(place) => there.push(place),
                Err(error) => reasons.push(error.to_string()),
            }
        }
        // A socket stays bound to the interface and the address it had.
        doors.retain(|door| {
            let stays = there.contains(&door.place);
            door.closed.store(!stays, Ordering::Relaxed);
            stays
        });
        there.retain(|place| doors.iter().all(|door| door.place != *place));
        for place in there {
            match Door::open(place, port, packets) {
                Ok((door, callers)) => {
                    let door = Arc::new(door);
                    doors.push(door.clone());
                    scope.spawn(move || accept(&door, callers, hall));
                }
                Err(error) => reasons.push(error.to_string()),
            }
        }
        // Says each reason once, for as long as it lasts.
        for reason in reasons.iter().filter(|reason| !told.contains(*reason)) {
            eprintln!("direct: {reason}");
        }
        told = reasons;
        thread::sleep(SHUTDOWN_POLL);
    }
}

/// Takes connections and hands over those that become a viewer's, until
/// `shutdown` or until the door is closed. Each has a thread of its own until
/// then, or one that says nothing, as a browser opens ahead of time, would hold
/// up the viewers after it.
fn accept(door: &Arc<Door>, mut callers: Poll, hall: &Hall) {
    use io::ErrorKind::{Interrupted, WouldBlock};
    let house = hall.house;
    while !hall.shutdown.load(Ordering::Relaxed) && !door.is_closed() {
        let stream = match next_connection(&door.listener, &mut callers) {
            Ok(stream) => stream,
            Err(error) if matches!(error.kind(), Interrupted | WouldBlock) => continue,
            Err(error) => {
                // The connection still waits, as when no more files can be
                // open, so the next try would fail at once.
                eprintln!("direct: cannot take a connection: {error}");
                thread::sleep(RETRY);
                continue;
            }
        };
        // The one of the house counts for none.
        if Arc::strong_count(&house.admission) > MOST_NEWCOMERS {
            eprintln!("direct: refused a connection: {MOST_NEWCOMERS} others wait already");
            continue;
        }
        let (viewers, waker) = (hall.viewers.clone(), hall.waker.clone());
        let house = house.clone();
        let admission = house.admission.clone();
        // Whoever has not made an offer yet does not keep a closed door's port.
        let way_in = Arc::downgrade(door);
        let started = admit(stream, &door.place).and_then(|(line, peer)| {
            let greet = move || match newcomer::greet(line, peer, admission, &house, way_in) {
                Ok(Some(arrival)) => {
                    // There is room for all that are admitted. The service ends
                    // when nobody receives any more.
                    let _ = viewers.send(arrival);
                    let _ = waker.wake();
                }
                Ok(None) => {}
                Err(error) => eprintln!("direct: refused {peer}: {error}"),
            };
            Ok(thread::Builder::new().spawn(greet)?)
        });
        if let Err(error) = started {
            eprintln!("direct: refused a connection: {error}");
        }
    }
}

/// Waits for the next connection, until it is time to look for a shutdown.
fn next_connection(listener: &TcpListener, callers: &mut Poll) -> io::Result<TcpStream> {
    // `callers` tells only of what comes after a look that found nothing.
    let (stream, _) = match listener.accept() {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            callers.poll(&mut Events::with_capacity(1), Some(SHUTDOWN_POLL))?;
            listener.accept()?
        }
        accepted => accepted?,
    };
    Ok(stream.into())
}

/// Passes on a connection from a computer that may connect, and its address.
fn admit(stream: TcpStream, place: &access::Place) -> Result<(Line, IpAddr), Box<dyn Error>> {
    let peer = stream.peer_addr()?.ip();
    if !place.takes(peer)? {
        return Err(format!("{peer} is not another computer of that network").into());
    }
    Ok((Line::new(stream, newcomer::PATIENCE)?, peer))
}
