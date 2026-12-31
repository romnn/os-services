//! A connection that is not a viewer's yet. It becomes one with the signed offer
//! of a viewer that is known, or that a code has just paired, and that proves to
//! know the password if this computer has one. Until then nobody else notices it:
//! it has one deadline for all that it sends, however slowly, and little room for
//! it.

use super::{
    access,
    pairing::{Guest, Identity, Known},
    signaling::{self, End},
    Door, House,
};
use jetkvm_desktop_pairing::{
    service::{
        self, Checked, Offer, OfferError, PairError, PairRequest, PasswordRequest,
        PasswordRequired, TooEarly, UncheckedOffer,
    },
    Name, PublicKey, Read as Reading,
};
use serde_json::json;
use socket2::SockRef;
use std::{
    error::Error,
    io::{self, BufRead as _, BufReader, Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    sync::{Arc, PoisonError, Weak},
    time::{Duration, Instant},
};
use tungstenite::{
    protocol::{CloseFrame, WebSocketConfig},
    Message, WebSocket,
};

/// How long a connection has to make its offer, also when it pairs before.
pub const PATIENCE: Duration = Duration::from_secs(10);
/// The longest message of the WebSocket, and the most that waits there to be
/// sent.
const LONGEST_MESSAGE: usize = 64 * 1024;
/// The start of the request that finds the computers a viewer can connect to.
/// A JetKVM answers it too.
const STATUS_REQUEST: &[u8] = b"GET /device/status ";
/// The longest request for the status that is read.
const MOST_STATUS_REQUEST: u64 = 8 * 1024;

/// One of the few connections at a time that are not a viewer's yet. It counts
/// for as long as this lives.
pub type Admission = Arc<()>;

/// A viewer that has made its offer, and has signed it.
pub struct Arrival {
    pub connection: Connection,
    pub caller: Caller,
    /// Where it came in, unless that is closed by now.
    pub door: Weak<Door>,
    pub admission: Admission,
}

/// Who makes an offer that counts.
pub struct Caller {
    pub offer: Offer,
    pub guest: Guest,
    /// Who this computer was, and which password it asked for, when the viewer came.
    pub identity: Arc<Identity>,
}

/// An offer that a viewer has signed that is known now, and what is still to do for
/// it.
struct Signed {
    guest: Guest,
    checked: Checked,
}

/// A viewer's open WebSocket.
pub struct Connection {
    pub socket: WebSocket<Line>,
    pub peer: IpAddr,
}

impl Connection {
    /// Refuses it for this reason, which the log and the viewer get.
    pub fn refuse(&mut self, error: &(dyn Error + 'static)) {
        eprintln!("direct: refused {}: {error}", self.peer);
        self.end(signaling::end(error));
    }

    pub fn end(&mut self, frame: CloseFrame) {
        // Whoever left reads no more.
        let _ = self.socket.close(Some(frame));
    }
}

/// The stream of a connection.
pub struct Line {
    stream: mio::net::TcpStream,
    /// When the time for the whole exchange is over, up to the answer.
    pub until: Instant,
    /// Whether each read and write waits, until then at most. The network thread
    /// never does.
    waits: bool,
}

impl Line {
    pub fn new(stream: TcpStream, patience: Duration) -> io::Result<Self> {
        stream.set_nodelay(true)?;
        // The time limits of a socket count only where a read waits.
        stream.set_nonblocking(false)?;
        Ok(Self {
            stream: mio::net::TcpStream::from_std(stream),
            until: Instant::now() + patience,
            waits: true,
        })
    }

    /// What `mio` tells the events of.
    pub fn source(&mut self) -> &mut mio::net::TcpStream {
        &mut self.stream
    }

    /// Leaves the connection to the network thread, whose reads never wait.
    pub fn hand_over(&mut self) -> io::Result<()> {
        SockRef::from(&self.stream).set_nonblocking(true)?;
        self.waits = false;
        Ok(())
    }

    /// Reads or writes once, for no longer than there is time.
    fn once<T>(&self, mut act: impl FnMut(&mio::net::TcpStream) -> io::Result<T>) -> io::Result<T> {
        use io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
        let late = || io::Error::new(TimedOut, "it made no offer in time");
        if !self.waits {
            return act(&self.stream);
        }
        loop {
            let left = self.until.saturating_duration_since(Instant::now());
            // For the systems, no time at all is no limit.
            if left < Duration::from_millis(1) {
                return Err(late());
            }
            let socket = SockRef::from(&self.stream);
            socket.set_read_timeout(Some(left))?;
            socket.set_write_timeout(Some(left))?;
            match act(&self.stream) {
                // A signal to the program says nothing about the connection.
                Err(error) if error.kind() == Interrupted => {}
                // The name that Unix has for it is the second one.
                Err(error) if matches!(error.kind(), TimedOut | WouldBlock) => return Err(late()),
                done => return done,
            }
        }
    }
}

impl Read for Line {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.once(|mut stream| stream.read(buffer))
    }
}

impl Write for Line {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.once(|mut stream| stream.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Serves a connection until it is a viewer's. None when it only asked for the
/// status, or was refused.
pub fn greet(
    line: Line,
    peer: IpAddr,
    admission: Admission,
    house: &House,
    door: Weak<Door>,
) -> Result<Option<Arrival>, Box<dyn Error>> {
    let mut start = [0; STATUS_REQUEST.len()];
    line.once(|stream| stream.peek(&mut start))?;
    if start == STATUS_REQUEST {
        return Ok(answer_status(line, house).map(|()| None)?);
    }
    let limits = WebSocketConfig::default()
        .write_buffer_size(0)
        .max_write_buffer_size(LONGEST_MESSAGE)
        .max_message_size(Some(LONGEST_MESSAGE))
        .max_frame_size(Some(LONGEST_MESSAGE));
    let socket = tungstenite::accept_hdr_with_config(line, access::check, Some(limits))
        .map_err(|error| io::Error::other(error.to_string()))?;
    let mut connection = Connection { socket, peer };
    let caller = hear_offer(&mut connection.socket, house).and_then(|caller| {
        if caller.is_some() {
            connection.socket.get_mut().hand_over()?;
        }
        Ok(caller)
    });
    match caller {
        Ok(Some(caller)) => {
            return Ok(Some(Arrival {
                connection,
                caller,
                door,
                admission,
            }))
        }
        Ok(None) => connection.end(signaling::answered()),
        Err(error) => connection.refuse(&*error),
    }
    // A viewer sends its offer right after what this can be about. A connection that
    // closes with something unread is reset, and on Windows the viewer then loses
    // the reason. So the viewer closes first, or its time is over.
    while connection.socket.read().is_ok() {}
    Ok(None)
}

/// Says who this is, which can be all that the viewer wants to know: one of
/// another major version leaves. Otherwise it makes its offer, after it has
/// paired if it is not known here. None when it has an answer already, and has to
/// come back with the password or later.
fn hear_offer(
    socket: &mut WebSocket<Line>,
    house: &House,
) -> Result<Option<Caller>, Box<dyn Error>> {
    let version = crate::protocol::SENDER_VERSION;
    let identity = house.identities.read()?;
    let Identity { key, password } = &*identity;
    let connection =
        service::Connection::new(key.clone(), house.name.clone(), version, password.clone());
    socket.send(Message::text(connection.message()))?;
    let message = hear(socket, connection, |connection, text| {
        Ok(connection.read(text)?)
    })?;
    let Signed { guest, checked } = match message {
        service::Message::Pair(request) => pair(socket, house, request)?,
        service::Message::Offer(offer) => check(house, offer)?,
    };
    // The connection can have begun before a change of the password or the key.
    house.identities.read_and_check(&identity)?;
    let offer = match checked {
        Checked::Offer(offer) => offer,
        Checked::PasswordRequired(PasswordRequired { message, .. }) => {
            eprintln!("direct: {} is asked for the password", guest.name);
            socket.send(Message::text(message))?;
            return Ok(None);
        }
        Checked::Password(request) => match prove(socket, house, *request, &guest.name, &identity)?
        {
            Some(offer) => offer,
            None => return Ok(None),
        },
    };
    Ok(Some(Caller {
        offer,
        guest,
        identity,
    }))
}

/// Takes the offer of a viewer that is known.
fn check(house: &House, offer: UncheckedOffer) -> Result<Signed, Box<dyn Error>> {
    let known = house.store.known();
    let mut guest = None;
    let is_known = |key: &PublicKey| {
        guest = known.guest(key).cloned();
        guest.is_some()
    };
    let checked = offer.check(is_known).map_err(|error| match error {
        OfferError::NotKnown => not_known(&known),
        other => other.into(),
    })?;
    Ok(Signed {
        guest: guest.ok_or(End::NotKnown)?,
        checked,
    })
}

/// Has the viewer called `name` prove that it knows the password. None when it has
/// to wait before it may try again.
fn prove(
    socket: &mut WebSocket<Line>,
    house: &House,
    request: PasswordRequest,
    name: &Name,
    identity: &Identity,
) -> Result<Option<Offer>, Box<dyn Error>> {
    let tries = || house.tries.lock().unwrap_or_else(PoisonError::into_inner);
    let answered = request.answer(&mut tries(), Instant::now());
    let exchange = match answered {
        Ok(exchange) => exchange,
        Err(TooEarly { message }) => {
            eprintln!("direct: {name} tries the password too early");
            socket.send(Message::text(message))?;
            return Ok(None);
        }
    };
    socket.send(Message::text(exchange.message()))?;
    // One with another password sees that in this message, and leaves.
    let offer = hear(socket, exchange, |exchange, text| {
        // Comes before the proof is read, which would otherwise end the count of the
        // tries of a newer password.
        house.identities.read_and_check(identity)?;
        Ok(exchange.read(&mut tries(), text)?)
    })
    .inspect_err(|_| eprintln!("direct: {name} did not prove that it knows the password"))?;
    Ok(Some(offer))
}

/// Lets a viewer in that knows the code, and takes its offer. The viewer is saved
/// before it gets an answer, as one that has an answer can come back.
fn pair(
    socket: &mut WebSocket<Line>,
    house: &House,
    request: PairRequest,
) -> Result<Signed, Box<dyn Error>> {
    let (codes, _) = house.pairing.as_ref().ok_or(End::NoCode)?;
    let store = &house.store;
    let exchange = codes.use_valid(store, |code| code.answer(request));
    let exchange = exchange.and_then(Result::ok).ok_or(End::NoCode)?;
    socket.send(Message::text(exchange.message()))?;
    let proven = hear(socket, exchange, |exchange, text| {
        match codes.use_valid(store, |code| exchange.read(code, text)) {
            None | Some(Err(PairError::NotValid)) => Err(End::NoCode.into()),
            Some(read) => Ok(read?),
        }
    })?;
    let checked = hear(socket, proven, |proven, text| {
        proven.read(text).map_err(|error| match error {
            OfferError::NotKnown => End::NotKnown.into(),
            other => other.into(),
        })
    })?;
    let paired = match &checked {
        Checked::Offer(offer) => offer.paired(),
        Checked::PasswordRequired(required) => required.paired.as_ref(),
        Checked::Password(_) => None,
    };
    let paired = paired.ok_or(End::NotKnown)?;
    let guest = store.add(paired.key(), paired.name()).map_err(|error| {
        eprintln!("direct: {error}");
        "OS Services on this computer could not save the viewer"
    })?;
    let Guest { name, key, .. } = &guest;
    eprintln!("direct: a code paired the viewer {name}, {key}");
    Ok(Signed { guest, checked })
}

/// Waits for the message that is due after `step`, over those that this version
/// does not know.
fn hear<Step, Next>(
    socket: &mut WebSocket<Line>,
    mut step: Step,
    read: impl Fn(Step, &str) -> Result<Reading<Next, Step>, Box<dyn Error>>,
) -> Result<Next, Box<dyn Error>> {
    loop {
        match socket.read()? {
            Message::Text(text) => match read(step, &text)? {
                Reading::Next(next) => return Ok(next),
                Reading::Unknown(same) => step = same,
            },
            Message::Close(_) => return Err("it left without an offer".into()),
            _ => {}
        }
    }
}

/// Why a viewer is refused that is in no list. While one of them cannot be read,
/// all hear that, and nobody learns whether another one has them.
fn not_known(known: &Known) -> Box<dyn Error> {
    match known.unreadable() {
        Some(unreadable) => {
            eprintln!("direct: {unreadable}");
            unreadable.told.clone().into()
        }
        None => End::NotKnown.into(),
    }
}

/// Tells a viewer that looks for computers that this is one, and no JetKVM.
/// Whoever is connected notices nothing of it.
fn answer_status(mut line: Line, house: &House) -> io::Result<()> {
    // A connection that is closed with something unread in it takes the
    // answer back, so the request is read to its end, an empty line.
    let request = BufReader::new((&mut line).take(MOST_STATUS_REQUEST));
    let mut hosts = Vec::new();
    for line in request.lines() {
        let line = line?;
        if line.is_empty() {
            break;
        }
        match line.split_once(':') {
            Some((name, value)) if name.eq_ignore_ascii_case("host") => {
                hosts.push(value.trim().to_owned());
            }
            _ => {}
        }
    }
    let mut status = json!({"isSetup": true, "source": "guest"});
    // A web page can have its own name point here, and then read the answer. It
    // cannot have the browser ask for an address.
    if !hosts.is_empty() && hosts.iter().all(|host| is_address(host)) {
        // Without its key it names nothing, as for a page.
        if let Ok(identity) = house.identities.read() {
            status["key"] = json!(identity.key.public());
            status["name"] = json!(house.name);
        }
    }
    let status = status.to_string();
    write!(
        line,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{status}",
        status.len()
    )
}

/// Whether the `Host` of a request is an IP address, with a port or without.
fn is_address(host: &str) -> bool {
    let alone = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'));
    host.parse::<SocketAddr>().is_ok() || alone.unwrap_or(host).parse::<IpAddr>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    fn refusal(line: Line, peer: IpAddr) -> String {
        let folder = tempfile::tempdir().unwrap();
        let house = House::in_folder(folder.path());
        let ended = greet(line, peer, Admission::default(), &house, Weak::new());
        ended.err().unwrap().to_string()
    }

    #[test]
    fn sending_slowly_gives_nobody_more_time() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let upgrade = "GET /webrtc/signaling/client HTTP/1.1\r\n";
        for request in ["GET /device/status HTTP/1.1\r\n", upgrade] {
            let mut stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (accepted, peer) = listener.accept().unwrap();
            let began = Instant::now();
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
            let ended = refusal(line, peer.ip());
            assert!(ended.contains("no offer in time"), "{ended}");
            assert!(began.elapsed() < Duration::from_secs(5));
            trickle.join().unwrap();
        }
    }

    #[test]
    fn who_says_nothing_has_no_more_time() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _silent = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, peer) = listener.accept().unwrap();
        let (began, patience) = (Instant::now(), Duration::from_millis(500));
        let line = Line::new(accepted, patience).unwrap();
        let ended = refusal(line, peer.ip());
        assert!(ended.contains("no offer in time"), "{ended}");
        let took = began.elapsed();
        assert!(
            took >= patience / 2 && took < Duration::from_secs(5),
            "{took:?}"
        );
    }
    #[test]
    fn an_address_is_no_name() {
        for address in [
            "100.64.0.7",
            "100.64.0.7:8080",
            "[fd7a:115c:a1e0::1]:8080",
            "[::1]",
        ] {
            assert!(is_address(address), "{address}");
        }
        for name in [
            "office",
            "office:8080",
            "localhost",
            "",
            // A browser takes each of these for an address, or as good as one.
            "100.64.0.1.example.com:8080",
            "100.64.0.1.:8080",
            "0x64400001:8080",
            "1681915905:8080",
        ] {
            assert!(!is_address(name), "{name}");
        }
    }
}
