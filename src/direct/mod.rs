//! Serves a viewer directly over the network, without a KVM: the screen as
//! WebRTC video. The service takes the place of a JetKVM, so a viewer
//! connects to it the same way.
//!
//! Six threads share the work. One takes connections, so that nobody who
//! connects can hold up the current viewer. One owns the network connection
//! of the viewer (`viewer`), one the capture and its encoder (`video`), one
//! enters keyboard and mouse input (`input`), one reads and writes the
//! clipboard (`clipboard`), and one writes the files that the viewer drops
//! (`files`).

mod access;
mod clipboard;
mod files;
mod input;
mod signaling;
mod video;
mod viewer;

use mio::{net::UdpSocket, Interest, Poll, Token, Waker};
use serde_json::json;
use socket2::Type;
use std::{
    error::Error,
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};
use tungstenite::WebSocket;

/// The port without a port in the arguments. Viewers look for the service here.
const PORT: u16 = 8080;
/// How often to look whether Tailscale is there.
const TAILSCALE_POLL: Duration = Duration::from_secs(1);
/// How many connections can wait to be taken.
const BACKLOG: i32 = 16;
/// How long the handshake waits for each part of a viewer's request.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// The start of the request that finds the computers a viewer can connect to.
/// A JetKVM answers it too.
const STATUS_REQUEST: &[u8] = b"GET /device/status ";
/// The longest request for the status that is read.
const MOST_STATUS_REQUEST: u64 = 8 * 1024;
/// The longest that the network thread waits before it looks for a shutdown.
const SHUTDOWN_POLL: Duration = Duration::from_millis(250);

const WAKE: Token = Token(0);
const PACKETS: Token = Token(1);
const SIGNALS: Token = Token(2);

/// A viewer's open WebSocket.
struct Connection {
    socket: WebSocket<mio::net::TcpStream>,
    peer: IpAddr,
}

/// Serves viewers until the process is asked to stop: at `address`, or else at
/// this computer's address in its tailnet once it has one.
pub fn run(address: Option<SocketAddr>) -> Result<(), Box<dyn Error>> {
    crate::supervisor::linux::announce_bundled_paths();
    let shutdown = Arc::new(AtomicBool::new(false));
    let asked = shutdown.clone();
    ctrlc::set_handler(move || asked.store(true, Ordering::Relaxed))?;
    let address = match address {
        Some(address) => address,
        None => match tailnet_address(&shutdown)? {
            Some(ip) => SocketAddr::new(ip, PORT),
            None => return Ok(()),
        },
    };
    serve(address, &shutdown)
}

/// Waits for this computer's address in its tailnet. The service starts with
/// the desktop, which can be before Tailscale. None on `shutdown`.
fn tailnet_address(shutdown: &AtomicBool) -> io::Result<Option<IpAddr>> {
    let mut told = false;
    while !shutdown.load(Ordering::Relaxed) {
        if let Some(address) = access::own_address()? {
            return Ok(Some(address));
        }
        if !told {
            eprintln!("direct: waiting for Tailscale");
            told = true;
        }
        thread::sleep(TAILSCALE_POLL);
    }
    Ok(None)
}

/// Serves one viewer after another at `address` until `shutdown`. A new
/// viewer replaces the one before: that is mostly the same one, back from a
/// connection it lost.
fn serve(address: SocketAddr, shutdown: &AtomicBool) -> Result<(), Box<dyn Error>> {
    if !access::may_listen_on(address.ip()) {
        return Err(format!(
            "{} is not this computer's address in a tailnet",
            address.ip()
        )
        .into());
    }
    let listener = access::bind(address, Type::STREAM)?;
    listener.listen(BACKLOG)?;
    let udp = access::bind(address, Type::DGRAM)?;
    udp.set_nonblocking(true)?;
    let mut udp = UdpSocket::from_std(udp.into());
    let interface = access::interface(address.ip());
    let mut poll = Poll::new()?;
    let waker = Arc::new(Waker::new(poll.registry(), WAKE)?);
    poll.registry()
        .register(&mut udp, PACKETS, Interest::READABLE)?;
    eprintln!("direct: waiting for a viewer at {address}");

    let (sender, arrivals) = mpsc::channel();
    thread::spawn({
        let waker = waker.clone();
        move || accept(&listener.into(), &sender, &waker)
    });
    // The scope ends once the threads have: `threads` is gone by then, and
    // with it the last capture and every key that is held.
    let (streams, wanted) = mpsc::channel();
    let (inputs, controlled) = mpsc::channel();
    let (clipboards, shared) = mpsc::channel();
    let (files, received) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| video::run(wanted, &waker));
        scope.spawn(|| input::run(controlled));
        scope.spawn(|| clipboard::run(shared, &waker));
        scope.spawn(|| files::run(received, &waker));
        let threads = viewer::Threads {
            streams,
            inputs,
            clipboards,
            files,
        };
        // Sockets stay bound to the interface they had. Tailscale makes a new
        // one when it starts again.
        let reachable = || access::interface(address.ip()) == interface;
        serve_viewers(&udp, &mut poll, &arrivals, &threads, reachable, shutdown)
    })
}

