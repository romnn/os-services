//! The service and its viewers on one computer. The threads that capture and
//! control it do not run, so nothing of the computer is read or changed.

use super::{microphone::Microphones, video::Stream, *};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{Read as _, Write as _},
    time::Instant,
};
use str0m::{
    change::{SdpAnswer, SdpPendingOffer},
    channel::ChannelId,
    media::{Direction, MediaKind},
    net::{Protocol, Receive},
    Candidate, Event, Input, Output, Rtc, RtcConfig,
};
use tungstenite::{Message, WebSocket};

/// How long a test waits for what has to come, also on a computer that is busy.
const PATIENCE: Duration = Duration::from_secs(60);

/// Ends the service when a test ends, also when it fails.
struct End<'a>(&'a AtomicBool);

impl Drop for End<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Runs `test` with a door that takes connections, and with those of them that
/// made an offer.
fn with_door(test: impl FnOnce(&Door, Poll, &Arc<Waker>, mpsc::Receiver<Arrival>, End<'_>)) {
    // The system picks free ports.
    let mut door = Door::open(Some("127.0.0.1:0".parse().unwrap())).unwrap();
    let poll = Poll::new().unwrap();
    let waker = Arc::new(Waker::new(poll.registry(), WAKE).unwrap());
    poll.registry()
        .register(&mut door.udp, PACKETS, Interest::READABLE)
        .unwrap();
    let callers = door.callers().unwrap();
    let (viewers, arrivals) = mpsc::sync_channel(MOST_NEWCOMERS);
    let shutdown = AtomicBool::new(false);
    thread::scope(|scope| {
        let end = End(&shutdown);
        scope.spawn(|| accept(&door, callers, viewers, &waker, &shutdown));
        test(&door, poll, &waker, arrivals, end);
    });
}

/// The service, whose viewers get neither pictures nor control.
struct Service {
    /// Where it takes connections.
    address: SocketAddr,
    /// Where it takes packets.
    packets: SocketAddr,
    /// The captures that its viewers asked for.
    streams: mpsc::Receiver<Stream>,
    /// The input of its viewers.
    inputs: mpsc::Receiver<input::Session>,
}

fn with_service(test: impl FnOnce(&Service)) {
    with_door(|door, mut poll, waker, arrivals, end| {
        let (streams, wanted) = mpsc::channel();
        let (inputs, entered) = mpsc::channel();
        let (clipboards, _clipboards) = mpsc::channel();
        let (files, _files) = mpsc::channel();
        let threads = Threads {
            streams,
            inputs,
            clipboards,
            files,
            sounds: None,
            microphones: Some(Microphones {
                // Its thread is gone.
                sessions: mpsc::channel().0,
                is_available: || true,
            }),
            terminal: false,
            waker: waker.clone(),
        };
        let service = Service {
            address: door.listener.local_addr().unwrap(),
            packets: door.udp.local_addr().unwrap(),
            streams: wanted,
            inputs: entered,
        };
        let shutdown = end.0;
        thread::scope(|scope| {
            let _end = end;
            scope.spawn(move || {
                serve_viewers(&door.udp, &mut poll, &arrivals, &threads, shutdown).unwrap();
            });
            test(&service);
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
fn open(address: SocketAddr) -> WebSocket<Line> {
    let mut socket = upgrade(address).expect("there is room for a viewer");
    assert_eq!(read(&mut socket)["type"], "device-metadata");
    socket
}

fn read(socket: &mut WebSocket<Line>) -> Value {
    serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap()
}

fn offer(sdp: &str) -> Message {
    let description = json!({"type": "offer", "sdp": sdp, "later": 1}).to_string();
    let data = json!({"sd": STANDARD.encode(description), "later": [2]});
    Message::text(json!({"type": "offer", "data": data, "later": {}}).to_string())
}

/// The code and the reason that the service ends this connection with.
fn end(socket: &mut WebSocket<Line>) -> (u16, String) {
    loop {
        if let Message::Close(Some(frame)) = socket.read().unwrap() {
            return (frame.code.into(), frame.reason.to_string());
        }
    }
}

/// A viewer that has made its offer.
struct Client {
    socket: WebSocket<Line>,
    udp: std::net::UdpSocket,
    rtc: Rtc,
    /// Its channels that are open, by their labels.
    channels: HashMap<String, ChannelId>,
    /// What it was told on the channel for calls.
    told: Vec<Value>,
}

impl Client {
    /// Makes an offer and leaves the answer for later. It names no address: the
    /// service finds that with the first packet.
    fn arrive(address: SocketAddr) -> (Self, SdpPendingOffer) {
        Self::arrive_with(address, &RtcConfig::new(), Some(MediaKind::Video))
    }

    fn arrive_with(
        address: SocketAddr,
        takes: &RtcConfig,
        media: Option<MediaKind>,
    ) -> (Self, SdpPendingOffer) {
        let mut socket = open(address);
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut rtc = takes.clone().build(Instant::now());
        rtc.add_local_candidate(Candidate::host(udp.local_addr().unwrap(), "udp").unwrap());
        let mut wanted = rtc.sdp_api();
        if let Some(kind) = media {
            wanted.add_media(kind, Direction::RecvOnly, None, None, None);
        }
        for label in ["rpc", "hidrpc", "of-a-later-viewer"] {
            wanted.add_channel(label.into());
        }
        let (wanted, pending) = wanted.apply().unwrap();
        let sdp = wanted.to_sdp_string();
        let lines = sdp.lines().filter(|line| !line.contains("candidate"));
        let sdp: String = lines.flat_map(|line| [line, "\r\n"]).collect();
        socket.send(offer(&sdp)).unwrap();
        let client = Self {
            socket,
            udp,
            rtc,
            channels: HashMap::new(),
            told: Vec::new(),
        };
        (client, pending)
    }

    fn take_answer(&mut self, pending: SdpPendingOffer) {
        let answer = read(&mut self.socket);
        assert_eq!(answer["type"], "answer");
        let description = STANDARD.decode(answer["data"].as_str().unwrap()).unwrap();
        let description: Value = serde_json::from_slice(&description).unwrap();
        let answer = SdpAnswer::from_sdp_string(description["sdp"].as_str().unwrap()).unwrap();
        self.rtc.sdp_api().accept_answer(pending, answer).unwrap();
    }

    /// A viewer that the service serves.
    fn connect(address: SocketAddr) -> Self {
        let (mut client, pending) = Self::arrive(address);
        client.take_seat(pending);
        client
    }

    fn take_seat(&mut self, pending: SdpPendingOffer) {
        self.take_answer(pending);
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
}

/// The codes that a viewer tells apart: it goes on trying, or stops.
const REFUSED: u16 = 1011;
const TAKEN_OVER: u16 = 4409;

#[test]
fn whoever_makes_no_offer_that_can_be_fulfilled_changes_nothing() {
    with_service(|service| {
        let address = service.address;
        let mut first = Client::connect(address);
        let _capture = service.streams.try_recv().unwrap();

        // One waits for something, and one wanted to know the version.
        let _silent = TcpStream::connect(address).unwrap();
        drop(open(address));
        assert!(first.is_served());

        for message in [offer("nonsense"), Message::text("x".repeat(100_000))] {
            let mut socket = open(address);
            // The service can close before it has read all.
            let _ = socket.send(message);
            while socket.read().is_ok() {}
            assert!(first.is_served());
        }

        let other_codecs = RtcConfig::new().clear_codecs().enable_vp8(true);
        let video = Some(MediaKind::Video);
        let (mut unfit, _) = Client::arrive_with(address, &other_codecs, video);
        let reason = "the viewer takes neither H.265 nor H.264".to_owned();
        assert_eq!(end(&mut unfit.socket), (REFUSED, reason));
        assert!(first.is_served());

        // One without a window wants no video.
        let (mut second, answer) = Client::arrive_with(address, &RtcConfig::new(), None);
        second.take_seat(answer);
        assert_eq!(end(&mut first.socket).0, TAKEN_OVER);
        assert!(second.is_served());
        assert!(service.streams.try_recv().is_err());
    });
}

/// Otherwise each would come back at once and take the place of the other.
#[test]
fn a_viewer_learns_that_another_one_took_its_place() {
    with_service(|&Service { address, .. }| {
        let mut served = Client::connect(address);
        let (mut connects, _) = Client::arrive(address);
        assert_eq!(end(&mut served.socket).0, TAKEN_OVER);
        // Of two that come at once, the last one gets the place.
        let (mut last, answer) = Client::arrive(address);
        assert_eq!(end(&mut connects.socket).0, TAKEN_OVER);
        last.take_seat(answer);
        assert!(last.is_served());
    });
}

/// An offer that nobody has answered yet counts too.
#[test]
fn one_connection_too_many_is_refused_until_there_is_room() {
    with_door(|door, _poll, _waker, arrivals, _end| {
        let address = door.listener.local_addr().unwrap();
        let _waiting: Vec<_> = (0..MOST_NEWCOMERS)
            .map(|_| Client::arrive(address))
            .collect();
        assert!(upgrade(address).is_none());
        // It leaves room for another one.
        drop(arrivals.recv_timeout(PATIENCE).unwrap());
        let _next = open(address);
        assert!(upgrade(address).is_none());
    });
}

#[test]
fn a_packet_from_elsewhere_ends_nothing() {
    with_service(
        |&Service {
             address, packets, ..
         }| {
            // It looks like the first one of DTLS.
            let mut foreign = vec![22, 254, 253, 0, 0, 0, 0, 0, 0, 0, 0, 0, 40];
            foreign.resize(53, 1);
            let elsewhere = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let disturb = || elsewhere.send_to(&foreign, packets).unwrap();

            let (mut client, answer) = Client::arrive(address);
            client.take_answer(answer);
            client.wait_until(|client| {
                disturb();
                client.channels.len() == 3
            });
            disturb();
            assert!(client.is_served());
        },
    );
}

/// What an older viewer relies on, and what a newer one may try: the two may
/// have any versions with the same major number.
#[test]
fn a_viewer_of_another_version_is_understood() {
    with_service(|&Service { address, .. }| {
        let mut early = upgrade(address).unwrap();
        let version = read(&mut early)["data"]["deviceVersion"].clone();
        let numbers = version.as_str().unwrap().split('.');
        assert!(numbers
            .map(str::parse)
            .all(|number: Result<u32, _>| number.is_ok()));
        // Unknown messages before the offer change nothing.
        early.send(Message::text(r#"{"type": "later"}"#)).unwrap();
        early.send(offer("nonsense")).unwrap();
        assert_eq!(end(&mut early).0, REFUSED);

        let mut client = Client::connect(address);
        client
            .socket
            .send(Message::text(r#"{"type": "later"}"#))
            .unwrap();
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
            "ready": false, "width": 0, "height": 0, "source": "guest", "error": null,
            "guestInput": null, "guestClipboard": null, "guestFile": {"receive": true},
            "guestCreditTerminal": false,
        });
        assert_eq!(state, whole);
        // Nothing but the state came by itself.
        let itself = |message: &Value| message["method"] == "videoInputState";
        assert!(client.told.iter().all(itself), "{:?}", client.told);
    });
}

/// A key wakes a display that sleeps, but does nothing for a locked computer. A
/// viewer that also reaches a KVM uses that then.
#[test]
fn a_viewer_learns_whether_its_input_can_bring_the_picture_back() {
    with_service(|service| {
        let mut client = Client::connect(service.address);
        let capture = service.streams.try_recv().unwrap();
        let input = service.inputs.try_recv().unwrap();
        let controls = |keyboard, mouse| input.report(Ok(input::Control { keyboard, mouse }));
        controls(true, true);
        let all = json!({"keyboard": true, "mouse": true});
        client.hear(|message| message["params"]["guestInput"] == all);
        client.told.clear();

        // The next state that it is told.
        let mut hears = |error: Value, keyboard: bool, mouse: bool| {
            let state = client.hear(|message| message["method"] == "videoInputState");
            assert_eq!(state["params"]["error"], error);
            let expected = json!({"keyboard": keyboard, "mouse": mouse});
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
            let began = video::Output::Began {
                codec: crate::protocol::VideoCodec::H264,
                width: 1920,
                height: 1080,
                source: video::Source::numbered(1),
            };
            capture.output.send(Ok(began)).unwrap();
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

/// Without the thread for it, there is no microphone here, as on a Mac.
#[test]
fn a_viewer_is_served_without_the_microphones_thread() {
    with_service(|&Service { address, .. }| {
        let mut client = Client::connect(address);
        for (id, method) in [(1, "getMicrophoneState"), (2, "guestMicrophoneSet")] {
            let answer = client.call(id, method, &json!({"enabled": true}));
            assert_eq!(answer["error"]["code"], -32601, "{method}");
        }
        assert!(client.is_served());
    });
}

#[test]
fn a_computer_says_that_it_is_one_until_the_shutdown() {
    with_service(|&Service { address, .. }| {
        for _ in 0..2 {
            let mut stream = TcpStream::connect(address).unwrap();
            stream.set_read_timeout(Some(PATIENCE)).unwrap();
            // The answer waits for the end of the request.
            stream.write_all(b"GET /device/status ").unwrap();
            thread::sleep(Duration::from_millis(20));
            stream.write_all(b"HTTP/1.1\r\n\r\n").unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
        }
    });
}
