//! The service and its viewers on one computer. The threads that capture and
//! control it do not run, so nothing of the computer is read or changed.

use super::{microphone::Microphones, sound::Sounds, video::Stream, *};
use crate::video::{clock::now_us, scene::Scene};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use jetkvm_desktop_pairing::{
    service::PasswordRegistration,
    viewer::{self, Introduction, Occupied, Place, Proof, Reply},
    Code, KeyPair, Password, PublicKey, Read as Reading,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    io::{Read as _, Write as _},
    sync::{Mutex, OnceLock},
    time::{Instant, SystemTime},
};
use str0m::{
    change::{SdpAnswer, SdpOffer, SdpPendingOffer},
    channel::{ChannelConfig, ChannelData, ChannelId},
    crypto::{
        dtls::SrtpProfile, CryptoProvider, SrtpProvider, SupportedAeadAes128Gcm,
        SupportedAeadAes256Gcm, SupportedAes128CmSha1_80,
    },
    media::{Direction, MediaKind},
    net::{Protocol, Receive},
    Candidate, Event, Input, Output, Rtc, RtcConfig,
};
use tungstenite::{Message, WebSocket};

/// How long a test waits for what has to come, also on a computer that is busy.
const PATIENCE: Duration = Duration::from_secs(60);

/// Where most viewers of the tests come, and an address in another network.
const HERE: &str = "127.0.0.1";
const OTHER: &str = "::1";

/// What a picture shows whose capture does not know since when.
const UNKNOWN: Scene = Scene {
    changed_us: None,
    pointer: true,
};

/// Ends the service when a test ends, also when it fails.
struct End<'a>(&'a AtomicBool);

impl Drop for End<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// A house whose door takes connections, without anybody behind it who serves
/// the viewers.
struct Entrance<'a> {
    house: &'a House,
    door: &'a Door,
    poll: Poll,
    waker: &'a Arc<Waker>,
    /// Those who made an offer.
    arrivals: mpsc::Receiver<Arrival>,
    /// Whether its network is there.
    is_there: &'a AtomicBool,
}

/// Doors at a port that the system picks for the first one, and where the offers
/// arrive.
fn doors(
    house: &Arc<House>,
    waker: &Arc<Waker>,
    poll: &Poll,
    first: Look,
) -> (Doors, mpsc::Receiver<Arrival>) {
    let (viewers, arrivals) = mpsc::channel();
    let mut doors = Doors {
        port: 0,
        open: Vec::new(),
        callers: Poll::new().unwrap(),
        packets: poll.registry().try_clone().unwrap(),
        house: house.clone(),
        viewers,
        waker: waker.clone(),
    };
    assert!(doors.follow(first).is_empty());
    doors.port = doors.open[0].listener.local_addr().unwrap().port();
    (doors, arrivals)
}

/// A look that finds these loopback addresses.
fn finds(addresses: &[&str]) -> Look {
    let place = |address: &&str| access::look_at(address.parse().unwrap()).unwrap().places;
    Look {
        places: addresses.iter().flat_map(place).collect(),
        ..Look::default()
    }
}

fn with_entrance(stage: Stage, test: impl FnOnce(Entrance<'_>, End<'_>)) {
    let folder = tempfile::tempdir().unwrap();
    let store = Store::in_folder(folder.path());
    // At the sign-in screen, the service makes none.
    store.key().unwrap();
    let house = Arc::new(House::open(&store, stage).unwrap());
    let poll = Poll::new().unwrap();
    let waker = Arc::new(Waker::new(poll.registry(), WAKE).unwrap());
    let (mut doors, arrivals) = doors(&house, &waker, &poll, finds(&[HERE]));
    let door = doors.open[0].clone();
    let shutdown = AtomicBool::new(false);
    let is_there = AtomicBool::new(true);
    thread::scope(|scope| {
        let end = End(&shutdown);
        let (shutdown, is_there) = (&shutdown, &is_there);
        let look = || {
            let is_there = is_there.load(Ordering::Relaxed);
            Ok(finds(if is_there { &[HERE] } else { &[] }))
        };
        scope.spawn(move || doors.keep(look, shutdown));
        let entrance = Entrance {
            house: &house,
            door: &door,
            poll,
            waker: &waker,
            arrivals,
            is_there,
        };
        test(entrance, end);
    });
}

/// The service, whose viewers get neither pictures nor control.
struct Service {
    /// Where it takes connections.
    address: SocketAddr,
    /// Where it takes packets.
    packets: SocketAddr,
    threads: Unheard,
    key: PublicKey,
    store: Store,
}

impl Service {
    /// Makes the key of a viewer that is known by this name.
    fn knows(&self, name: &str) -> KeyPair {
        know(&self.store, name)
    }
}

fn know(store: &Store, name: &str) -> KeyPair {
    let pair = KeyPair::generate();
    store.add(pair.public(), &Name::new(name).unwrap()).unwrap();
    pair
}

fn forget_all(store: &Store) {
    fs::remove_file(store.folder.join("paired.toml")).unwrap();
}

/// Where the messages to the threads go, which do not run.
struct Unheard {
    #[cfg(target_os = "linux")]
    awake: mpsc::Receiver<awake::Request>,
    streams: mpsc::Receiver<Stream>,
    inputs: mpsc::Receiver<input::Session>,
    clipboards: mpsc::Receiver<clipboard::Session>,
    _files: mpsc::Receiver<files::Session>,
    pointers: mpsc::Receiver<pointer::Session>,
    sounds: mpsc::Receiver<sound::Session>,
    microphones: mpsc::Receiver<microphone::Session>,
    displays: mpsc::Receiver<displays::Session>,
}

/// The sound and the microphone, whose threads do not run.
fn unheard_audio(
    settings: &Settings,
    sounds: mpsc::Sender<sound::Session>,
    microphones: mpsc::Sender<microphone::Session>,
) -> Audio {
    Audio::new(
        settings,
        || {
            Some(Sounds {
                sessions: sounds,
                is_available: || true,
            })
        },
        || Microphones {
            sessions: Some(microphones),
            #[cfg(target_os = "macos")]
            worker: std::thread::current(),
            missing: || Some("Install the driver"),
        },
    )
}

/// Serves those who arrive until the end, with the look at the lists and the
/// worker for copies as the only threads behind it.
/// No test asks that worker for the clipboard or for files.
fn serve_arrivals<'scope>(
    scope: &'scope thread::Scope<'scope, '_>,
    house: &'scope House,
    waker: &'scope Arc<Waker>,
    mut poll: Poll,
    arrivals: mpsc::Receiver<Arrival>,
    shutdown: &'scope AtomicBool,
    pointer_source: fn(mpsc::Sender<pointer::Session>) -> pointer::Source,
) -> Unheard {
    let settings = Settings::load(&house.store.settings);
    let (streams, wanted) = mpsc::channel();
    let (inputs, entered) = mpsc::channel();
    let (clipboards, shared) = mpsc::channel();
    let (files, received) = mpsc::channel();
    let (seats, taken) = mpsc::channel();
    let (pointers, looks) = mpsc::channel();
    let (sounds, heard) = mpsc::channel();
    #[cfg(target_os = "linux")]
    let (awake, requests) = mpsc::channel();
    let (microphones, voices) = mpsc::channel();
    let (displays, choosers) = mpsc::channel();
    let desktop = Desktop {
        #[cfg(target_os = "linux")]
        awake: Some(awake),
        clipboards,
        copies: copied::start(scope, waker),
        allow_file_copy: false,
        files,
        displays,
        audio: unheard_audio(&settings, sounds, microphones),
        pointers: pointer_source(pointers),
        terminal: settings.allow_terminal,
    };
    let threads = Threads {
        streams,
        inputs,
        seats,
        desktop: house.stage.has_desktop().then_some(desktop),
        video_limit: settings.video.direct,
        identities: house.identities.clone(),
        waker: waker.clone(),
    };
    scope.spawn(move || watch::run(taken, &house.store, &house.identities, waker));
    scope.spawn(move || serve_viewers(&mut poll, &arrivals, &threads, shutdown));
    Unheard {
        #[cfg(target_os = "linux")]
        awake: requests,
        streams: wanted,
        inputs: entered,
        clipboards: shared,
        _files: received,
        pointers: looks,
        sounds: heard,
        microphones: voices,
        displays: choosers,
    }
}

fn with_service(test: impl FnOnce(&Service)) {
    with_service_at(Stage::Ordinary, "", test);
}

fn with_service_at(stage: Stage, settings: &str, test: impl FnOnce(&Service)) {
    with_pointer_source(stage, settings, pointer::Source::Watch, test);
}

fn with_pointer_source(
    stage: Stage,
    settings: &str,
    pointer_source: fn(mpsc::Sender<pointer::Session>) -> pointer::Source,
    test: impl FnOnce(&Service),
) {
    with_entrance(stage, |entrance, end| {
        let Entrance {
            house,
            door,
            poll,
            waker,
            arrivals,
            is_there: _,
        } = entrance;
        fs::write(&house.store.settings, settings).unwrap();
        let shutdown = end.0;
        thread::scope(|scope| {
            let _end = end;
            test(&Service {
                address: door.listener.local_addr().unwrap(),
                packets: door.address,
                threads: serve_arrivals(
                    scope,
                    house,
                    waker,
                    poll,
                    arrivals,
                    shutdown,
                    pointer_source,
                ),
                key: house.store.key().unwrap().public(),
                store: house.store.clone(),
            });
        });
    });
}

/// Opens a viewer's WebSocket. None when there is no room for one more.
fn upgrade(address: SocketAddr) -> Option<WebSocket<Line>> {
    let stream = Line::new(TcpStream::connect(address).unwrap(), PATIENCE).unwrap();
    let url = format!("ws://{address}/webrtc/signaling/client");
    Some(tungstenite::client(url, stream).ok()?.0)
}

/// Opens a viewer's WebSocket up to where its offer comes.
fn open(address: SocketAddr) -> (WebSocket<Line>, Introduction) {
    let mut socket = upgrade(address).expect("there is room for a viewer");
    let own = crate::protocol::SENDER_VERSION.parse().unwrap();
    let introduction = Introduction::read(&hear(&mut socket), &own).unwrap();
    (socket, introduction.unwrap())
}

fn hear(socket: &mut WebSocket<Line>) -> String {
    socket.read().unwrap().into_text().unwrap().to_string()
}

fn say(socket: &mut WebSocket<Line>, message: &str) {
    socket.send(Message::text(message)).unwrap();
}

/// The message that was due, which the service has sent.
fn due<Next, Same>(read: Reading<Next, Same>) -> Next {
    match read {
        Reading::Next(next) => next,
        Reading::Unknown(_) => panic!("another message"),
    }
}

/// A signed offer of this viewer, with this session description.
fn offer(introduction: Introduction, key: &KeyPair, sdp: &str) -> viewer::Offer {
    let computer = introduction.key();
    let computer = introduction.recognize(&computer, None).unwrap();
    computer.offer(key, sdp, None)
}

/// What this message says to an offer that is through with the password, if there is
/// one.
fn place(sent: viewer::Offer, message: &str) -> Place {
    match due(sent.read(message).unwrap()) {
        Reply::Answer(answer) => answer.place,
        Reply::Challenge(_) => panic!("it asks for the password"),
    }
}

/// The code and the reason that the service ends this connection with, before it
/// says anything else.
fn end(socket: &mut WebSocket<Line>) -> (u16, String) {
    match socket.read().unwrap() {
        Message::Close(Some(frame)) => (frame.code.into(), frame.reason.to_string()),
        other => panic!("{other:?}"),
    }
}

/// The WebRTC peer of a viewer before it connects.
struct Peer {
    udp: std::net::UdpSocket,
    rtc: Rtc,
    pending: SdpPendingOffer,
    /// Its session description. It names no address: the service finds that with
    /// the first packet.
    sdp: String,
}

impl Peer {
    fn new() -> Self {
        Self::with(RtcConfig::new(), Some(MediaKind::Video))
    }

    fn with(takes: RtcConfig, media: Option<MediaKind>) -> Self {
        Self::at(HERE, takes, media)
    }

