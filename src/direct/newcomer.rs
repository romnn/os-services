//! A connection that is not a viewer's yet. It becomes one with a valid offer,
//! and until then nobody else notices it: it has one deadline for all that it
//! sends, however slowly, and little room for it.

use super::{
    access,
    signaling::{self, Signal},
};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags},
};
use serde_json::json;
use std::{
    error::Error,
    io::{self, BufRead as _, BufReader, Read, Write},
    net::{IpAddr, TcpStream},
    os::fd::AsFd as _,
    sync::Arc,
    time::{Duration, Instant},
};
use str0m::change::SdpOffer;
use tungstenite::{
    protocol::{CloseFrame, WebSocketConfig},
    Message, WebSocket,
};

/// How long a connection has to make its offer. The viewer gives each of its
/// steps as long.
pub const PATIENCE: Duration = Duration::from_secs(10);
/// The longest message of the WebSocket, and the most that waits there to be
/// sent. An offer has a few kilobytes.
const LONGEST_MESSAGE: usize = 64 * 1024;
/// The start of the request that finds the computers a viewer can connect to.
/// A JetKVM answers it too.
const STATUS_REQUEST: &[u8] = b"GET /device/status ";
/// The longest request for the status that is read.
const MOST_STATUS_REQUEST: u64 = 8 * 1024;

/// One of the few connections at a time that are not a viewer's yet. It counts
/// for as long as this lives.
pub type Admission = Arc<()>;

/// A viewer that has made its offer, which nobody has looked at yet.
pub struct Arrival {
    pub connection: Connection,
    pub offer: SdpOffer,
    pub admission: Admission,
}

/// A viewer's open WebSocket.
pub struct Connection {
    pub socket: WebSocket<Line>,
    pub peer: IpAddr,
}

impl Connection {
    pub fn end(mut self, frame: CloseFrame) {
        // Whoever left reads no more.
        let _ = self.socket.close(Some(frame));
    }
}

/// The stream of a connection.
pub struct Line {
    stream: mio::net::TcpStream,
    /// Each read and write waits until then at most. None once the network
    /// thread has it, which never waits.
    until: Option<Instant>,
}

impl Line {
    pub fn new(stream: TcpStream, patience: Duration) -> io::Result<Self> {
        stream.set_nodelay(true)?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream: mio::net::TcpStream::from_std(stream),
            until: Some(Instant::now() + patience),
        })
    }

    /// What `mio` tells the events of.
    pub fn source(&mut self) -> &mut mio::net::TcpStream {
        &mut self.stream
    }

    fn wait_for(&self, event: PollFlags) -> io::Result<()> {
        let Some(until) = self.until else {
            return Ok(());
        };
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let late = "it made no offer in time";
                return Err(io::Error::new(io::ErrorKind::TimedOut, late));
            }
            let mut ready = [PollFd::new(self.stream.as_fd(), event)];
            match nix::poll::poll(&mut ready, left.as_millis() as u16) {
                // A signal to the program says nothing about the connection.
                Ok(0) | Err(Errno::EINTR) => {}
                Ok(_) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl Read for Line {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.wait_for(PollFlags::POLLIN)?;
        self.stream.read(buffer)
    }
}

impl Write for Line {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.wait_for(PollFlags::POLLOUT)?;
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Serves a connection until it is a viewer's. None when it only asked for the
/// status.
pub fn greet(
    line: Line,
    peer: IpAddr,
    admission: Admission,
) -> Result<Option<Arrival>, Box<dyn Error>> {
    let mut start = [0; STATUS_REQUEST.len()];
    line.wait_for(PollFlags::POLLIN)?;
    line.stream.peek(&mut start)?;
    if start == STATUS_REQUEST {
        return Ok(answer_status(line).map(|()| None)?);
    }
    let limits = WebSocketConfig::default()
        .write_buffer_size(0)
        .max_write_buffer_size(LONGEST_MESSAGE)
        .max_message_size(Some(LONGEST_MESSAGE))
        .max_frame_size(Some(LONGEST_MESSAGE));
    let socket = tungstenite::accept_hdr_with_config(line, access::check, Some(limits))
        .map_err(|error| io::Error::other(error.to_string()))?;
    let mut connection = Connection { socket, peer };
    match hear_offer(&mut connection.socket) {
        Ok(offer) => {
            connection.socket.get_mut().until = None;
            Ok(Some(Arrival {
                connection,
                offer,
                admission,
            }))
        }
        Err(error) => {
            connection.end(signaling::end(&error.to_string()));
            Err(error)
        }
    }
}

/// Says what this is, which can be all that the viewer wants to know: one of
/// another major version leaves. Otherwise it makes its offer.
fn hear_offer(socket: &mut WebSocket<Line>) -> Result<SdpOffer, Box<dyn Error>> {
    socket.send(Message::text(signaling::metadata()))?;
    loop {
        match socket.read()? {
            Message::Text(text) => {
                if let Signal::Offer(sdp) = signaling::decode(&text)? {
                    return Ok(SdpOffer::from_sdp_string(&sdp)?);
                }
            }
            Message::Close(_) => return Err("it left without an offer".into()),
            _ => {}
        }
    }
}

/// Tells a viewer that looks for computers that this is one, and no JetKVM.
/// Whoever is connected notices nothing of it.
fn answer_status(mut line: Line) -> io::Result<()> {
    // A connection that is closed with something unread in it takes the
    // answer back, so the request is read to its end, an empty line.
    let request = BufReader::new((&mut line).take(MOST_STATUS_REQUEST));
    for line in request.lines() {
        if line?.is_empty() {
            break;
        }
    }
    let status = json!({"isSetup": true, "source": "guest"}).to_string();
    write!(
        line,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{status}",
        status.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    #[test]
    fn sending_slowly_gives_nobody_more_time() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let upgrade = "GET /webrtc/signaling/client HTTP/1.1\r\n";
        for request in ["GET /device/status HTTP/1.1\r\n", upgrade] {
            let mut stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (accepted, peer) = listener.accept().unwrap();
            let line = Line::new(accepted, Duration::from_millis(500)).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            // One byte after the other, for much longer than that.
            let trickle = thread::spawn(move || {
                for _ in 0..500 {
                    if stream.write_all(b"a").is_err() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            });
            let ended = greet(line, peer.ip(), Admission::default())
                .err()
                .unwrap()
                .to_string();
            assert!(ended.contains("no offer in time"), "{ended}");
            trickle.join().unwrap();
        }
    }
}