fn serve_viewers(
    udp: &UdpSocket,
    poll: &mut Poll,
    arrivals: &mpsc::Receiver<Connection>,
    threads: &viewer::Threads,
    reachable: impl Fn() -> bool,
    shutdown: &AtomicBool,
) -> Result<(), Box<dyn Error>> {
    let mut next = None;
    while !shutdown.load(Ordering::Relaxed) {
        if !reachable() {
            return Err("Tailscale ended or started again, so no viewer gets here".into());
        }
        let mut connection = match next.take() {
            Some(connection) => connection,
            None => match arrivals.recv_timeout(SHUTDOWN_POLL) {
                Ok(connection) => connection,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(error) => return Err(error.into()),
            },
        };
        let peer = connection.peer;
        eprintln!("direct: {peer} connected");
        poll.registry()
            .register(connection.socket.get_mut(), SIGNALS, Interest::READABLE)?;
        let served = viewer::Viewer::new(connection, udp, threads)
            .and_then(|viewer| viewer.run(poll, arrivals, &mut next, shutdown));
        if let Err(error) = served {
            eprintln!("direct: {peer} disconnected: {error}");
        }
    }
    Ok(())
}

/// Takes connections and hands over those that are a viewer's. A computer
/// that may connect shakes hands on a thread of its own, or a connection that
/// says nothing, as a browser opens ahead of time, would hold up the viewers
/// after it.
fn accept(listener: &TcpListener, viewers: &mpsc::Sender<Connection>, waker: &Arc<Waker>) {
    for stream in listener.incoming() {
        let (stream, peer) = match stream.map_err(Into::into).and_then(admit) {
            Ok(admitted) => admitted,
            Err(error) => {
                eprintln!("direct: refused a connection: {error}");
                continue;
            }
        };
        let (viewers, waker) = (viewers.clone(), waker.clone());
        thread::spawn(move || match shake_hands(stream, peer) {
            Ok(Some(connection)) => {
                // The service ends when nobody receives any more.
                let _ = viewers.send(connection);
                let _ = waker.wake();
            }
            Ok(None) => {}
            Err(error) => eprintln!("direct: refused a connection: {error}"),
        });
    }
}

/// Passes on a connection from a computer that may connect, and its address.
fn admit(stream: TcpStream) -> Result<(TcpStream, IpAddr), Box<dyn Error>> {
    let peer = stream.peer_addr()?.ip();
    if !access::may_connect(peer, stream.local_addr()?.ip()) {
        return Err(format!("{peer} is not another computer of the tailnet").into());
    }
    Ok((stream, peer))
}

/// Returns None for a connection that only asked for the status.
fn shake_hands(stream: TcpStream, peer: IpAddr) -> Result<Option<Connection>, Box<dyn Error>> {
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_nodelay(true)?;
    let mut start = [0; STATUS_REQUEST.len()];
    stream.peek(&mut start)?;
    if start == STATUS_REQUEST {
        return Ok(answer_status(&stream).map(|()| None)?);
    }
    let socket = tungstenite::accept_hdr(stream, access::check)
        .map_err(|error| io::Error::other(error.to_string()))?;
    // The handshake reads no further than its own end: a viewer waits for
    // the first message before it sends one.
    let stream = socket.into_inner();
    stream.set_nonblocking(true)?;
    let role = tungstenite::protocol::Role::Server;
    Ok(Some(Connection {
        socket: WebSocket::from_raw_socket(mio::net::TcpStream::from_std(stream), role, None),
        peer,
    }))
}

/// Tells a viewer that looks for computers that this is one, and no JetKVM.
/// Whoever is connected notices nothing of it.
fn answer_status(mut stream: &TcpStream) -> io::Result<()> {
    // A connection that is closed with something unread in it takes the
    // answer back, so the request is read to its end, an empty line.
    let request = BufReader::new(stream.take(MOST_STATUS_REQUEST));
    for line in request.lines() {
        if line?.is_empty() {
            break;
        }
    }
    let status = json!({"isSetup": true, "source": "guest"}).to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{status}",
        status.len()
    )
}