    /// One that is in the network of this address.
    fn at(ip: &str, takes: RtcConfig, media: Option<MediaKind>) -> Self {
        let ip: IpAddr = ip.parse().unwrap();
        let udp = std::net::UdpSocket::bind((ip, 0)).unwrap();
        let mut rtc = takes.build(Instant::now());
        rtc.add_local_candidate(Candidate::host(udp.local_addr().unwrap(), "udp").unwrap());
        let mut wanted = rtc.sdp_api();
        if let Some(kind) = media {
            // The line for the sound is the one for the viewer's voice too.
            let direction = match kind {
                MediaKind::Audio => Direction::SendRecv,
                MediaKind::Video => Direction::RecvOnly,
            };
            wanted.add_media(kind, direction, None, None, None);
        }
        for label in ["rpc", "hidrpc", "of-a-later-viewer"] {
            wanted.add_channel(label.into());
        }
        let (wanted, pending) = wanted.apply().unwrap();
        let sdp = wanted.to_sdp_string();
        let lines = sdp.lines().filter(|line| !line.contains("candidate"));
        Self {
            udp,
            rtc,
            pending,
            sdp: lines.flat_map(|line| [line, "\r\n"]).collect(),
        }
    }

    /// Makes the offer, and leaves the answer for later.
    fn arrive(self, service: &Service, key: &KeyPair, take_over: Option<&Occupied>) -> Client {
        self.arrive_at(service.address, service, key, take_over)
    }

    /// The same at another door of the service.
    fn arrive_at(
        self,
        address: SocketAddr,
        service: &Service,
        key: &KeyPair,
        take_over: Option<&Occupied>,
    ) -> Client {
        let (socket, introduction) = open(address);
        let computer = introduction.recognize(&service.key, None).unwrap();
        let sent = computer.offer(key, &self.sdp, take_over);
        self.send(socket, sent)
    }

    fn send(self, mut socket: WebSocket<Line>, sent: viewer::Offer) -> Client {
        say(&mut socket, sent.message());
        Client {
            socket,
            udp: self.udp,
            rtc: self.rtc,
            waits: Some((sent, self.pending)),
            channels: HashMap::new(),
            told: Vec::new(),
            answers: Vec::new(),
            pictures: Vec::new(),
        }
    }
}

/// A viewer that has made its offer.
struct Client {
    socket: WebSocket<Line>,
    udp: std::net::UdpSocket,
    rtc: Rtc,
    /// What the answer is for, until it is there.
    waits: Option<(viewer::Offer, SdpPendingOffer)>,
    /// Its channels that are open, by their labels.
    channels: HashMap<String, ChannelId>,
    /// What it was told on the channel for calls.
    told: Vec<Value>,
    /// What came on its other channels.
    answers: Vec<ChannelData>,
    pictures: Vec<Vec<u8>>,
}

impl Client {
    /// A viewer that the service serves.
    fn connect(service: &Service, key: &KeyPair) -> Self {
        let mut client = Peer::new().arrive(service, key, None);
        client.take_seat();
        client
    }

    /// Reads the answer. Returns who else has the place, if somebody has.
    fn take_answer(&mut self) -> Option<Occupied> {
        let (sent, pending) = self.waits.take().unwrap();
        match place(sent, &hear(&mut self.socket)) {
            Place::Given { sdp } => {
                let answer = SdpAnswer::from_sdp_string(&sdp).unwrap();
                self.rtc.sdp_api().accept_answer(pending, answer).unwrap();
                None
            }
            Place::Occupied(other) => Some(other),
            other => panic!("{other:?}"),
        }
    }

    fn take_seat(&mut self) {
        assert_eq!(self.take_answer(), None);
        self.wait_until(|client| client.channels.len() == 3);
    }

    /// Sends and receives what there is now.
    fn step(&mut self) {
        let due = loop {
            match self.rtc.poll_output().unwrap() {
                Output::Timeout(due) => break due,
                Output::Transmit(packet) => {
                    let _ = self.udp.send_to(&packet.contents, packet.destination);
                }
                Output::Event(Event::ChannelOpen(id, label)) => {
                    self.channels.insert(label, id);
                }
                Output::Event(Event::ChannelData(data))
                    if Some(&data.id) == self.channels.get("rpc") =>
                {
                    self.told.push(serde_json::from_slice(&data.data).unwrap());
                }
                Output::Event(Event::ChannelData(data)) => self.answers.push(data),
                Output::Event(Event::MediaData(media)) => self.pictures.push(media.data.to_vec()),
                Output::Event(_) => {}
            }
        };
        let wait = due.saturating_duration_since(Instant::now());
        let wait = wait.clamp(Duration::from_millis(1), Duration::from_millis(20));
        self.udp.set_read_timeout(Some(wait)).unwrap();
        let mut buffer = [0; 2_000];
        let received = self.udp.recv_from(&mut buffer);
        let now = Instant::now();
        let input = match received {
            Ok((length, source)) => {
                let to = self.udp.local_addr().unwrap();
                let packet = Receive::new(Protocol::Udp, source, to, &buffer[..length]);
                Input::Receive(now, packet.unwrap())
            }
            Err(_) => Input::Timeout(now),
        };
        self.rtc.handle_input(input).unwrap();
    }

    /// Goes on until the service closes the WebSocket, and returns how it did.
    fn step_to_the_end(&mut self) -> (u16, String) {
        self.socket.get_mut().hand_over().unwrap();
        let until = Instant::now() + PATIENCE;
        loop {
            assert!(Instant::now() < until, "the connection goes on");
            match self.socket.read() {
                Ok(Message::Close(Some(frame))) => {
                    return (frame.code.into(), frame.reason.to_string())
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.step();
                }
                Err(error) => panic!("{error}"),
            }
        }
    }

    fn wait_until(&mut self, mut done: impl FnMut(&mut Self) -> bool) {
        let until = Instant::now() + PATIENCE;
        while !done(self) {
            assert!(Instant::now() < until, "it was told {:?}", self.told);
            self.step();
        }
    }

    /// The first message like this, once it is there.
    fn hear(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        let mut heard = None;
        self.wait_until(|client| {
            heard = client.told.iter().position(&wanted);
            heard.is_some()
        });
        self.told.remove(heard.unwrap())
    }

    /// Waits until it hears that the display `shown` is there, that the one it wants is
    /// "studio", and that the one `failed` cannot be captured.
    fn hears_of(&mut self, shown: &str, failed: &str) -> Value {
        let is_as_said = |display: &Value| {
            let is = |id: &str| json!(display["id"] == id);
            let marks = [&display["shown"], &display["wanted"], &display["failed"]];
            marks == [&is(shown), &is("studio"), &is(failed)]
        };
        self.hear(|message| {
            let displays = message["params"]["guestDisplays"].as_array();
            displays.is_some_and(|displays| !displays.is_empty() && displays.iter().all(is_as_said))
        })
    }

    fn send(&mut self, label: &str, data: &[u8]) {
        let mut channel = self.rtc.channel(self.channels[label]).unwrap();
        assert!(channel.write(false, data).unwrap());
    }

    fn call(&mut self, id: u32, method: &str, params: &Value) -> Value {
        let call = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send("rpc", call.to_string().as_bytes());
        self.hear(|message| message["id"] == id)
    }

    /// Whether the service still serves it.
    fn is_served(&mut self) -> bool {
        self.call(1, "getVideoState", &json!({}))["result"].is_object()
    }

    /// The name of the one who took its place.
    fn is_replaced_by(&mut self) -> Value {
        self.hear(|message| message["method"] == "otherSessionConnected")["params"]["by"].take()
    }
}

/// The codes that a viewer tells apart: it goes on trying, or stops.
const REFUSED: u16 = 1011;
const NOT_KNOWN: u16 = 4401;
const NO_CODE: u16 = 4403;
const TAKEN_OVER: u16 = 4409;

