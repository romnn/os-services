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

/// Serves viewers until the process is asked to stop: at `address`, or else at
/// this computer's address in its tailnet. While that is not there, it waits.
/// The service starts with the desktop, which can be before Tailscale, and
/// Tailscale can stop, start again or change the address at any time.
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
    serve(
        address,
        &Arc::new(house),
        settings.allow_terminal,
        &shutdown,
    )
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
    /// The address that was asked for.
    ip: Option<IpAddr>,
    place: access::Place,
    listener: TcpListener,
    udp: UdpSocket,
    /// Where packets arrive.
    address: SocketAddr,
    /// Nobody gets here any more.
    closed: AtomicBool,
}

impl Door {
    /// `registry` hears of its packets.
    fn open(address: Option<SocketAddr>, registry: &Registry) -> io::Result<Self> {
        let ip = address.map(|address| address.ip());
        // Comes before the sockets, which could otherwise belong to an
        // interface that Tailscale replaced meanwhile.
        let place = access::place(ip)?;
        let port = address.map_or(PORT, |address| address.port());
        let address = SocketAddr::new(place.ip, port);
        let refused = |error| io::Error::other(format!("cannot listen at {address}: {error}"));
        let listener = access::bind(&place, port, Type::STREAM).map_err(refused)?;
        listener.listen(BACKLOG)?;
        listener.set_nonblocking(true)?;
        let udp = access::bind(&place, port, Type::DGRAM).map_err(refused)?;
        udp.set_nonblocking(true)?;
        let mut udp = UdpSocket::from_std(udp.into());
        registry.register(&mut udp, PACKETS, Interest::READABLE)?;
        eprintln!("direct: waiting for a viewer at {address}");
        Ok(Self {
            ip,
            place,
            listener: TcpListener::from_std(listener.into()),
            address: udp.local_addr()?,
            udp,
            closed: AtomicBool::new(false),
        })
    }

    /// What tells that a connection waits.
    fn callers(&mut self) -> io::Result<Poll> {
        let poll = Poll::new()?;
        poll.registry()
            .register(&mut self.listener, CALLERS, Interest::READABLE)?;
        Ok(poll)
    }

    /// Whether viewers still get here. A socket stays bound to the interface
    /// and the address it had.
    fn is_open(&self) -> bool {
        access::place(self.ip).is_ok_and(|place| place == self.place)
    }
}

/// Serves one viewer after another until `shutdown`, wherever they get in. The
/// viewer that has the place keeps it until it leaves, or until another one takes
/// over that says so (see `Viewer::admit`).
fn serve(
    address: Option<SocketAddr>,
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
    let (watches, guests) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| keep_open(address, &packets, house, &viewers, &waker, shutdown));
        scope.spawn(|| video::run(wanted, &waker));
        scope.spawn(|| input::run(sessions));
        scope.spawn(|| clipboard::run(shared, &waker));
        scope.spawn(|| files::run(received, &waker));
        scope.spawn(|| watch::run(guests, &house.store, &waker));
        let threads = Threads {
            streams,
            inputs,
            clipboards,
            files,
            watches,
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

/// Opens the door at `address` again and again, and takes the connections there,
/// until `shutdown`.
fn keep_open(
    address: Option<SocketAddr>,
    packets: &Registry,
    house: &Arc<House>,
    viewers: &mpsc::SyncSender<Arrival>,
    waker: &Arc<Waker>,
    shutdown: &AtomicBool,
) {
    let open = || {
        let mut door = Door::open(address, packets)?;
        let callers = door.callers()?;
        Ok((door, callers))
    };
    while let Some((door, callers)) = try_until(shutdown, open) {
        accept(&Arc::new(door), callers, house, viewers, waker, shutdown);
    }
}

/// Takes connections and hands over those that become a viewer's, until
/// `shutdown` or until the door is closed. Each has a thread of its own until
/// then, or one that says nothing, as a browser opens ahead of time, would hold
/// up the viewers after it.
fn accept(
    door: &Arc<Door>,
    mut callers: Poll,
    house: &Arc<House>,
    viewers: &mpsc::SyncSender<Arrival>,
    waker: &Arc<Waker>,
    shutdown: &AtomicBool,
) {
    use io::ErrorKind::{Interrupted, WouldBlock};
    while !shutdown.load(Ordering::Relaxed) && door.is_open() {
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
        let (house, viewers, waker) = (house.clone(), viewers.clone(), waker.clone());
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
    door.closed.store(true, Ordering::Relaxed);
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
        return Err(format!("{peer} is not another computer of the tailnet").into());
    }
    Ok((Line::new(stream, newcomer::PATIENCE)?, peer))
}
