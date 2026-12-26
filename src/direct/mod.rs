//! Serves a viewer directly over the network, without a KVM: the screen as
//! WebRTC video, with its sound. The service takes the place of a JetKVM, so a
//! viewer connects to it the same way.
//!
//! Seven threads share the work. One takes connections, so that nobody who
//! connects can hold up the current viewer. One owns the network connection
//! of the viewer (`viewer`), one the capture and its encoder (`video`), one
//! enters keyboard and mouse input (`input`), one reads and writes the
//! clipboard (`clipboard`), one writes the files that the viewer drops
//! (`files`), and one captures the sound (`sound`). Each shell of the
//! viewer (`shells`) has threads of its own.

mod access;
mod clipboard;
mod files;
mod input;
#[cfg(target_os = "macos")]
pub mod permissions;
mod shells;
mod signaling;
pub mod sound;
mod video;
mod viewer;

use mio::{net::UdpSocket, Interest, Poll, Token, Waker};
use nix::poll::{PollFd, PollFlags};
use serde_json::json;
use socket2::Type;
use std::{
    error::Error,
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    os::fd::AsFd as _,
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
/// How long to wait before the service tries to listen again.
const RETRY: Duration = Duration::from_secs(1);
/// How many connections can wait to be taken.
const BACKLOG: i32 = 16;
/// How long the handshake waits for each part of a viewer's request.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// The start of the request that finds the computers a viewer can connect to.
/// A JetKVM answers it too.
const STATUS_REQUEST: &[u8] = b"GET /device/status ";
/// The longest request for the status that is read.
const MOST_STATUS_REQUEST: u64 = 8 * 1024;
/// The longest that a thread waits before it looks for a shutdown.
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
/// this computer's address in its tailnet. While that is not there, it waits.
/// The service starts with the desktop, which can be before Tailscale, and
/// Tailscale can stop, start again or change the address at any time.
/// `terminal` says whether viewers can open a shell.
pub fn run(address: Option<SocketAddr>, terminal: bool) -> Result<(), Box<dyn Error>> {
    if let Some(ip) = address.map(|address| address.ip()) {
        if !access::may_listen_on(ip) {
            return Err(format!("{ip} is not this computer's address in a tailnet").into());
        }
    }
    if terminal {
        eprintln!("direct: viewers can open a shell");
    }
    let shutdown = Arc::new(AtomicBool::new(false));
    let asked = shutdown.clone();
    ctrlc::set_handler(move || asked.store(true, Ordering::Relaxed))?;
    let mut told = String::new();
    while !shutdown.load(Ordering::Relaxed) {
        match Door::open(address) {
            Ok(door) => {
                told.clear();
                serve(door, terminal, &shutdown)?;
            }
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
    Ok(())
}

/// Where viewers get in.
struct Door {
    /// The address that was asked for.
    ip: Option<IpAddr>,
    place: access::Place,
    listener: TcpListener,
    udp: UdpSocket,
}

impl Door {
    fn open(address: Option<SocketAddr>) -> io::Result<Self> {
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
        eprintln!("direct: waiting for a viewer at {address}");
        Ok(Self {
            ip,
            place,
            listener: listener.into(),
            udp: UdpSocket::from_std(udp.into()),
        })
    }

    /// Whether viewers still get here. A socket stays bound to the interface
    /// and the address it had.
    fn is_open(&self) -> bool {
        access::place(self.ip).is_ok_and(|place| place == self.place)
    }
}

/// Serves one viewer after another until `shutdown`, or until the door is
/// closed. A new viewer replaces the one before: that is mostly the same one,
/// back from a connection it lost.
fn serve(mut door: Door, terminal: bool, shutdown: &AtomicBool) -> Result<(), Box<dyn Error>> {
    let mut poll = Poll::new()?;
    let waker = Arc::new(Waker::new(poll.registry(), WAKE)?);
    poll.registry()
        .register(&mut door.udp, PACKETS, Interest::READABLE)?;
    let (sender, arrivals) = mpsc::channel();
    // The scope ends once the threads have: `threads` is gone by then, and
    // with it the last capture and every key that is held.
    let (streams, wanted) = mpsc::channel();
    let (inputs, controlled) = mpsc::channel();
    let (clipboards, shared) = mpsc::channel();
    let (files, received) = mpsc::channel();
    let (sounds, heard) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| accept(&door, sender, &waker, shutdown));
        scope.spawn(|| video::run(wanted, &waker));
        scope.spawn(|| input::run(controlled, &waker));
        scope.spawn(|| clipboard::run(shared, &waker));
        scope.spawn(|| files::run(received, &waker));
        scope.spawn(|| sound::run(heard, &waker));
        let threads = viewer::Threads {
            streams,
            inputs,
            clipboards,
            files,
            sounds,
            terminal,
            waker: waker.clone(),
        };
        serve_viewers(&door.udp, &mut poll, &arrivals, &threads, shutdown)
    })
}