#[cfg(target_os = "linux")]
#[test]
fn only_a_connected_viewer_keeps_the_computer_awake() {
    with_service(|service| {
        let key = service.knows("viewer");
        let mut viewer = Peer::with(RtcConfig::new(), None).arrive(service, &key, None);
        assert_eq!(viewer.take_answer(), None);
        assert!(service.threads.awake.try_recv().is_err());

        // Even a viewer without video keeps the computer awake.
        viewer.wait_until(|client| client.channels.contains_key("rpc"));
        let request = service.threads.awake.try_recv().unwrap();
        assert!(viewer.is_served());

        // The bus reads the first viewer's handshake but never answers.
        let (client, mut bus) = std::os::unix::net::UnixStream::pair().unwrap();
        bus.set_read_timeout(Some(PATIENCE)).unwrap();
        let connect = zbus::connection::Builder::unix_stream(client).build();
        request
            .try_send(Box::new(zruntime::spawn(connect)))
            .unwrap();
        bus.read_exact(&mut [0]).unwrap();

        // A takeover cancels that wait and gives the new viewer its own inhibitors.
        let mut next = Client::connect(service, &key);
        assert!(request.is_closed());
        bus.read_to_end(&mut Vec::new()).unwrap();
        let request = service.threads.awake.try_recv().unwrap();
        let (held, released) = mpsc::channel::<()>();
        request.try_send(Box::new(held)).unwrap();
        assert!(next.is_served());
        assert_eq!(released.try_recv(), Err(mpsc::TryRecvError::Empty));
        drop(next);
        assert_eq!(
            released.recv_timeout(PATIENCE),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(request.try_send(Box::new(())).is_err());
    });
}

#[test]
fn whoever_makes_no_offer_that_can_be_fulfilled_changes_nothing() {
    with_service(|service| {
        let laptop = service.knows("laptop");
        let mut first = Client::connect(service, &laptop);
        let _capture = service.threads.streams.try_recv().unwrap();

        // One waits for something, and one wanted to know the version.
        let _silent = TcpStream::connect(service.address).unwrap();
        drop(open(service.address));
        assert!(first.is_served());

        let (mut socket, _) = open(service.address);
        // The service can close before it has read all.
        let _ = socket.send(Message::text("x".repeat(100_000)));
        while socket.read().is_ok() {}
        assert!(first.is_served());

        // The others have the same key, and so a right to the place.
        let (mut socket, introduction) = open(service.address);
        let nonsense = offer(introduction, &laptop, "nonsense");
        say(&mut socket, nonsense.message());
        assert_eq!(end(&mut socket).0, REFUSED);
        assert!(first.is_served());

        let other_codecs = RtcConfig::new().clear_codecs().enable_vp8(true);
        let unfit = Peer::with(other_codecs, Some(MediaKind::Video));
        let mut unfit = unfit.arrive(service, &laptop, None);
        let reason = "the viewer takes neither H.265 nor H.264".to_owned();
        assert_eq!(end(&mut unfit.socket), (REFUSED, reason));
        assert!(first.is_served());

        // One without a window wants no video.
        let mut second = Peer::with(RtcConfig::new(), None).arrive(service, &laptop, None);
        second.take_seat();
        assert_eq!(end(&mut first.socket).0, TAKEN_OVER);
        assert!(second.is_served());
        assert!(service.threads.streams.try_recv().is_err());
    });
}

/// A device comes back before the service has noticed that it was gone.
#[test]
fn a_viewer_gets_its_own_place_back() {
    with_service(|service| {
        let laptop = service.knows("laptop");
        let mut served = Client::connect(service, &laptop);
        let mut connects = Peer::new().arrive(service, &laptop, None);
        assert_eq!(served.is_replaced_by(), "laptop");
        assert_eq!(end(&mut served.socket).0, TAKEN_OVER);
        // Of two that come at once, the last one gets the place.
        let mut last = Peer::new().arrive(service, &laptop, None);
        assert_eq!(connects.take_answer(), None);
        assert_eq!(end(&mut connects.socket).0, TAKEN_OVER);
        last.take_seat();
        assert!(last.is_served());
    });
}

/// One that comes back by itself leaves the place to another viewer of the same
/// computer, which has the same key, and gets it once that one is gone.
#[test]
fn who_asks_for_a_free_place_replaces_nobody() {
    with_service(|service| {
        let key = service.knows("laptop");
        let mut first = Client::connect(service, &key);
        let come_back = || {
            let peer = Peer::new();
            let (socket, introduction) = open(service.address);
            let computer = introduction.recognize(&service.key, None).unwrap();
            let sent = computer.offer_if_free(&key, &peer.sdp);
            peer.send(socket, sent)
        };
        assert!(come_back().take_answer().is_some());
        assert!(first.is_served());

        drop(first);
        until(|| come_back().take_answer().is_none());
    });
}

#[test]
fn another_viewer_takes_over_only_from_the_one_it_names() {
    with_service(|service| {
        let [laptop, tablet, phone] = ["laptop", "tablet", "phone"].map(|name| service.knows(name));
        let mut served = Client::connect(service, &laptop);

        // It learns who is there, and the connection ends without an error.
        let mut asks = Peer::new().arrive(service, &tablet, None);
        let laptop_is_there = asks.take_answer().unwrap();
        assert_eq!(laptop_is_there.name().as_str(), "laptop");
        assert_eq!(end(&mut asks.socket), (1000, String::new()));
        assert!(served.is_served());

        let mut takes_over = Peer::new().arrive(service, &tablet, Some(&laptop_is_there));
        assert_eq!(served.is_replaced_by(), "tablet");
        assert_eq!(end(&mut served.socket).0, TAKEN_OVER);
        takes_over.take_seat();
        assert!(takes_over.is_served());

        // Its user agreed to replace the laptop, and nobody else.
        let mut late = Peer::new().arrive(service, &phone, Some(&laptop_is_there));
        assert_eq!(late.take_answer().unwrap().name().as_str(), "tablet");
        assert!(takes_over.is_served());
    });
}

/// Whoever is asked whether to take over reads the name that the lists have now.
#[test]
fn a_connected_viewer_can_get_another_name() {
    with_service(|service| {
        let [renamed, tablet] = [(); 2].map(|()| KeyPair::generate());
        let settings = |name: &str| {
            let (key, other) = (renamed.public(), tablet.public());
            let lines = format!("[viewers]\n{name} = \"{key}\"\ntablet = \"{other}\"\n");
            fs::write(&service.store.settings, lines).unwrap();
        };
        settings("laptop");
        let mut served = Client::connect(service, &renamed);
        settings("desk");
        // The service looks at least once meanwhile.
        let since = Instant::now();
        served.wait_until(|_| since.elapsed() > Duration::from_secs(2));
        let mut asks = Peer::new().arrive(service, &tablet, None);
        assert_eq!(asks.take_answer().unwrap().name().as_str(), "desk");
        assert!(served.is_served());
    });
}

#[test]
fn a_viewer_that_is_not_known_changes_nothing_and_learns_nothing() {
    with_service(|service| {
        let laptop = service.knows("laptop");
        let mut served = Client::connect(service, &laptop);

        let mut stranger = Peer::new().arrive(service, &KeyPair::generate(), None);
        let refused = end(&mut stranger.socket);
        assert_eq!(refused, (NOT_KNOWN, String::new()));

        // An offer that a known viewer made for another connection.
        let (_first, introduction) = open(service.address);
        let overheard = offer(introduction, &laptop, &Peer::new().sdp);
        let (mut again, _) = open(service.address);
        say(&mut again, overheard.message());
        assert_eq!(end(&mut again), refused);
        assert!(served.is_served());
    });
}

/// The thread that serves the viewers never hears of such an offer.
#[test]
fn an_offer_that_does_not_count_gets_no_further_than_its_own_thread() {
    with_entrance(Stage::Ordinary, |entrance, _end| {
        let address = entrance.door.listener.local_addr().unwrap();
        let laptop = know(&entrance.house.store, "laptop");
        let (_first, introduction) = open(address);
        let overheard = offer(introduction, &laptop, &Peer::new().sdp);
        let (mut stranger, introduction) = open(address);
        let unknown = offer(introduction, &KeyPair::generate(), &Peer::new().sdp);
        let (mut again, _) = open(address);
        for (socket, sent) in [(&mut stranger, unknown), (&mut again, overheard)] {
            say(socket, sent.message());
            assert_eq!(end(socket).0, NOT_KNOWN);
        }
        assert!(entrance.arrivals.try_recv().is_err());
    });
}

/// `--forget-viewer` can run while its offer waits.
#[test]
fn a_viewer_that_was_removed_after_its_offer_is_soon_out() {
    with_entrance(Stage::Ordinary, |entrance, end_of_service| {
        let store = &entrance.house.store;
        let laptop = know(store, "laptop");
        let (mut socket, introduction) = open(entrance.door.listener.local_addr().unwrap());
        let sent = offer(introduction, &laptop, &Peer::new().sdp);
        say(&mut socket, sent.message());
        let arrival = entrance.arrivals.recv_timeout(PATIENCE).unwrap();
        forget_all(store);
        let (viewers, arrivals) = mpsc::channel();
        viewers.send(arrival).unwrap();
        let shutdown = end_of_service.0;
        thread::scope(|scope| {
            let _end = end_of_service;
            let Entrance {
                house, poll, waker, ..
            } = entrance;
            let _threads = serve_arrivals(
                scope,
                house,
                waker,
                poll,
                arrivals,
                shutdown,
                pointer::Source::Watch,
            );
            // It has the place until the next look.
            assert!(hear(&mut socket).contains("answer"));
            assert_eq!(end(&mut socket).0, NOT_KNOWN);
        });
    });
}

/// The network thread can be busy when somebody arrives. Neither of these replaces the
/// viewer that is there, or hears of it.
#[test]
fn an_arrival_that_waited_too_long_or_for_another_password_changes_nothing() {
    with_entrance(Stage::Ordinary, |entrance, end_of_service| {
        let store = &entrance.house.store;
        let [laptop, tablet] = ["laptop", "tablet"].map(|name| know(store, name));
        let address = entrance.door.listener.local_addr().unwrap();
        let (viewers, arrivals) = mpsc::channel();
        let shutdown = end_of_service.0;
        thread::scope(|scope| {
            let _end = end_of_service;
            let Entrance {
                house,
                poll,
                waker,
                arrivals: offered,
                ..
            } = entrance;
            let _threads = serve_arrivals(
                scope,
                house,
                waker,
                poll,
                arrivals,
                shutdown,
                pointer::Source::Watch,
            );
            let arrive = |key: &KeyPair| {
                let peer = Peer::new();
                let (socket, introduction) = open(address);
                let sent = offer(introduction, key, &peer.sdp);
                let client = peer.send(socket, sent);
                (client, offered.recv_timeout(PATIENCE).unwrap())
            };
            let pass_on = |arrival: Arrival| {
                viewers.send(arrival).unwrap();
                waker.wake().unwrap();
            };
            let (mut served, arrival) = arrive(&laptop);
            pass_on(arrival);
            served.take_seat();

            let (mut late, mut arrival) = arrive(&laptop);
            arrival.connection.socket.get_mut().until = Instant::now();
            pass_on(arrival);
            let reason = "this computer was too slow to answer in time".to_owned();
            assert_eq!(end(&mut late.socket), (REFUSED, reason));
            assert!(served.is_served());

            let (mut outdated, arrival) = arrive(&tablet);
            set_password(store, "open sesame");
            // The service reads the file for anybody who comes.
            drop(open(address));
            pass_on(arrival);
            let ended = (REFUSED, NEW_PASSWORD.to_owned());
            assert_eq!(end(&mut outdated.socket), ended);
            assert_eq!(end(&mut served.socket), ended);
        });
    });
}

/// The shells, the files and the held keys end as the capture does: with the
/// viewer that has them.
#[test]
fn a_viewer_that_is_removed_is_disconnected() {
    with_service(|service| {
        let laptop = service.knows("laptop");
        let mut client = Client::connect(service, &laptop);
        let capture = service.threads.streams.try_recv().unwrap();
        let shows_something = || {
            let dark = video::Dark {
                reason: "asleep",
                takes_input: true,
            };
            capture.output.send(Ok(video::Output::Dark(dark))).is_ok()
        };
        assert!(shows_something());
        assert!(client.is_served());

        let removed = Instant::now();
        forget_all(&service.store);
        assert_eq!(end(&mut client.socket).0, NOT_KNOWN);
        let took = removed.elapsed();
        assert!(took < Duration::from_secs(5), "{took:?}");
        let until = Instant::now() + PATIENCE;
        while shows_something() {
            assert!(Instant::now() < until, "the capture goes on");
        }
    });
}

/// One whose offer does not work changes nothing for the viewer before it.
#[test]
fn a_viewer_that_stays_can_still_be_removed() {
    with_service(|service| {
        let [laptop, tablet] = ["laptop", "tablet"].map(|name| service.knows(name));
        let mut served = Client::connect(service, &laptop);
        let laptop_is_there = Peer::new().arrive(service, &tablet, None).take_answer();
        let other_codecs = RtcConfig::new().clear_codecs().enable_vp8(true);
        let unfit = Peer::with(other_codecs, Some(MediaKind::Video));
        let mut unfit = unfit.arrive(service, &tablet, laptop_is_there.as_ref());
        assert_eq!(end(&mut unfit.socket).0, REFUSED);
        assert!(served.is_served());
        forget_all(&service.store);
        assert_eq!(end(&mut served.socket).0, NOT_KNOWN);
    });
}

/// Whoever edits the settings through the viewer can mend a mistake.
#[test]
fn a_mistake_in_the_settings_lets_nobody_new_in_and_nobody_out() {
    with_service(|service| {
        let declared = KeyPair::generate();
        let line = format!("[viewers]\ndesk = \"{}\"\n", declared.public());
        fs::write(&service.store.settings, &line).unwrap();
        let mut served = Client::connect(service, &declared);

        fs::write(&service.store.settings, format!("{line}laptop =\n")).unwrap();
        // The service looks at least once meanwhile.
        let since = Instant::now();
        served.wait_until(|_| since.elapsed() > Duration::from_secs(2));
        assert!(served.is_served());

        // It says the same to whoever is refused, in the list or not.
        let told = "The settings of OS Services on this computer have a mistake in line 3";
        for key in [&declared, &KeyPair::generate()] {
            let mut refused = Peer::new().arrive(service, key, None);
            assert_eq!(end(&mut refused.socket), (REFUSED, told.to_owned()));
        }
        let paired = service.knows("tablet");
        let mut asks = Peer::new().arrive(service, &paired, None);
        assert_eq!(asks.take_answer().unwrap().name().as_str(), "desk");
        assert!(served.is_served());

        fs::write(&service.store.settings, "").unwrap();
        assert_eq!(end(&mut served.socket).0, NOT_KNOWN);
    });
}

/// Begins to pair, up to where the viewer proves that it knows the code.
fn begin(service: &Service, code: &Code, key: &KeyPair) -> (WebSocket<Line>, Proof) {
    let (mut socket, introduction) = open(service.address);
    let pairing = introduction.pair(key, &Name::new("laptop").unwrap(), code);
    say(&mut socket, pairing.message());
    let proof = due(pairing.read(&hear(&mut socket)).unwrap());
    (socket, proof)
}

/// Tries to begin, and returns how the service ends that.
fn cannot_begin(service: &Service, code: &Code) -> (u16, String) {
    let (mut socket, introduction) = open(service.address);
    let name = Name::new("laptop").unwrap();
    let pairing = introduction.pair(&KeyPair::generate(), &name, code);
    say(&mut socket, pairing.message());
    end(&mut socket)
}

fn pair(service: &Service, code: &Code, key: &KeyPair) -> Client {
    let (mut socket, Proof { message, computer }) = begin(service, code, key);
    say(&mut socket, &message);
    let peer = Peer::with(RtcConfig::new(), None);
    let sent = computer.offer(key, &peer.sdp, None);
    peer.send(socket, sent)
}

fn publish(service: &Service) -> Code {
    let code = Code::random();
    service.store.publish(&code).unwrap();
    code
}

#[test]
fn a_code_lets_one_viewer_in_for_good() {
    with_service(|service| {
        let code = publish(service);
        let [laptop, tablet] = [(); 2].map(|()| KeyPair::generate());
        // It leaves once it has the answer, and somebody else finds a free place.
        assert_eq!(pair(service, &code, &laptop).take_answer(), None);
        assert_eq!(cannot_begin(service, &code), (NO_CODE, String::new()));
        let desk = service.knows("desk");
        let until = Instant::now() + PATIENCE;
        let mut served = loop {
            let mut client = Peer::new().arrive(service, &desk, None);
            if client.take_answer().is_none() {
                break client;
            }
            assert!(Instant::now() < until, "the place stays taken");
        };
        served.wait_until(|client| client.channels.len() == 3);
        // The visit before started none.
        let _capture = service.threads.streams.try_recv().unwrap();
        assert!(service.threads.streams.try_recv().is_err());

        // One that pairs learns who is there too, and is known from then on.
        let other = pair(service, &publish(service), &tablet).take_answer();
        assert_eq!(other.unwrap().name().as_str(), "desk");
        let known = service.store.known();
        let name = |key: &KeyPair| known.guest(&key.public()).unwrap().name.to_string();
        assert_eq!([name(&laptop), name(&tablet)], ["laptop", "laptop 2"]);
        assert!(served.is_served());
    });
}

#[test]
fn a_code_is_over_after_three_tries_or_two_minutes() {
    with_service(|service| {
        let refused = (NO_CODE, String::new());
        let never_shown = Code::random();
        assert_eq!(cannot_begin(service, &never_shown), refused);

        let code = publish(service);
        let key = KeyPair::generate();
        let tries: [_; 3] = std::array::from_fn(|_| begin(service, &code, &key));
        assert_eq!(cannot_begin(service, &code), refused);
        // Whoever has begun may finish, and after that nobody else.
        for (at, (mut socket, Proof { message, computer })) in tries.into_iter().enumerate() {
            say(&mut socket, &message);
            let sent = computer.offer(&key, &Peer::new().sdp, None);
            // The service can have closed the connection already.
            let _ = socket.send(Message::text(sent.message()));
            if at == 0 {
                assert!(hear(&mut socket).contains("answer"));
            } else {
                assert_eq!(end(&mut socket), refused);
                // The offer that nobody wanted did not break the connection, or
                // the reason would be lost on Windows.
                let closed = socket.read().unwrap_err();
                assert!(
                    matches!(closed, tungstenite::Error::ConnectionClosed),
                    "{closed}"
                );
            }
        }

        // One that is over, and one for longer than a command shows it.
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let now = now.unwrap().as_secs();
        for end in [now - 1, now + 200] {
            let file = service.store.folder.join("code");
            fs::write(file, format!("00427183 {end}\n")).unwrap();
            let code = "00427183".parse().unwrap();
            assert_eq!(cannot_begin(service, &code), refused);
        }
    });
}

/// The first message of the key exchange comes from anybody. One that ends the
/// service would bring back the tries of the code.
#[test]
fn a_crafted_message_never_ends_the_service() {
    with_service(|service| {
        let name = Name::new("laptop").unwrap();
        let key = KeyPair::generate();
        // Has the parts of a real one replaced: the blinded code, the nonce and the
        // key of the exchange, each of 32 bytes.
        let craft = |change: &dyn Fn(&mut [u8])| {
            let code = publish(service);
            let (mut socket, introduction) = open(service.address);
            let pairing = introduction.pair(&key, &name, &code);
            let mut message: Value = serde_json::from_str(pairing.message()).unwrap();
            let inner = &mut message["data"]["message"];
            let mut bytes = STANDARD.decode(inner.as_str().unwrap()).unwrap();
            change(&mut bytes);
            *inner = json!(STANDARD.encode(bytes));
            say(&mut socket, &message.to_string());
            // An answer, or the end of the connection.
            let _ = socket.read().unwrap();
        };
        for part in [0..32, 32..64, 64..96, 0..96] {
            for byte in [0, 1, 0xff] {
                craft(&|bytes| bytes[part.clone()].fill(byte));
            }
        }
        for seed in 0..50_u32 {
            craft(&|bytes| {
                for (at, byte) in (0_u32..).zip(bytes) {
                    *byte = (seed * 96 + at).wrapping_mul(2_654_435_761).to_le_bytes()[3];
                }
            });
        }
        let mut paired = pair(service, &publish(service), &key);
        assert_eq!(paired.take_answer(), None);
    });
}

#[test]
fn a_try_ends_with_its_code() {
    with_service(|service| {
        let key = KeyPair::generate();
        let another = |service: &Service| drop(publish(service));
        let none = |service: &Service| {
            fs::write(service.store.folder.join("code"), "").unwrap();
        };
        for replace in [another as fn(&Service), none] {
            let (mut socket, proof) = begin(service, &publish(service), &key);
            replace(service);
            say(&mut socket, &proof.message);
            assert_eq!(end(&mut socket), (NO_CODE, String::new()));
        }
        assert!(service.store.known().guest(&key.public()).is_none());
    });
}

/// Somebody in between lets the pairing pass, and offers with a key of their own.
#[test]
fn only_the_key_that_paired_gets_in_with_the_code() {
    with_service(|service| {
        for other in [service.knows("tablet"), KeyPair::generate()] {
            let laptop = KeyPair::generate();
            let (mut socket, proof) = begin(service, &publish(service), &laptop);
            say(&mut socket, &proof.message);
            let sent = proof.computer.offer(&other, &Peer::new().sdp, None);
            say(&mut socket, sent.message());
            assert_eq!(end(&mut socket).0, NOT_KNOWN);
            assert!(service.store.known().guest(&laptop.public()).is_none());
        }
    });
}

#[test]
fn a_viewer_that_cannot_be_saved_gets_no_answer() {
    with_service(|service| {
        let list = service.store.folder.join("paired.toml");
        fs::write(&list, "broken").unwrap();
        let mut unsaved = pair(service, &publish(service), &KeyPair::generate());
        let told = "OS Services on this computer could not save the viewer".to_owned();
        assert_eq!(end(&mut unsaved.socket), (REFUSED, told));
        assert_eq!(fs::read_to_string(&list).unwrap(), "broken");
    });
}

fn set_password(store: &Store, password: &str) {
    let password = Password::new(password).unwrap();
    let registration = PasswordRegistration::new(&password);
    store.set_password(registration).unwrap();
}

/// Makes the offer of a viewer that has this password, and leaves the reply for
/// later.
fn arrive_with(service: &Service, key: &KeyPair, password: &str) -> Client {
    arrive_with_at(service.address, service, key, password)
}

/// The same at another door of the service.
fn arrive_with_at(address: SocketAddr, service: &Service, key: &KeyPair, password: &str) -> Client {
    let peer = Peer::new();
    let (socket, introduction) = open(address);
    let password = Password::new(password).unwrap();
    let computer = introduction.recognize(&service.key, Some(password));
    let sent = computer.unwrap().offer(key, &peer.sdp, None);
    peer.send(socket, sent)
}

impl Client {
    /// Has the service hear the proof of the password, or returns false when this one
    /// is wrong.
    fn prove(&mut self) -> bool {
        let (sent, pending) = self.waits.take().unwrap();
        let Reply::Challenge(challenge) = due(sent.read(&hear(&mut self.socket)).unwrap()) else {
            panic!("it asks for no password");
        };
        let Ok(proof) = challenge.prove() else {
            return false;
        };
        say(&mut self.socket, proof.message());
        self.waits = Some((proof, pending));
        true
    }

    /// The answer that ends the connection without a place.
    fn is_turned_away(&mut self) -> Place {
        let (sent, _) = self.waits.take().unwrap();
        let place = place(sent, &hear(&mut self.socket));
        assert_eq!(end(&mut self.socket), (1000, String::new()));
        place
    }
}

/// The offer of a viewer from before there were passwords, to a computer with this
/// first message.
fn older_offer(introduction: &str, key: &KeyPair) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ed25519_dalek::{Signer as _, SigningKey};
    let bytes = |text: &str, prefix: &str| -> [u8; 32] {
        let bytes = URL_SAFE_NO_PAD.decode(text.strip_prefix(prefix).unwrap());
        bytes.unwrap().try_into().unwrap()
    };
    let public = bytes(&key.public().to_string(), "pair_");
    let private = SigningKey::from_bytes(&bytes(&key.to_text(), "private_pair_"));
    let signed = json!({"sdp": Peer::new().sdp}).to_string();
    let label = b"os-services-direct/1 offer";
    let parts = [label, introduction.as_bytes(), &public, signed.as_bytes()];
    let parts = parts.map(|part: &[u8]| [&(part.len() as u64).to_be_bytes(), part].concat());
    let signature = STANDARD.encode(private.sign(&parts.concat()).to_bytes());
    let data = json!({"key": key.public(), "signed": signed, "signature": signature});
    json!({"type": "offer", "data": data}).to_string()
}

