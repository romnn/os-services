//! Serves a viewer directly over the network, without a KVM: the screen as
//! WebRTC video. The service takes the place of a JetKVM, so a viewer
//! connects to it the same way.
//!
//! Three threads share the work. One takes connections and answers their
//! handshakes, so that nobody who connects can hold up the current viewer.
//! One owns the network connection of the viewer (`viewer`), and one the
//! capture and its encoder (`video`).

mod access;
mod signaling;
mod video;
mod viewer;

use mio::{net::UdpSocket, Interest, Poll, Token, Waker};
use std::{
    error::Error,
    io,
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};
use tungstenite::WebSocket;

/// How long a connection has to complete the WebSocket handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the thread looks for a shutdown while no viewer is connected.
const SHUTDOWN_POLL: Duration = Duration::from_millis(250);

const WAKE: Token = Token(0);
const PACKETS: Token = Token(1);
const SIGNALS: Token = Token(2);

/// A viewer's open WebSocket.
struct Connection {
    socket: WebSocket<mio::net::TcpStream>,
    peer: IpAddr,
}

/// Serves viewers at `address` until the process is asked to stop.
pub fn run(address: SocketAddr) -> Result<(), Box<dyn Error>> {
    crate::supervisor::linux::announce_bundled_paths();
    let shutdown = Arc::new(AtomicBool::new(false));
    let asked = shutdown.clone();
    ctrlc::set_handler(move || asked.store(true, Ordering::Relaxed))?;
    serve(address, &shutdown)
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
    let listener = TcpListener::bind(address)?;
    let mut udp = UdpSocket::bind(address)?;
    let mut poll = Poll::new()?;
    let waker = Arc::new(Waker::new(poll.registry(), WAKE)?);
    poll.registry()
        .register(&mut udp, PACKETS, Interest::READABLE)?;
    eprintln!("direct: waiting for a viewer at {address}");

    let (sender, arrivals) = mpsc::channel();
    thread::spawn({
        let waker = waker.clone();
        move || accept(&listener, &sender, &waker)
    });
    let mut arrived = None;
    while !shutdown.load(Ordering::Relaxed) {
        let mut connection: Connection = match arrived.take() {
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
        let served = viewer::Viewer::new(connection, &udp, waker.clone())
            .and_then(|viewer| viewer.run(&mut poll, &arrivals, shutdown));
        match served {
            Ok(next) => arrived = next,
            Err(error) => eprintln!("direct: {peer} disconnected: {error}"),
        }
    }
    Ok(())
}

/// Takes connections and hands over those that are a viewer's.
fn accept(listener: &TcpListener, viewers: &mpsc::Sender<Connection>, waker: &Waker) {
    for stream in listener.incoming() {
        let connection = match stream.map_err(Into::into).and_then(shake_hands) {
            Ok(connection) => connection,
            Err(error) => {
                eprintln!("direct: refused a connection: {error}");
                continue;
            }
        };
        if viewers.send(connection).is_err() {
            return;
        }
        let _ = waker.wake();
    }
}

fn shake_hands(stream: TcpStream) -> Result<Connection, Box<dyn Error>> {
    let peer = stream.peer_addr()?.ip();
    if !access::may_connect(peer, stream.local_addr()?.ip()) {
        return Err(format!("{peer} is not another computer of the tailnet").into());
    }
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_nodelay(true)?;
    let socket = tungstenite::accept_hdr(stream, access::check)
        .map_err(|error| io::Error::other(error.to_string()))?;
    // The handshake reads no further than its own end: a viewer waits for
    // the first message before it sends one.
    let stream = socket.into_inner();
    stream.set_nonblocking(true)?;
    let role = tungstenite::protocol::Role::Server;
    Ok(Connection {
        socket: WebSocket::from_raw_socket(mio::net::TcpStream::from_std(stream), role, None),
        peer,
    })
}