fn serve_viewers(
    udp: &UdpSocket,
    poll: &mut Poll,
    arrivals: &mpsc::Receiver<Connection>,
    threads: &viewer::Threads,
    shutdown: &AtomicBool,
) -> Result<(), Box<dyn Error>> {
    let mut next = None;
    while !shutdown.load(Ordering::Relaxed) {
        let mut connection = match next.take() {
            Some(connection) => connection,
            None => match arrivals.recv_timeout(SHUTDOWN_POLL) {
                Ok(connection) => connection,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                // `accept` ended.
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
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

/// Takes connections and hands over those that are a viewer's, until
/// `shutdown` or until the door is closed. A computer that may connect shakes
/// hands on a thread of its own, or a connection that says nothing, as a
/// browser opens ahead of time, would hold up the viewers after it.
fn accept(
    door: &Door,
    viewers: mpsc::Sender<Connection>,
    waker: &Arc<Waker>,
    shutdown: &AtomicBool,
) {
    use io::ErrorKind::{Interrupted, WouldBlock};
    while !shutdown.load(Ordering::Relaxed) && door.is_open() {
        let stream = match next_connection(&door.listener) {
            Err(error) if matches!(error.kind(), Interrupted | WouldBlock) => continue,
            stream => stream,
        };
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

/// Waits for the next connection, until it is time to look for a shutdown.
/// macOS ignores the listener's read timeout during `accept`.
fn next_connection(listener: &TcpListener) -> io::Result<TcpStream> {
    let mut ready = [PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
    nix::poll::poll(&mut ready, SHUTDOWN_POLL.as_millis() as u16)?;
    let (stream, _) = listener.accept()?;
    // It can be nonblocking like the listener, and the handshake reads with a
    // timeout.
    stream.set_nonblocking(false)?;
    Ok(stream)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connections_are_taken_until_the_shutdown() {
        // The system picks a free port.
        let door = Door::open(Some("127.0.0.1:0".parse().unwrap())).unwrap();
        let address = door.listener.local_addr().unwrap();
        let poll = Poll::new().unwrap();
        let waker = Arc::new(Waker::new(poll.registry(), WAKE).unwrap());
        let shutdown = Arc::new(AtomicBool::new(false));
        let (viewers, _arrivals) = mpsc::channel();
        let (sender, ended) = mpsc::channel();
        thread::spawn({
            let shutdown = shutdown.clone();
            move || {
                accept(&door, viewers, &waker, &shutdown);
                sender.send(()).unwrap();
            }
        });

        for _ in 0..2 {
            let mut stream = TcpStream::connect(address).unwrap();
            let patience = Some(Duration::from_secs(5));
            stream.set_read_timeout(patience).unwrap();
            // The answer waits for the end of the request.
            stream.write_all(STATUS_REQUEST).unwrap();
            thread::sleep(Duration::from_millis(20));
            stream.write_all(b"HTTP/1.1\r\n\r\n").unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
        }

        shutdown.store(true, Ordering::Relaxed);
        ended.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