const UPDATE: &str = "This computer asks for a password. Update jetkvm-desktop to connect";
const NEW_PASSWORD: &str = "This computer has a new password";
const KEY_UNREADABLE: &str = "The key file of OS Services on this computer cannot be read";

/// Also at the sign-in screen, where another run of the service reads the same file.
#[test]
fn a_known_viewer_gets_in_only_with_the_password() {
    let stages = [
        Stage::Ordinary,
        Stage::SignIn(Some("ACTIVE=c1".into())),
        #[cfg(target_os = "macos")]
        Stage::LoginWindow,
    ];
    for stage in stages {
        with_service_at(stage, "", |service| {
            let [laptop, tablet] = ["laptop", "tablet"].map(|name| service.knows(name));
            let older = || {
                let mut socket = upgrade(service.address).unwrap();
                let introduction = hear(&mut socket);
                say(&mut socket, &older_offer(&introduction, &tablet));
                socket
            };
            assert!(hear(&mut older()).contains("answer"));

            set_password(&service.store, "open sesame");
            let mut served = arrive_with(service, &laptop, "open sesame");
            assert!(served.prove());
            served.take_seat();

            // None of these hears that the laptop is there.
            let mut has_none = Peer::new().arrive(service, &tablet, None);
            assert_eq!(has_none.is_turned_away(), Place::PasswordRequired);
            assert!(!arrive_with(service, &tablet, "sesame").prove());
            assert_eq!(end(&mut older()), (REFUSED, UPDATE.into()));
            // A stranger does not even hear of the password.
            for stranger in [
                Peer::new().arrive(service, &KeyPair::generate(), None),
                arrive_with(service, &KeyPair::generate(), "open sesame"),
            ] {
                let mut socket = stranger.socket;
                assert_eq!(end(&mut socket), (NOT_KNOWN, String::new()));
            }

            // One that skips the check of the computer proves nothing either.
            let mut forged = arrive_with(service, &laptop, "sesame");
            hear(&mut forged.socket);
            let proof = STANDARD.encode([1; 64]);
            let proof = json!({"type": "password", "data": {"message": proof}});
            say(&mut forged.socket, &proof.to_string());
            assert_eq!(end(&mut forged.socket).0, REFUSED);

            let mut knows_it = arrive_with(service, &tablet, "open sesame");
            assert!(knows_it.prove());
            let laptop_is_there = knows_it.take_answer().unwrap();
            assert_eq!(laptop_is_there.name().as_str(), "laptop");
            assert!(served.is_served());
        });
    }
}

#[test]
fn a_code_does_not_spare_a_viewer_the_password() {
    with_service(|service| {
        set_password(&service.store, "open sesame");
        let key = KeyPair::generate();
        let code = publish(service);
        let mut paired = pair(service, &code, &key);
        assert_eq!(paired.is_turned_away(), Place::PasswordRequired);
        assert_eq!(cannot_begin(service, &code), (NO_CODE, String::new()));
        let mut client = arrive_with(service, &key, "open sesame");
        assert!(client.prove());
        client.take_seat();

        // One that cannot send a password is not even saved.
        let older = KeyPair::generate();
        let code = publish(service);
        let mut socket = upgrade(service.address).unwrap();
        let text = hear(&mut socket);
        let own = crate::protocol::SENDER_VERSION.parse().unwrap();
        let introduction = Introduction::read(&text, &own).unwrap().unwrap();
        let pairing = introduction.pair(&older, &Name::new("older").unwrap(), &code);
        say(&mut socket, pairing.message());
        let proof = due(pairing.read(&hear(&mut socket)).unwrap());
        say(&mut socket, &proof.message);
        say(&mut socket, &older_offer(&text, &older));
        assert_eq!(end(&mut socket), (REFUSED, UPDATE.into()));
        assert!(service.store.known().guest(&older.public()).is_none());
        assert_eq!(cannot_begin(service, &code), (NO_CODE, String::new()));
        assert!(client.is_served());
    });
}

/// All networks have one count, which a new password does not end.
#[test]
fn wrong_passwords_slow_down_only_the_viewer_that_tries_them() {
    with_networks(&[HERE, OTHER], |service, _| {
        set_password(&service.store, "open sesame");
        let [laptop, tablet] = ["laptop", "tablet"].map(|name| service.knows(name));
        for _ in 0..4 {
            assert!(!arrive_with(service, &laptop, "sesame").prove());
        }
        set_password(&service.store, "another");
        assert!(!arrive_with(service, &laptop, "sesame").prove());
        let elsewhere = SocketAddr::new(OTHER.parse().unwrap(), service.address.port());
        until(|| is_open(elsewhere));
        for address in [service.address, elsewhere] {
            let early = arrive_with_at(address, service, &laptop, "another").is_turned_away();
            assert!(matches!(early, Place::RetryAfter(_)), "{early:?}");
        }
        assert!(arrive_with(service, &tablet, "another").prove());
    });
}

#[test]
fn a_new_password_ends_what_began_before_it_and_a_removed_one_nothing() {
    with_service(|service| {
        let [laptop, tablet] = ["laptop", "tablet"].map(|name| service.knows(name));
        let ended = (REFUSED, NEW_PASSWORD.to_owned());
        let mut without = Client::connect(service, &laptop);
        set_password(&service.store, "first");
        assert_eq!(end(&mut without.socket), ended);

        let connect = |password| {
            let mut client = arrive_with(service, &laptop, password);
            assert!(client.prove());
            client.take_seat();
            client
        };
        let mut first = connect("first");
        // Its try has begun, and it has not sent its proof.
        let mut halfway = arrive_with(service, &tablet, "first");
        let challenge = hear(&mut halfway.socket);
        set_password(&service.store, "second");
        assert_eq!(end(&mut first.socket), ended);
        for _ in 0..4 {
            assert!(!arrive_with(service, &tablet, "wrong").prove());
        }
        let (sent, _) = halfway.waits.take().unwrap();
        let Reply::Challenge(challenge) = due(sent.read(&challenge).unwrap()) else {
            panic!("it asks for no password");
        };
        say(&mut halfway.socket, challenge.prove().unwrap().message());
        assert_eq!(end(&mut halfway.socket), ended);
        // The right proof of the earlier password ends no count of the new one.
        let early = arrive_with(service, &tablet, "second").is_turned_away();
        assert!(matches!(early, Place::RetryAfter(_)), "{early:?}");

        let mut second = connect("second");
        assert_eq!(service.store.remove_password(), Ok(true));
        // The service looks at least once meanwhile.
        let since = Instant::now();
        second.wait_until(|_| since.elapsed() > Duration::from_secs(2));
        assert!(second.is_served());
        // The device gets its place back with the key alone.
        Client::connect(service, &laptop);
    });
}

/// Nobody can tell then whether there is a password.
#[test]
fn a_key_file_that_cannot_be_read_lets_nobody_in_and_keeps_nobody() {
    with_service(|service| {
        let laptop = service.knows("laptop");
        let refused = (REFUSED, KEY_UNREADABLE.to_owned());
        let file = service.store.folder.join("key");
        let aside = service.store.folder.join("aside");
        let breaks = || fs::write(&file, "broken").unwrap();
        let removes = || fs::remove_file(&file).unwrap();
        for spoil in [&breaks as &dyn Fn(), &removes] {
            let mut served = Client::connect(service, &laptop);
            fs::copy(&file, &aside).unwrap();
            spoil();
            assert_eq!(end(&mut served.socket), refused);
            let mut socket = upgrade(service.address).unwrap();
            assert_eq!(end(&mut socket), refused);
            fs::rename(&aside, &file).unwrap();
        }
        assert!(Client::connect(service, &laptop).is_served());
    });
}

/// Somebody in between can exchange the certificate, but not what the viewer
/// signed about its own.
#[test]
fn a_certificate_that_the_viewer_did_not_sign_ends_the_session() {
    with_service(|service| {
        let laptop = service.knows("laptop");
        let provider = str0m::crypto::from_feature_flags();
        let new_certificate = || provider.dtls_provider.generate_certificate().unwrap();
        let [own, other] = [new_certificate(), new_certificate()];
        let line = |hash: &str, digest: &[u8]| {
            let digest: Vec<_> = digest.iter().map(|byte| format!("{byte:02X}")).collect();
            format!("a=fingerprint:{hash} {}\r\n", digest.join(":"))
        };
        let sha256 =
            |certificate: &[u8]| line("sha-256", &provider.sha256_provider.sha256(certificate));
        let sha1 = provider.sha1_provider.sha1(&own.certificate);
        for (signed, works) in [
            (sha256(&own.certificate), true),
            (sha256(&other.certificate), false),
            // Right, but somebody could make another certificate that has it too.
            (line("sha-1", &sha1), false),
            (String::new(), false),
        ] {
            let certificate = RtcConfig::new().set_dtls_cert(own.clone());
            let mut peer = Peer::with(certificate, Some(MediaKind::Video));
            let rest = peer.sdp.split_inclusive("\r\n");
            let rest: String = rest
                .filter(|line| !line.starts_with("a=fingerprint"))
                .collect();
            // What counts for the whole session stands before the first medium.
            peer.sdp = rest.replacen("m=", &format!("{signed}m="), 1);
            let mut client = peer.arrive(service, &laptop, None);
            if works {
                client.take_seat();
                assert_eq!(service.threads.streams.try_iter().count(), 1);
                continue;
            }
            if !signed.is_empty() {
                assert_eq!(client.take_answer(), None);
            }
            assert_eq!(client.step_to_the_end().0, REFUSED, "{signed}");
            assert!(client.channels.is_empty(), "{signed}");
            assert_eq!(service.threads.streams.try_iter().count(), 0, "{signed}");
        }
    });
}

/// An offer that nobody has answered yet counts too.
#[test]
fn one_connection_too_many_is_refused_until_there_is_room() {
    with_entrance(Stage::Ordinary, |entrance, _end| {
        let address = entrance.door.listener.local_addr().unwrap();
        let laptop = know(&entrance.house.store, "laptop");
        let _waiting: Vec<_> = (0..MOST_NEWCOMERS)
            .map(|_| {
                let (mut socket, introduction) = open(address);
                say(&mut socket, offer(introduction, &laptop, "").message());
                socket
            })
            .collect();
        assert!(upgrade(address).is_none());
        // It leaves room for another one.
        drop(entrance.arrivals.recv_timeout(PATIENCE).unwrap());
        let _next = open(address);
        assert!(upgrade(address).is_none());
    });
}

/// Runs the test with a service whose networks the test changes. A look fails while
/// there is None. Viewers come to [`HERE`], and the other network is at [`OTHER`].
fn with_networks(
    first: &'static [&'static str],
    test: impl FnOnce(&Service, &dyn Fn(Option<&'static [&'static str]>)),
) {
    let folder = tempfile::tempdir().unwrap();
    let house = Arc::new(House::in_folder(folder.path()));
    let poll = Poll::new().unwrap();
    let waker = Arc::new(Waker::new(poll.registry(), WAKE).unwrap());
    // Windows keeps ranges of ports to itself, and other ones at the other address.
    let mut free_at_both = None;
    until(|| {
        let (doors, arrivals) = doors(&house, &waker, &poll, finds(&[HERE]));
        let other = &finds(&[OTHER]).places[0];
        let is_free = |kind| access::bind(other, doors.port, kind).is_ok();
        if is_free(Type::STREAM) && is_free(Type::DGRAM) {
            free_at_both = Some((doors, arrivals));
        }
        free_at_both.is_some()
    });
    let (mut doors, arrivals) = free_at_both.unwrap();
    let address = doors.open[0].listener.local_addr().unwrap();
    let packets = doors.open[0].address;
    let shutdown = AtomicBool::new(false);
    let networks = Mutex::new(Some(first));
    let look = || match *networks.lock().unwrap() {
        Some(addresses) => Ok(finds(addresses)),
        None => Err(io::Error::other("no memory")),
    };
    thread::scope(|scope| {
        let _end = End(&shutdown);
        let (shutdown, look) = (&shutdown, &look);
        scope.spawn(move || doors.keep(look, shutdown));
        let service = Service {
            address,
            packets,
            threads: serve_arrivals(
                scope,
                &house,
                &waker,
                poll,
                arrivals,
                shutdown,
                pointer::Source::Watch,
            ),
            key: house.store.key().unwrap().public(),
            store: house.store.clone(),
        };
        test(&service, &|now| *networks.lock().unwrap() = now);
    });
}

fn is_open(address: SocketAddr) -> bool {
    TcpStream::connect(address).is_ok()
}

fn until(mut is_so: impl FnMut() -> bool) {
    let until = Instant::now() + PATIENCE;
    while !is_so() {
        assert!(Instant::now() < until, "it does not come to that");
        thread::sleep(Duration::from_millis(10));
    }
}

/// As when a laptop is put into its dock, or Tailscale stops.
#[test]
fn a_viewer_notices_nothing_of_another_network() {
    with_networks(&[HERE], |service, change| {
        let laptop = service.knows("laptop");
        let mut served = Client::connect(service, &laptop);
        let other = SocketAddr::new(OTHER.parse().unwrap(), service.address.port());
        let mut stays_for_some_looks = || {
            let since = Instant::now();
            served.wait_until(|_| since.elapsed() > 3 * SHUTDOWN_POLL);
            assert!(served.is_served());
        };
        for both in [&[OTHER, HERE], &[HERE, OTHER]] {
            change(Some(both));
            until(|| is_open(other));
            // Nobody could look, so all stays as it is.
            change(None);
            stays_for_some_looks();
            assert!(is_open(other));
            change(Some(&[HERE]));
            until(|| !is_open(other));
            stays_for_some_looks();
        }

        // Another program has the port there for a while.
        let taken = std::net::TcpListener::bind(other).unwrap();
        change(Some(&[OTHER, HERE]));
        stays_for_some_looks();
        drop(taken);
        until(|| is_open(other));
        stays_for_some_looks();

        change(Some(&[OTHER]));
        let reason = "the service no longer listens here".to_owned();
        assert_eq!(end(&mut served.socket), (REFUSED, reason));
        until(|| !is_open(service.address));
        assert!(is_open(other));
    });
}

#[test]
fn all_networks_have_one_list_and_one_place() {
    with_networks(&[HERE, OTHER], |service, _| {
        let [laptop, tablet] = ["laptop", "tablet"].map(|name| service.knows(name));
        let mut served = Client::connect(service, &laptop);
        let address = SocketAddr::new(OTHER.parse().unwrap(), service.address.port());
        until(|| is_open(address));
        let ask = |key: &KeyPair, take_over: Option<&Occupied>| {
            let peer = Peer::at(OTHER, RtcConfig::new(), Some(MediaKind::Video));
            peer.arrive_at(address, service, key, take_over)
        };
        assert_eq!(
            end(&mut ask(&KeyPair::generate(), None).socket).0,
            NOT_KNOWN
        );
        let laptop_is_there = ask(&tablet, None).take_answer().unwrap();
        assert_eq!(laptop_is_there.name().as_str(), "laptop");
        assert!(served.is_served());
        let mut takes_over = ask(&tablet, Some(&laptop_is_there));
        assert_eq!(served.is_replaced_by(), "tablet");
        takes_over.take_seat();
        assert!(takes_over.is_served());
    });
}

/// Another user of this computer comes from one of its own addresses.
#[test]
fn nobody_gets_in_from_an_address_that_is_not_taken() {
    let folder = tempfile::tempdir().unwrap();
    let house = Arc::new(House::in_folder(folder.path()));
    let poll = Poll::new().unwrap();
    let waker = Arc::new(Waker::new(poll.registry(), WAKE).unwrap());
    let look = || Look {
        places: vec![access::Place::local(HERE.parse().unwrap(), 8)],
        ..Look::default()
    };
    let (mut doors, _arrivals) = doors(&house, &waker, &poll, look());
    let address = doors.open[0].listener.local_addr().unwrap();
    let shutdown = AtomicBool::new(false);
    thread::scope(|scope| {
        let _end = End(&shutdown);
        let shutdown = &shutdown;
        scope.spawn(move || doors.keep(|| Ok(look()), shutdown));
        assert!(upgrade(address).is_none());
    });
}

/// Strangers in a café keep nobody out of the tailnet.
#[test]
fn too_many_in_one_network_leave_room_in_another_one() {
    with_networks(&[HERE, OTHER], |service, _| {
        let other = SocketAddr::new(OTHER.parse().unwrap(), service.address.port());
        // The connection that finds the door open is the first of those that wait.
        let mut first = None;
        until(|| {
            first = TcpStream::connect(other).ok();
            first.is_some()
        });
        let _others: Vec<_> = (1..MOST_NEWCOMERS).map(|_| open(other)).collect();
        assert!(upgrade(other).is_none());
        let laptop = service.knows("laptop");
        assert!(Client::connect(service, &laptop).is_served());
    });
}

/// The network can go while an offer waits. Somebody else still holds the door.
#[test]
fn an_offer_at_a_closed_door_gets_no_place() {
    with_entrance(Stage::Ordinary, |entrance, end_of_service| {
        let store = &entrance.house.store;
        let laptop = know(store, "laptop");
        let (mut socket, introduction) = open(entrance.door.listener.local_addr().unwrap());
        say(
            &mut socket,
            offer(introduction, &laptop, &Peer::new().sdp).message(),
        );
        let arrival = entrance.arrivals.recv_timeout(PATIENCE).unwrap();
        entrance.is_there.store(false, Ordering::Relaxed);
        until(|| entrance.door.is_closed());
        let (viewers, arrivals) = mpsc::channel();
        viewers.send(arrival).unwrap();
        let shutdown = end_of_service.0;
        thread::scope(|scope| {
            let _end = end_of_service;
            let Entrance {
                house, poll, waker, ..
            } = entrance;
            let _threads = serve_arrivals(
                scope,
                house,
                waker,
                poll,
                arrivals,
                shutdown,
                pointer::Source::Watch,
            );
            // It gets no answer either.
            let Message::Close(Some(frame)) = socket.read().unwrap() else {
                panic!("an answer");
            };
            assert_eq!(u16::from(frame.code), REFUSED);
        });
    });
}

#[test]
fn a_packet_from_elsewhere_ends_nothing() {
    with_service(|service| {
        // It looks like the first one of DTLS.
        let mut foreign = vec![22, 254, 253, 0, 0, 0, 0, 0, 0, 0, 0, 0, 40];
        foreign.resize(53, 1);
        let elsewhere = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let disturb = || elsewhere.send_to(&foreign, service.packets).unwrap();

        let mut client = Peer::new().arrive(service, &service.knows("laptop"), None);
        assert_eq!(client.take_answer(), None);
        client.wait_until(|client| {
            disturb();
            client.channels.len() == 3
        });
        disturb();
        assert!(client.is_served());
    });
}

#[test]
fn a_paired_viewer_cannot_open_a_copy_without_permission() {
    with_service(|service| {
        let mut client = Client::connect(service, &service.knows("viewer"));
        let id = client.rtc.direct_api().create_data_channel(ChannelConfig {
            label: copied::LABEL.into(),
            ..ChannelConfig::default()
        });
        client.wait_until(|client| client.channels.contains_key(copied::LABEL));
        client.wait_until(|client| client.rtc.channel(id).is_none());
        assert!(client.rtc.is_alive());
    });
}

/// Somebody copies again while a long text is still on its way, so the viewer
/// drops that one and starts the next at once.
/// That it closed the channel shows at the service only after the next one is
/// open.
#[test]
fn a_viewer_that_drops_a_text_for_a_newer_one_gets_that_served() {
    with_service(|service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        let clipboard = service.threads.clipboards.try_recv().unwrap();
        let allowed = crate::protocol::ClipboardCapabilities {
            read: true,
            write: true,
            primary: false,
            os: crate::protocol::GuestOs::Linux,
        };
        let opened = clipboard::Output::Opened(allowed);
        clipboard.output.send(opened).unwrap();
        client.hear(|message| message["params"]["guestClipboard"]["write"] == true);
        let text = || ChannelConfig {
            label: copied::TEXT_LABEL.into(),
            ..ChannelConfig::default()
        };
        let is_open =
            |client: &mut Client, id| client.channels.get(copied::TEXT_LABEL) == Some(&id);

        // What the viewer sent last is still on its way, and the channel closes
        // only after that has arrived.
        let earlier = client.rtc.direct_api().create_data_channel(text());
        client.wait_until(|client| is_open(client, earlier));
        client.send(copied::TEXT_LABEL, br#"{"write":0,"size":9}"#);
        client.rtc.direct_api().close_data_channel(earlier);
        let later = client.rtc.direct_api().create_data_channel(text());
        client.wait_until(|client| is_open(client, later));

        // A request that is none gets an answer without a look at the clipboard.
        client.send(copied::TEXT_LABEL, b"{}");
        let answer = ChannelData {
            id: later,
            binary: false,
            data: br#"{"error":"Invalid clipboard request"}"#.to_vec(),
        };
        client.wait_until(|client| client.answers.contains(&answer));
    });
}

/// What an older viewer relies on, and what a newer one may try: the two may
/// have any versions with the same major number.
#[test]
fn a_viewer_of_another_version_is_understood() {
    with_service(|service| {
        let laptop = service.knows("laptop");
        let mut early = upgrade(service.address).unwrap();
        let introduction = hear(&mut early);
        let metadata: Value = serde_json::from_str(&introduction).unwrap();
        assert_eq!(metadata["type"], "device-metadata");
        assert_eq!(metadata["data"]["source"], "guest");
        let version = metadata["data"]["deviceVersion"].as_str().unwrap();
        let own = version.parse().unwrap();
        // Unknown messages before the offer change nothing.
        say(&mut early, r#"{"type": "later"}"#);
        let introduction = Introduction::read(&introduction, &own).unwrap().unwrap();
        let nonsense = offer(introduction, &laptop, "nonsense");
        say(&mut early, nonsense.message());
        assert_eq!(end(&mut early).0, REFUSED);

        // Nothing at all counts there after the answer.
        let mut client = Client::connect(service, &laptop);
        for later in ["later", "new-ice-candidate", "offer"] {
            say(&mut client.socket, &json!({"type": later}).to_string());
        }
        client.send("of-a-later-viewer", b"anything");
        client.send("hidrpc", &[0x7f, 1, 2, 3]);
        client.send("rpc", b"no JSON");
        client.send(
            "rpc",
            br#"{"jsonrpc": "2.0", "method": "aLaterNotification"}"#,
        );
        let unknown = client.call(1, "aLaterMethod", &json!({"later": true}));
        assert_eq!(unknown["error"]["code"], -32601);
        assert_eq!(
            client.call(2, "getUsbConfig", &json!({"later": true}))["result"],
            json!(null)
        );

        // Every part is there, also what is not known yet.
        let state = client.call(3, "getVideoState", &json!({}))["result"].clone();
        let whole = json!({
            "ready": false, "width": 0, "height": 0, "fps": 0, "source": "guest", "error": null,
            "guestInput": null, "guestClipboard": null, "guestFile": {"receive": true, "send": false},
            "guestSystem": std::env::consts::OS,
            "guestCreditTerminal": false, "guestDisplays": [],
            "guestSoundAllowed": true, "guestMicrophoneAllowed": true,
        });
        assert_eq!(state, whole);
        // Nothing but the state came by itself.
        let itself = |message: &Value| message["method"] == "videoInputState";
        assert!(client.told.iter().all(itself), "{:?}", client.told);
    });
}

/// An invalid action reaches the parser only when the viewer may open a
/// shell. A loopback connection gives out no hardware address.
#[test]
fn direct_power_follows_the_terminal_permission() {
    for allowed in [false, true] {
        let settings = format!("allow-terminal = {allowed}");
        with_service_at(Stage::Ordinary, &settings, |service| {
            let mut client = Client::connect(service, &service.knows("laptop"));
            let reply = client.call(1, "getVideoState", &json!({}));
            let state = &reply["result"];
            assert_eq!(state["guestCreditTerminal"], allowed);
            assert_eq!(state["guestFile"]["receive"], true);
            assert_eq!(
                state.get("guestPower").cloned(),
                allowed.then(|| json!({"mac": null}))
            );
            let refused = client.call(2, "guestPower", &json!({"action": "invalid"}));
            assert_eq!(
                refused["error"]["code"],
                if allowed { -32602 } else { -32601 }
            );
        });
    }
}

fn began(codec: crate::protocol::VideoCodec, display: &str, choice: Option<u32>) -> video::Began {
    video::Began {
        codec,
        width: 1920,
        height: 1080,
        source: video::Source::numbered(if display == "office" { 1 } else { 2 }),
        display: Some(display.into()),
        choice,
    }
}

/// A key wakes a display that sleeps, but does nothing for a locked computer. A
/// viewer that also reaches a KVM uses that then.
#[test]
fn a_viewer_learns_whether_its_input_can_bring_the_picture_back() {
    with_service(|service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        let capture = service.threads.streams.try_recv().unwrap();
        let input = service.threads.inputs.try_recv().unwrap();
        let controls = |keyboard, mouse| {
            input.report(Ok(input::Control {
                keyboard,
                mouse,
                fine_wheel: mouse,
            }))
        };
        controls(true, true);
        let all = json!({"keyboard": true, "mouse": true, "fineWheel": true});
        client.hear(|message| message["params"]["guestInput"] == all);
        client.told.clear();

        // The next state that it is told.
        let mut hears = |error: Value, keyboard: bool, mouse: bool| {
            let state = client.hear(|message| message["method"] == "videoInputState");
            assert_eq!(state["params"]["error"], error);
            let expected = json!({"keyboard": keyboard, "mouse": mouse, "fineWheel": mouse});
            assert_eq!(state["params"]["guestInput"], expected, "{state}");
        };
        let is_dark = |reason, takes_input| {
            let dark = video::Dark {
                reason,
                takes_input,
            };
            capture.output.send(Ok(video::Output::Dark(dark))).unwrap();
        };
        let has_a_picture = || {
            let first = pictures(
                Some(began(crate::protocol::VideoCodec::H264, "office", None)),
                60,
                vec![],
            );
            capture.output.send(Ok(first)).unwrap();
        };

        is_dark("asleep", true);
        hears(json!("asleep"), true, true);
        is_dark("locked", false);
        hears(json!("locked"), false, false);
        // The input has nothing new to say when the picture is back.
        has_a_picture();
        hears(Value::Null, true, true);

        // What it says meanwhile counts from then on.
        is_dark("locked", false);
        hears(json!("locked"), false, false);
        controls(true, false);
        hears(json!("locked"), false, false);
        has_a_picture();
        hears(Value::Null, true, false);
    });
}

/// An X server would take it for a desktop that nobody sees.
#[test]
fn nothing_is_entered_while_another_user_has_the_screen() {
    const KEYPRESS: u8 = 0x05;
    with_service(|service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        let capture = service.threads.streams.try_recv().unwrap();
        let input = service.threads.inputs.try_recv().unwrap();
        let mut enters = Vec::new();
        for (key, takes_input) in [(4, false), (5, true)] {
            let dark = video::Dark {
                reason: if takes_input {
                    "asleep"
                } else {
                    "another user"
                },
                takes_input,
            };
            capture.output.send(Ok(video::Output::Dark(dark))).unwrap();
            client.hear(|message| message["params"]["error"] == dark.reason);
            client.send("hidrpc", &[KEYPRESS, key, 1]);
            // The answer comes after what was sent before the question.
            client.call(key.into(), "getVideoState", &json!({}));
            enters.extend(input.entered());
        }
        assert_eq!(enters, [[KEYPRESS, 5, 1]]);
    });
}

/// The whole message, as the viewer has it after RTP, in front of the picture as it
/// was: with the time since the change for the first picture that shows it, and for
/// its repeat with the same change and the time since that was found.
#[test]
fn a_viewer_learns_when_a_picture_changed_and_how_long_it_took() {
    use crate::protocol::VideoCodec::{H264, H265};
    const HEADS: [&str; 2] = ["00000001060524", "000000014e010524"];
    const UUID: &str = "6b1e0f5d52a74c399d842fc671e83a95";
    const WAITED_US: u64 = 40_000;
    with_service(|service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        let capture = service.threads.streams.try_recv().unwrap();
        let slices = [&[0, 0, 0, 1, 0x65, 0x88][..], &[0, 0, 0, 1, 0x26, 1, 0xaf]];
        for ((codec, head), slice) in [H264, H265].into_iter().zip(HEADS).zip(slices) {
            let mut first = Some(began(codec, "office", None));
            let changed_us = now_us() - WAITED_US;
            // The order stays the same while pictures from both sides of
            // a pointer change arrive.
            for (pointer, positions) in [(true, "8000bfff8000bfff"), (false, "0000bfff8000bfff")] {
                let captured_us = now_us();
                let picture = video::Picture {
                    data: slice.to_vec(),
                    keyframe: true,
                    captured_us,
                    scene: Scene {
                        changed_us: Some(changed_us),
                        pointer,
                    },
                };
                let is_repeat = first.is_none();
                let pictures = pictures(first.take(), 60, vec![picture]);
                capture.output.send(Ok(pictures)).unwrap();
                client.wait_until(|client| !client.pictures.is_empty());

                let unit = client.pictures.remove(0);
                let message = unit.strip_suffix(slice).expect("the picture as it was");
                let (known, fields) = message.split_last_chunk::<13>().unwrap();
                let known: String = known.iter().map(|byte| format!("{byte:02x}")).collect();
                assert_eq!(known, format!("{head}{UUID}{positions}"));
                let (fields, [0x80]) = fields.split_last_chunk().unwrap() else {
                    panic!("{message:?}");
                };
                let fields = fields.chunks(2).map(|field| {
                    let field = u16::from_be_bytes(field.try_into().unwrap());
                    assert_eq!(field & 0x8000, 0x8000);
                    u64::from(field & 0x7fff)
                });
                let fields: [u64; 6] = fields.collect::<Vec<_>>().try_into().unwrap();
                let [took, choice_high, choice_low, high, middle, low] = fields;
                assert_eq!([choice_high, choice_low], [0x7fff; 2]);
                let lower = changed_us & ((1 << 45) - 1);
                assert_eq!(high << 30 | middle << 15 | low, lower);
                let start = if is_repeat { captured_us } else { changed_us };
                // The time is rounded to a tenth of a millisecond, either way.
                let (waited_us, took_us) = (captured_us - start, took * 100);
                assert!(took_us + 50 >= waited_us, "{took_us} of {waited_us}");
                assert!(took_us <= now_us() - start + 50, "{took_us}");
            }
        }
    });
}

/// A viewer that draws the pointer gets pictures without it and hears what it looks
/// like, until it wants it back in the pictures, as for a TV that shows them too.
#[test]
fn a_viewer_can_draw_the_pointer() {
    with_service(|service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        let capture = service.threads.streams.try_recv().unwrap();
        let show = |client: &mut Client, width, height| {
            let began = video::Began {
                codec: crate::protocol::VideoCodec::H264,
                width,
                height,
                source: video::Source::numbered(1),
                display: None,
                choice: None,
            };
            let first = pictures(Some(began), 60, vec![]);
            let order = capture.orders.recv_timeout(PATIENCE).unwrap();
            capture.output.send(Ok(first)).unwrap();
            client.hear(|message| message["params"]["height"] == height);
            order.pointer
        };
        assert!(show(&mut client, 1920, 1080));
        let is_drawn = || {
            let order = capture.orders.recv_timeout(PATIENCE).unwrap();
            let pictures = pictures(None, 60, vec![]);
            capture.output.send(Ok(pictures)).unwrap();
            order.pointer
        };
        let refused = client.call(1, "guestPointerSet", &json!({"drawn": 1}));
        assert_eq!(refused["error"]["code"], -32602);
        assert!(service.threads.pointers.try_recv().is_err());

        let answer = client.call(2, "guestPointerSet", &json!({"drawn": true}));
        assert_eq!(answer["result"], json!(null), "{answer}");
        let pointer = service.threads.pointers.try_recv().unwrap();
        assert_eq!(pointer.height(), Some(1080));
        while is_drawn() {}
        for (look, expected) in [
            (pointer::Look::Unknown, json!({})),
            (pointer::Look::Hidden, json!({"hidden": true})),
        ] {
            pointer.tell(&look);
            let told = client.hear(|message| message["method"] == "guestPointer");
            assert_eq!(told["params"], expected);
        }

        // A new capture changes the scale of the same pointer.
        assert!(!show(&mut client, 3840, 2160));
        client.call(3, "guestPointerSet", &json!({"drawn": true}));
        assert!(service.threads.pointers.try_recv().is_err());
        assert_eq!(pointer.height(), Some(2160));

        client.call(4, "guestPointerSet", &json!({"drawn": false}));
        while !is_drawn() {}
        assert_eq!(pointer.height(), None);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_wayland_viewer_gets_the_shape_that_its_pictures_leave_out() {
    with_pointer_source(
        Stage::Ordinary,
        "",
        |_| pointer::Source::Wayland,
        |service| {
            let mut client = Client::connect(service, &service.knows("viewer"));
            let capture = service.threads.streams.recv_timeout(PATIENCE).unwrap();
            let answer = client.call(1, "guestPointerSet", &json!({"drawn": true}));
            assert_eq!(answer["result"], json!(null), "{answer}");
            let shape = Arc::new(json!({"png": "AA==", "x": 1, "y": 2}));
            assert!(capture.cursor.omit(Some(&shape)));
            let told = client.hear(|message| message["method"] == "guestPointer");
            assert_eq!(&told["params"], shape.as_ref());

            assert!(!capture.cursor.omit(None));
            let answer = client.call(2, "guestPointerSet", &json!({"drawn": false}));
            assert_eq!(answer["result"], json!(null), "{answer}");
            assert!(!capture.cursor.omit(Some(&shape)));
        },
    );
}

/// The ciphers of a viewer, which note the one that the picture has.
#[derive(Debug)]
struct Noted {
    ciphers: &'static dyn SrtpProvider,
    used: OnceLock<SrtpProfile>,
}

impl SrtpProvider for Noted {
    fn aes_128_cm_sha1_80(&self) -> &'static dyn SupportedAes128CmSha1_80 {
        self.used.get_or_init(|| SrtpProfile::AES128_CM_SHA1_80);
        self.ciphers.aes_128_cm_sha1_80()
    }

    fn aead_aes_128_gcm(&self) -> &'static dyn SupportedAeadAes128Gcm {
        self.used.get_or_init(|| SrtpProfile::AEAD_AES_128_GCM);
        self.ciphers.aead_aes_128_gcm()
    }

    fn aead_aes_256_gcm(&self) -> &'static dyn SupportedAeadAes256Gcm {
        self.used.get_or_init(|| SrtpProfile::AEAD_AES_256_GCM);
        self.ciphers.aead_aes_256_gcm()
    }

    fn srtp_aes_128_ecb_round(&self, key: &[u8], input: &[u8], output: &mut [u8]) {
        self.ciphers.srtp_aes_128_ecb_round(key, input, output);
    }

    fn srtp_aes_256_ecb_round(&self, key: &[u8], input: &[u8], output: &mut [u8]) {
        self.ciphers.srtp_aes_256_ecb_round(key, input, output);
    }
}

#[test]
fn a_viewer_gets_the_cheapest_encryption_that_it_takes() {
    const GCM_128: SrtpProfile = SrtpProfile::AEAD_AES_128_GCM;
    const GCM_256: SrtpProfile = SrtpProfile::AEAD_AES_256_GCM;
    with_service(|service| {
        let laptop = service.knows("laptop");
        for (offered, used) in [
            // The order of the viewer does not count.
            (&[GCM_256, GCM_128][..], GCM_128),
            (&[GCM_256], GCM_256),
        ] {
            let provider = str0m::crypto::from_feature_flags();
            let noted: &Noted = Box::leak(Box::new(Noted {
                ciphers: provider.srtp_provider,
                used: OnceLock::new(),
            }));
            let provider = CryptoProvider {
                srtp_provider: noted,
                ..provider
            };
            let takes = RtcConfig::new()
                .set_srtp_profiles(offered)
                .set_crypto_provider(Arc::new(provider));
            let peer = Peer::with(takes, Some(MediaKind::Video));
            let mut client = peer.arrive(service, &laptop, None);
            client.take_seat();
            assert_eq!(noted.used.get(), Some(&used), "{offered:?}");

            // It can read the picture too.
            let capture = service.threads.streams.try_recv().unwrap();
            let picture = video::Picture {
                data: vec![0, 0, 0, 1, 0x65, 0x88],
                keyframe: true,
                captured_us: now_us(),
                scene: UNKNOWN,
            };
            let first = pictures(
                Some(began(crate::protocol::VideoCodec::H264, "office", None)),
                60,
                vec![picture],
            );
            capture.output.send(Ok(first)).unwrap();
            client.wait_until(|client| !client.pictures.is_empty());
        }
    });
}

/// The viewer asks for both directions even when the computer allows neither.
#[test]
fn sound_and_the_microphone_need_separate_permission() {
    for (settings, direction) in [
        ("", Direction::SendRecv),
        ("allow-sound = false", Direction::SendOnly),
        ("allow-microphone = false", Direction::RecvOnly),
        (
            "allow-sound = false\nallow-microphone = false",
            Direction::Inactive,
        ),
        (
            "allow-sound = true\nallow-microphone = true\nallow-terminal = 1",
            Direction::Inactive,
        ),
    ] {
        with_service_at(Stage::Ordinary, settings, |service| {
            let peer = Peer::with(RtcConfig::new(), Some(MediaKind::Audio));
            let offer = SdpOffer::from_sdp_string(&peer.sdp).unwrap();
            let mid = offer.media_lines[0].mid();
            let mut client = peer.arrive(service, &service.knows("laptop"), None);
            client.take_seat();
            let audio = client.rtc.media(mid).unwrap();
            assert_eq!(audio.direction(), direction, "{settings}");
            assert_eq!(audio.disabled(), direction == Direction::Inactive);
            let sound = direction.is_receiving();
            let microphone = direction.is_sending();
            let state = client.call(1, "getVideoState", &json!({}));
            let report = client.hear(|message| message["method"] == "videoInputState");
            assert_eq!(report["params"], state["result"]);
            assert_eq!(state["result"]["guestSoundAllowed"], sound);
            assert_eq!(state["result"]["guestMicrophoneAllowed"], microphone);

            let config = client.call(2, "getAudioConfig", &json!({}));
            assert_eq!(config["result"]["enabled"], sound);
            let mic = client.call(3, "getMicrophoneState", &json!({}));
            if microphone {
                assert_eq!(mic["error"]["message"], "Install the driver");
            } else {
                assert_eq!(mic["result"], json!({"enabled": false}));
                let set = client.call(4, "guestMicrophoneSet", &json!({"enabled": true}));
                assert_eq!(set["error"]["code"], -32601);
            }
            assert_eq!(service.threads.sounds.try_recv().is_ok(), sound);
            // A Mac opens it all the same, as its programs hear silence then instead of
            // the room.
            let opened = microphone || cfg!(target_os = "macos");
            assert_eq!(service.threads.microphones.try_recv().is_ok(), opened);
        });
    }
}

#[test]
fn audio_ends_on_silence_and_starts_again_when_heard() {
    with_service(|service| {
        let viewer = Peer::with(RtcConfig::new(), Some(MediaKind::Audio));
        let mut client = viewer.arrive(service, &service.knows("viewer"), None);
        client.take_seat();
        let sound = service.threads.sounds.try_recv().unwrap();
        let microphone = service.threads.microphones.try_recv().unwrap();
        assert!(sound.is_alive());
        let voice = thread::scope(|scope| {
            let accepted = scope.spawn(move || microphone.accept());
            let answer = client.call(
                2,
                "guestMicrophoneSet",
                &json!({"enabled": true, "notifyEnded": true}),
            );
            assert_eq!(answer["result"], json!(null), "{answer}");
            accepted.join().unwrap()
        });
        assert!(voice.is_on());

        // Without packets from the viewer, the session ends on its own.
        until(|| !sound.is_alive());
        assert!(!voice.is_on());
        assert!(service.threads.sounds.try_recv().is_err());

        // Hearing the same connection again starts a fresh audio session and
        // delivers the notice that the microphone ended during silence.
        assert!(client.is_served());
        let told = client.hear(|message| message["method"] == "guestMicrophoneEnded");
        assert!(told["params"]["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty()));
        let next = service.threads.sounds.try_recv().unwrap();
        let _next_mic = service.threads.microphones.try_recv().unwrap();
        assert!(next.is_alive());
        drop(client);
        until(|| !next.is_alive());
    });
}

fn pictures(
    began: Option<video::Began>,
    refresh_hz: u32,
    pictures: Vec<video::Picture>,
) -> video::Output {
    video::Output::Pictures {
        began,
        refresh_hz,
        pictures,
    }
}

/// In one state with the size of the picture, so that it is never that of another
/// display. An older viewer takes it from there already, as with a KVM.
#[test]
fn a_viewer_learns_the_refresh_rate_with_the_picture() {
    use crate::protocol::VideoCodec::H264;
    with_service(|service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        let capture = service.threads.streams.try_recv().unwrap();
        let mut hears = |output, width, refresh_hz| {
            capture.output.send(Ok(output)).unwrap();
            let state = client.hear(|message| message["params"]["width"] == width);
            assert_eq!(state["params"]["fps"], refresh_hz, "{state}");
        };
        let asleep = video::Dark {
            reason: "asleep",
            takes_input: true,
        };
        hears(
            pictures(Some(began(H264, "office", None)), 144, vec![]),
            1920,
            144,
        );
        // It goes on with a rate that varies.
        hears(pictures(None, 0, vec![]), 1920, 0);
        hears(pictures(None, 60, vec![]), 1920, 60);
        hears(video::Output::Dark(asleep), 0, 0);
    });
}

/// That of the computer that runs the test.
#[test]
fn a_viewer_that_asks_learns_the_load_of_the_processor() {
    with_service(|service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        for id in 1..=2 {
            let answer = client.call(id, "guestNumbers", &json!({}));
            let load = &answer["result"]["load"];
            #[cfg(windows)]
            if !load::one_group() {
                assert_eq!(answer["result"], json!({"load": null}));
                continue;
            }
            assert!((0.0..=1.0).contains(&load.as_f64().unwrap()), "{answer}");
        }
    });
}

#[test]
fn asking_for_the_list_leaves_the_capture_alone() {
    with_service(|service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        let capture = service.threads.streams.try_recv().unwrap();
        let list = json!({"id": null, "choice": 0});
        assert_eq!(client.call(1, "guestDisplaySet", &list)["result"], true);
        let displays = service.threads.displays.try_recv().unwrap();
        displays.looks.try_recv().unwrap();
        displays
            .lists
            .send(vec![displays::tests::listed("office")])
            .unwrap();
        let state = client.hear(|message| message["params"]["guestDisplays"][0]["id"] == "office");
        assert_eq!(state["params"]["guestDisplays"][0]["wanted"], false);
        assert!(capture.choices.try_recv().is_err());
    });
}

/// It can ask before the first picture is there and before anybody has listed the displays.
#[test]
fn a_viewer_chooses_the_display_that_it_sees() {
    with_service(|service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        let capture = service.threads.streams.try_recv().unwrap();
        let shows = |display: &str, choice| {
            let began = began(crate::protocol::VideoCodec::H264, display, choice);
            capture
                .output
                .send(Ok(pictures(Some(began), 60, vec![])))
                .unwrap();
        };
        let choose = |client: &mut Client, id, params| client.call(id, "guestDisplaySet", &params);
        let wrong = json!({"id": "studio", "choice": (1 << 30) - 1});
        assert_eq!(choose(&mut client, 1, wrong)["error"]["code"], -32602);
        assert!(service.threads.displays.try_recv().is_err());

        let wanted = json!({"id": "studio", "choice": 1});
        assert_eq!(choose(&mut client, 2, wanted.clone())["result"], true);
        let displays = service.threads.displays.try_recv().unwrap();
        displays.looks.try_recv().unwrap();
        assert!(capture.choices.try_recv().is_err());
        shows("office", None);
        displays.looks.recv_timeout(PATIENCE).unwrap();
        let there = ["office", "studio"].map(displays::tests::listed);
        displays.lists.send(there.into()).unwrap();
        client.hears_of("office", "");
        let chosen = capture.choices.try_recv().unwrap();
        assert_eq!(chosen.number, Some(1));
        assert_eq!(chosen.target, video::Target::Wanted("studio".into()));

        shows("studio", Some(1));
        let state = client.hears_of("studio", "");
        let studio = json!({
            "id": "studio", "name": "Monitor studio", "width": 1920, "height": 1080,
            "shown": true, "wanted": true, "failed": false,
        });
        assert_eq!(state["params"]["guestDisplays"][1], studio);
        capture.output.send(Ok(video::Output::Refused(1))).unwrap();
        shows("office", Some(1));
        client.hears_of("office", "studio");
        assert_eq!(choose(&mut client, 3, wanted)["result"], true);
        assert!(capture.choices.try_recv().is_err());
        let default = json!({"id": null, "choice": 2});
        assert_eq!(choose(&mut client, 4, default)["result"], true);
        assert_eq!(
            capture.choices.try_recv().unwrap().target,
            video::Target::Automatic
        );
    });
}

/// A reply can overtake video. Even then the number comes from the capture.
#[test]
fn the_first_picture_and_those_after_it_answer_the_choice() {
    with_service(|service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        let capture = service.threads.streams.try_recv().unwrap();
        let choose = |client: &mut Client, choice| {
            let params = json!({"id": "studio", "choice": choice});
            assert_eq!(
                client.call(choice, "guestDisplaySet", &params)["result"],
                true
            );
        };
        choose(&mut client, 1);
        let displays = service.threads.displays.try_recv().unwrap();
        displays
            .lists
            .send(vec![displays::tests::listed("studio")])
            .unwrap();
        client.hears_of("", "");
        let slice = [0, 0, 0, 1, 0x65, 0x88];
        for number in [1, 2] {
            let began = began(crate::protocol::VideoCodec::H264, "studio", Some(number));
            choose(&mut client, number + 1);
            for first in [Some(began), None] {
                let picture = video::Picture {
                    data: slice.to_vec(),
                    keyframe: true,
                    captured_us: now_us(),
                    scene: UNKNOWN,
                };
                capture
                    .output
                    .send(Ok(pictures(first, 60, vec![picture])))
                    .unwrap();
                client.wait_until(|client| !client.pictures.is_empty());
                let unit = client.pictures.remove(0);
                let message = unit.strip_suffix(&slice).unwrap();
                assert!(message.ends_with(&[0xff, 0xff, 0x80, 0, 0x80, number as u8, 0x80]));
            }
            client.hears_of("studio", "");
        }
    });
}

/// Its thread does not run, so it takes nothing. The viewer hears of it although it
/// enters nothing more.
#[test]
fn a_viewer_leaves_a_desktop_that_takes_no_input() {
    with_service(|service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        // More than a gap in the network leaves behind.
        for _ in 0..200 {
            client.send("hidrpc", &[0x09]);
        }
        assert!(client.is_served());
        let reason = "the desktop takes no input".to_owned();
        assert_eq!(client.step_to_the_end(), (REFUSED, reason));
    });
}

/// The viewer shows its user the message.
#[test]
fn a_viewer_hears_what_its_microphone_needs() {
    with_service(|service| {
        let viewer = Peer::with(RtcConfig::new(), Some(MediaKind::Audio));
        let mut client = viewer.arrive(service, &service.knows("laptop"), None);
        client.take_seat();
        let answer = client.call(1, "getMicrophoneState", &json!({}));
        let expected = json!({"code": -32000, "message": "Install the driver"});
        assert_eq!(answer["error"], expected);

        // Somebody installed it since, and removed it again while the viewer speaks.
        let session = service.threads.microphones.try_recv().unwrap();
        thread::scope(|scope| {
            scope.spawn(move || session.lose("The driver is gone"));
            let answer = client.call(
                2,
                "guestMicrophoneSet",
                &json!({"enabled": true, "notifyEnded": true}),
            );
            assert_eq!(answer["result"], json!(null), "{answer}");
        });
        let told = client.hear(|message| message["method"] == "guestMicrophoneEnded");
        assert_eq!(told["params"], json!({"reason": "The driver is gone"}));
    });
}

#[cfg(target_os = "linux")]
#[test]
fn the_service_accepts_a_code_on_the_active_desktop() {
    let stage = Stage::SignedIn("ACTIVE=2".into());
    with_service_at(stage, "allow-terminal = true", |service| {
        assert!(service.store.service_runs());
        let viewer = KeyPair::generate();
        let code = publish(service);
        assert_eq!(pair(service, &code, &viewer).take_answer(), None);
        assert!(service.store.known().guest(&viewer.public()).is_some());
    });
}

/// Before the sign-in, it can see and use the screen, and nothing else is there to
/// ask for.
#[test]
fn a_viewer_gets_the_screen_alone_before_the_sign_in() {
    check_sign_in_viewer(Stage::SignIn(Some("ACTIVE=c1".into())));
}

#[test]
#[cfg(target_os = "macos")]
fn a_login_window_viewer_gets_only_the_screen_and_input() {
    check_sign_in_viewer(Stage::LoginWindow);
}

fn check_sign_in_viewer(stage: Stage) {
    with_service_at(stage, "allow-terminal = true", |service| {
        // A code from the desktop can still be valid when the user switches away.
        assert!(!service.store.service_runs());
        assert_eq!(
            cannot_begin(service, &publish(service)),
            (NO_CODE, String::new())
        );
        let mut client = Client::connect(service, &service.knows("laptop"));
        let _capture = service.threads.streams.try_recv().unwrap();
        let _input = service.threads.inputs.try_recv().unwrap();

        let state = client.call(1, "getVideoState", &json!({}))["result"].clone();
        assert_eq!(state["beforeSignIn"], json!(true), "{state}");
        assert_eq!(state["guestSoundAllowed"], false);
        assert_eq!(state["guestMicrophoneAllowed"], false);
        assert_eq!(
            state["guestClipboard"],
            json!({
                "read": false, "write": false, "primary": false, "os": std::env::consts::OS,
                "longText": false,
            })
        );
        assert_eq!(state["guestFile"], json!({"receive": false, "send": false}));
        assert_eq!(state["guestDisplays"], json!([]));
        assert!(state.get("guestPower").is_none());
        assert_eq!(state["guestCreditTerminal"], json!(false));
        let sound = client.call(2, "getAudioConfig", &json!({}));
        assert_eq!(sound["result"], json!({"enabled": false}));
        for (id, method) in (3..).zip([
            "guestClipboardGet",
            "guestClipboardSet",
            "guestFileDrop",
            "getMicrophoneState",
            "guestMicrophoneSet",
            "guestPointerSet",
            "guestDisplaySet",
            "guestNumbers",
            "guestPower",
        ]) {
            let params = json!({
                "text": "", "name": "a", "size": 1,
                "enabled": true, "drawn": true
            });
            let answer = client.call(id, method, &params);
            assert_eq!(answer["error"]["code"], -32601, "{method}: {answer}");
        }
        assert!(client.is_served());
    });
}

#[test]
fn a_viewer_can_ask_for_video_limits_capped_by_local_settings() {
    let settings = "[video.direct]\nresolution = \"2560x1440\"\nframe-rate = 90\nbitrate = 80\n";
    let lim = |max_size, max_fps| video::Limits { max_size, max_fps };
    with_service_at(Stage::Ordinary, settings, |service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        let capture = service.threads.streams.try_recv().unwrap();
        assert_eq!(capture.limits(), lim((2560, 1440), 60));
        let _ = capture.orders.recv_timeout(PATIENCE).unwrap();
        let cases = [
            (
                json!({"width": 3840, "height": 2160, "fps": 120, "kbps": 100_000}),
                lim((2560, 1440), 90),
            ),
            (
                json!({"width": 1920, "height": 1080, "fps": 30, "kbps": 2_000}),
                lim((1920, 1080), 30),
            ),
            (json!({}), lim((2560, 1440), 60)),
        ];
        for (id, (params, expected)) in (1..).zip(cases) {
            let reply = client.call(id, "guestVideoSet", &params);
            assert_eq!(reply["result"], json!(null));
            // Limits update immediately, even before capture sends a picture (e.g. Dark).
            assert_eq!(capture.limits(), expected);
            if id == 2 {
                capture.output.send(Ok(pictures(None, 60, vec![]))).unwrap();
                assert_eq!(capture.orders.recv_timeout(PATIENCE).unwrap().kbps, 2_000);
            }
        }
        let bad = client.call(4, "guestVideoSet", &json!({"width": 1920}));
        assert_eq!(bad["error"]["code"], -32602);
    });
    with_service_at(Stage::SignIn(Some("ACTIVE=c1".into())), "", |service| {
        let mut client = Client::connect(service, &service.knows("laptop"));
        let reply = client.call(1, "guestVideoSet", &json!({"fps": 120}));
        assert_eq!(reply["result"], json!(null));
    });
}

#[test]
fn a_computer_says_its_name_only_to_who_asks_for_its_address() {
    with_service(|&Service { address, key, .. }| {
        let (_socket, introduction) = open(address);
        let short = json!({"isSetup": true, "source": "guest"});
        let mut whole = short.clone();
        whole["key"] = json!(key);
        whole["name"] = json!(introduction.name());
        for (headers, expected) in [
            (format!("Host: {address}\r\n"), &whole),
            ("hOST:100.64.0.7\r\n".into(), &whole),
            // A web page can have its own name point here.
            ("Host: page.example.com:8080\r\n".into(), &short),
            (format!("Host: {address}\r\nHost: example.com\r\n"), &short),
            (String::new(), &short),
        ] {
            let mut stream = TcpStream::connect(address).unwrap();
            stream.set_read_timeout(Some(PATIENCE)).unwrap();
            // The answer waits for the end of the request.
            stream.write_all(b"GET /device/status ").unwrap();
            thread::sleep(Duration::from_millis(20));
            write!(stream, "HTTP/1.1\r\n{headers}\r\n").unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            let (head, body) = answer.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with("HTTP/1.1 200 OK"), "{answer}");
            let body: Value = serde_json::from_str(body).unwrap();
            assert_eq!(body, *expected, "{headers}");
        }
    });
}
