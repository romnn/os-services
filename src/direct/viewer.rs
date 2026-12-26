//! One viewer's connection, on the network thread: the WebSocket that sets
//! it up, the WebRTC peer and its packets. The thread never waits for the
//! encoder, so packets leave when they are due and answers are read at once.

use super::{
    clipboard::{self, Clipboard},
    files::{self, Files},
    input::{self, Control, Input},
    shells::Shells,
    signaling::{self, Signal},
    sound::{Sound, Sounds},
    video::{Order, Output, Picture, Stream, Video},
    Connection, SHUTDOWN_POLL,
};
use crate::protocol::{ClipboardCapabilities, VideoCodec};
use mio::{net::UdpSocket, Events, Poll, Waker};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    error::Error,
    io,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
use str0m::{
    bwe::{Bitrate, BweKind},
    change::SdpOffer,
    channel::{ChannelData, ChannelId},
    crypto::dtls::SrtpProfile,
    format::{Codec, PayloadParams},
    media::{Frequency, MediaKind, MediaTime, Mid, Pt},
    net::{Protocol, Receive},
    Candidate, Event, IceConnectionState, Rtc,
};
use tungstenite::Message;

/// The bandwidth assumed until the first measurement.
const FIRST_ESTIMATE: Bitrate = Bitrate::mbps(10);
/// The most bandwidth to look for. The encoder never needs it, but a picture
/// leaves at the rate of the estimate, and a large one the sooner for it.
const MOST_BANDWIDTH: Bitrate = Bitrate::mbps(150);
/// The share of the estimated bandwidth that the encoder gets. The rest
/// empties the queues on the way and carries what is sent again.
const ENCODER_SHARE: f64 = 0.7;
/// The encoder's bounds. More than the upper one leaves H.265's Main tier.
const LEAST_KBPS: f64 = 1_000.0;
const MOST_KBPS: f64 = 50_000.0;
/// No new picture while the ones before need longer than this to leave.
const MOST_QUEUED: Duration = Duration::from_millis(20);
/// How long a viewer has to connect.
const SETUP: Duration = Duration::from_secs(10);
/// How long a viewer has to read that another one takes its place, and to
/// leave. It is enough to send the message again once.
const DISMISSAL: Duration = Duration::from_secs(2);
/// What the viewer holds is released when nothing came from it for this long.
/// It sends more often even while nothing happens, and the connection counts
/// as lost much later.
const SILENCE: Duration = Duration::from_secs(4);
/// How often the viewer hears of its video at least, even while there is no
/// picture. A viewer that also has a KVM goes over to it when nothing arrives
/// for two seconds, so a few of these can get lost.
const REPORT_INTERVAL: Duration = Duration::from_millis(250);
/// How long packets are sent before the thread looks after the rest of its
/// work, with more of them due.
const LONGEST_BURST: Duration = Duration::from_millis(5);
/// How many packets are read before the thread looks after the rest of its
/// work: whoever sends without a pause must not keep a released key down.
const PACKETS_AT_ONCE: usize = 256;
/// The largest datagram str0m sends or takes.
const DATAGRAM: usize = 2_000;
/// The most a message can have, and all that wait in the connection together.
/// It is enough for the largest text of the clipboard with its escapes, and a
/// viewer takes no more.
const LARGEST_MESSAGE: usize = 256 * 1024;
/// The most output of the viewer's shells that is on its way at once, as a
/// picture waits for it to pass.
const SHELL_OUTPUT: usize = 32 * 1024;
/// The answer to the viewer's HID handshake: its type and version.
const HID_HANDSHAKE: [u8; 2] = [1, 1];

/// The JSON-RPC errors that a KVM gives too.
const METHOD_NOT_FOUND: (i32, &str) = (-32601, "Method not found");
const INVALID_PARAMS: (i32, &str) = (-32602, "Invalid params");

/// The ways to the other threads, each of which serves one viewer after
/// another.
pub struct Threads {
    pub streams: mpsc::Sender<Stream>,
    pub inputs: mpsc::Sender<input::Session>,
    pub clipboards: mpsc::Sender<clipboard::Session>,
    pub files: mpsc::Sender<files::Session>,
    /// None on a system whose sound the service cannot capture.
    pub sounds: Option<Sounds>,
    /// Whether a viewer can open a shell.
    pub terminal: bool,
    /// Wakes the network thread, for the threads of the viewer's shells.
    pub waker: Arc<Waker>,
}

/// Something for the network to do on a channel.
#[derive(Debug, PartialEq)]
pub enum Outgoing {
    Message(ChannelData),
    Close(ChannelId),
}

pub struct Viewer<'a> {
    connection: Connection,
    udp: &'a UdpSocket,
    address: SocketAddr,
    threads: &'a Threads,
    rtc: Rtc,
    phase: Phase,
    /// The track for the video, if the viewer wants any.
    track: Option<Mid>,
    /// The track for the sound, if the viewer wants any.
    sound_track: Option<Mid>,
    bandwidth: Bitrate,
    /// Whether the viewer needs a keyframe to go on.
    keyframe: bool,
    /// The channel for the viewer's calls, once it is open.
    calls: Option<ChannelId>,
    /// The channel for its keyboard and mouse.
    hid: Option<ChannelId>,
    /// What still has to go out on the channels, in order.
    outgoing: VecDeque<Outgoing>,
    /// When something last came from it; None once that is too long ago.
    heard: Option<Instant>,
    /// Why no display shows a picture, while none does.
    dark: Option<String>,
    /// The size and the format of the pictures, once the capture is open.
    size: Option<(usize, usize)>,
    payload: Option<Pt>,
    /// What it can control, once that is known.
    control: Option<Control>,
    /// What the viewer can do with the clipboard, once that is known.
    clipboard: Option<ClipboardCapabilities>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "there is one viewer at a time, and so one of these"
)]
enum Phase {
    /// The viewer connects, until this deadline.
    Setup { until: Instant },
    /// It sees and controls the screen.
    Showing {
        /// None while the viewer has no track for it.
        video: Option<Video>,
        input: Input,
        clipboard: Clipboard,
        files: Files,
        shells: Shells,
        /// None while the viewer has no track for it that takes Opus.
        sound: Option<(Pt, Sound)>,
    },
    /// Another viewer takes its place. This one gets to know that, until
    /// this deadline: otherwise it connects again, and the two replace each
    /// other for as long as they run.
    Leaving { until: Instant, told: bool },
}

impl<'a> Viewer<'a> {
    pub fn new(
        connection: Connection,
        udp: &'a UdpSocket,
        threads: &'a Threads,
    ) -> Result<Self, Box<dyn Error>> {
        let address = udp.local_addr()?;
        let now = Instant::now();
        let mut viewer = Self {
            connection,
            udp,
            address,
            threads,
            rtc: peer(threads.sounds.is_some(), now),
            phase: Phase::Setup { until: now + SETUP },
            track: None,
            sound_track: None,
            bandwidth: FIRST_ESTIMATE,
            keyframe: false,
            calls: None,
            hid: None,
            outgoing: VecDeque::new(),
            heard: None,
            dark: None,
            size: None,
            payload: None,
            control: None,
            clipboard: None,
        };
        // str0m takes one change at a time, each followed by a drain.
        let candidate = Candidate::host(address, "udp")?;
        viewer.rtc.add_local_candidate(candidate);
        viewer.drain()?;
        viewer.rtc.bwe().set_bitrate(Bitrate::ZERO, MOST_BANDWIDTH);
        Ok(viewer)
    }

    /// Serves the viewer until it leaves, until it has made room for the one
    /// from `arrivals`, or until `shutdown`. The other one ends up in `next`,
    /// however this one ends.
    ///
    /// Returns why it ended, which the viewer reads too.
    pub fn run(
        mut self,
        poll: &mut Poll,
        arrivals: &mpsc::Receiver<Connection>,
        next: &mut Option<Connection>,
        shutdown: &AtomicBool,
    ) -> String {
        let reason = match self.serve(poll, arrivals, next, shutdown) {
            Ok(()) => "the service stops".to_owned(),
            Err(error) => error.to_string(),
        };
        // A viewer that left reads no more.
        let _ = self.connection.socket.close(Some(signaling::end(&reason)));
        reason
    }

    /// Serves the viewer until `shutdown`, or until an error ends that.
    fn serve(
        &mut self,
        poll: &mut Poll,
        arrivals: &mpsc::Receiver<Connection>,
        next: &mut Option<Connection>,
        shutdown: &AtomicBool,
    ) -> Result<(), Box<dyn Error>> {
        self.signal(signaling::metadata())?;
        let mut events = Events::with_capacity(16);
        let mut more_packets = false;
        while !shutdown.load(Ordering::Relaxed) {
            let due = self.drain()?;
            if !self.rtc.is_alive() {
                return Err("the connection was lost".into());
            }
            if next.is_none() {
                match arrivals.try_recv() {
                    Ok(connection) => {
                        *next = Some(connection);
                        let until = Instant::now() + DISMISSAL;
                        self.phase = Phase::Leaving { until, told: false };
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => {
                        return Err("the service no longer listens here".into())
                    }
                }
            }
            match self.phase {
                Phase::Setup { until } if Instant::now() >= until => {
                    return Err("it did not connect in time".into())
                }
                Phase::Leaving { until, .. } if Instant::now() >= until => {
                    return Err("another viewer takes its place".into())
                }
                _ => {}
            }
            self.order_picture();
            let mut wait = due.saturating_duration_since(Instant::now());
            wait = wait.min(self.shells_due_in()).min(self.watch_silence()?);
            // The system's wait for the sockets rounds up to a millisecond,
            // in which a fast connection sends ten packets.
            if more_packets {
                wait = Duration::ZERO;
            } else if wait < Duration::from_millis(1) {
                thread::sleep(wait);
                wait = Duration::ZERO;
            }
            match poll.poll(&mut events, Some(wait)) {
                Err(error) if error.kind() != io::ErrorKind::Interrupted => {
                    return Err(error.into())
                }
                _ => {}
            }
            // An event comes once for all that waits, so each source is read
            // until it is empty.
            more_packets = self.read_packets()?;
            self.read_signals()?;
            self.pass_on()?;
            if let Phase::Leaving { until, told: false } = self.phase {
                let told = self.calls.is_some();
                self.notify("otherSessionConnected", &Value::Null);
                self.phase = Phase::Leaving { until, told };
            }
            self.send_outgoing()?;
            self.rtc
                .handle_input(str0m::Input::Timeout(Instant::now()))?;
        }
        Ok(())
    }

    /// Passes on what the threads have for the viewer.
    fn pass_on(&mut self) -> Result<(), Box<dyn Error>> {
        self.send_sound()?;
        self.send_pictures()?;
        self.serve_input()?;
        self.serve_clipboard();
        self.serve_files();
        self.serve_shells();
        Ok(())
    }

    /// Sends what the peer has to send, and returns when it is due next.
    fn drain(&mut self) -> Result<Instant, Box<dyn Error>> {
        let end = Instant::now() + LONGEST_BURST;
        loop {
            match self.rtc.poll_output()? {
                // The next packet of a burst is due at once. Even the shortest
                // sleep would take longer than sending it. A machine that sends
                // more slowly than the packets fall due never gets to the end of
                // them, so what the viewer sends has its turn in between.
                str0m::Output::Timeout(due) => {
                    let now = Instant::now();
                    if now < due || now >= end {
                        return Ok(due);
                    }
                    self.rtc.handle_input(str0m::Input::Timeout(now))?;
                }
                str0m::Output::Transmit(packet) => {
                    // A packet the system does not take is lost like one the
                    // network drops, and is asked for again.
                    let _ = self.udp.send_to(&packet.contents, packet.destination);
                }
                str0m::Output::Event(event) => self.on_event(event)?,
            }
        }
    }

    fn on_event(&mut self, event: Event) -> Result<(), Box<dyn Error>> {
        match event {
            Event::MediaAdded(media) if media.kind == MediaKind::Video => {
                self.track = Some(media.mid);
                self.start_video()?;
            }
            Event::MediaAdded(media) if media.direction.is_sending() => {
                self.sound_track = Some(media.mid);
                self.start_sound()?;
            }
            Event::Connected => self.start()?,
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                return Err("the connection was lost".into())
            }
            Event::KeyframeRequest(_) => self.keyframe = true,
            Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => {
                self.bandwidth = estimate;
            }
            Event::ChannelOpen(id, label) if label == "rpc" => {
                self.calls = Some(id);
                self.report_state();
            }
            Event::ChannelOpen(id, label) if label == "hidrpc" => self.hid = Some(id),
            Event::ChannelClose(id) if self.hid == Some(id) => {
                self.hid = None;
                self.release_input()?;
            }
            Event::ChannelData(data) => self.on_message(data)?,
            Event::ChannelOpen(id, label) => {
                if let Phase::Showing { files, shells, .. } = &mut self.phase {
                    files.channel_opened(id, &label);
                    shells.channel_opened(id, &label);
                }
            }
            Event::ChannelClose(id) => {
                if let Phase::Showing { files, shells, .. } = &mut self.phase {
                    files.channel_closed(id);
                    shells.channel_closed(id);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Starts to serve the viewer, which is connected.
    fn start(&mut self) -> Result<(), Box<dyn Error>> {
        if !matches!(self.phase, Phase::Setup { .. }) {
            return Ok(());
        }
        let (input, session) = Input::new();
        self.threads.inputs.send(session)?;
        let (clipboard, session) = Clipboard::new();
        self.threads.clipboards.send(session)?;
        let (files, session) = Files::new();
        self.threads.files.send(session)?;
        self.phase = Phase::Showing {
            video: None,
            input,
            clipboard,
            files,
            shells: Shells::new(self.threads.terminal, self.threads.waker.clone()),
            sound: None,
        };
        self.start_video()?;
        self.start_sound()
    }

    /// Starts the capture once the viewer is connected and its track is
    /// known, which come in either order. The codecs are those the viewer can
    /// decode, the better one first.
    fn start_video(&mut self) -> Result<(), Box<dyn Error>> {
        if self.track.is_none() || !matches!(self.phase, Phase::Showing { .. }) {
            return Ok(());
        }
        let codecs: Vec<_> = [VideoCodec::H265, VideoCodec::H264]
            .into_iter()
            .filter(|&codec| self.video_payload(codec).is_some())
            .collect();
        if codecs.is_empty() {
            return Err("the viewer takes neither H.265 nor H.264".into());
        }
        let (pictures, stream) = Video::new(codecs);
        self.threads.streams.send(stream)?;
        if let Phase::Showing { video, .. } = &mut self.phase {
            *video = Some(pictures);
        }
        Ok(())
    }

    /// Starts the sound once the viewer sees the screen and the track for the
    /// sound is known, which come in either order.
    fn start_sound(&mut self) -> Result<(), Box<dyn Error>> {
        let payload = self.payload(self.sound_track, Codec::Opus);
        let (Phase::Showing { sound, .. }, Some(payload), Some(sounds)) =
            (&mut self.phase, payload, &self.threads.sounds)
        else {
            return Ok(());
        };
        let (packets, session) = Sound::new();
        sounds.sessions.send(session)?;
        *sound = Some((payload, packets));
        Ok(())
    }

    /// How the viewer wants pictures of this codec marked, if it takes them.
    fn video_payload(&mut self, codec: VideoCodec) -> Option<Pt> {
        let codec = match codec {
            VideoCodec::H264 => Codec::H264,
            VideoCodec::H265 => Codec::H265,
        };
        self.payload(self.track, codec)
    }

    /// How the viewer wants what this track carries in `codec` marked, if it
    /// takes that.
    fn payload(&mut self, track: Option<Mid>, codec: Codec) -> Option<Pt> {
        let writer = self.rtc.writer(track?)?;
        let payload = writer
            .payload_params()
            .find(|params| params.spec().codec == codec)
            .map(PayloadParams::pt);
        payload
    }

    fn on_message(&mut self, message: ChannelData) -> Result<(), Box<dyn Error>> {
        if self.calls == Some(message.id) {
            if let Some(data) = self.answer(&message.data) {
                let answer = ChannelData { data, ..message };
                self.outgoing.push_back(Outgoing::Message(answer));
            }
        } else if self.hid != Some(message.id) {
            if let Phase::Showing { files, shells, .. } = &mut self.phase {
                files.receive(&message);
                shells.receive(&message);
            }
        } else if message.data.first() == HID_HANDSHAKE.first() {
            let data = HID_HANDSHAKE.to_vec();
            let answer = ChannelData { data, ..message };
            self.outgoing.push_back(Outgoing::Message(answer));
        } else if let Phase::Showing { input, .. } = &self.phase {
            input.enter(message.data)?;
        }
        Ok(())
    }

    /// Sends what the connection has room for. The rest waits until the
    /// viewer has received some of what went before it.
    fn send_outgoing(&mut self) -> Result<(), Box<dyn Error>> {
        while let Some(next) = self.outgoing.front() {
            let done = match next {
                Outgoing::Message(ChannelData { id, binary, data }) => {
                    match self.rtc.channel(*id) {
                        Some(mut channel) if data.len() <= LARGEST_MESSAGE => {
                            channel.write(*binary, data)?
                        }
                        // The viewer may have closed the channel meanwhile.
                        _ => true,
                    }
                }
                // What waits in a closed channel can no longer be counted, so
                // it closes empty.
                &Outgoing::Close(id) => {
                    let empty = queued(&mut self.rtc, id) == 0;
                    if empty {
                        self.rtc.direct_api().close_data_channel(id);
                    }
                    empty
                }
            };
            if !done {
                break;
            }
            self.outgoing.pop_front();
            self.drain()?;
        }
        Ok(())
    }

    /// Releases what the viewer holds once nothing came from it for too long.
    /// Returns how long the next look can wait.
    fn watch_silence(&mut self) -> Result<Duration, Box<dyn Error>> {
        let Some(heard) = self.heard else {
            return Ok(SILENCE);
        };
        let left = SILENCE.saturating_sub(heard.elapsed());
        if left.is_zero() {
            self.heard = None;
            self.release_input()?;
            return Ok(SILENCE);
        }
        Ok(left)
    }

    fn release_input(&self) -> Result<(), Box<dyn Error>> {
        match &self.phase {
            Phase::Showing { input, .. } => input.release_all(),
            _ => Ok(()),
        }
    }

    /// Answers a JSON-RPC call, as a KVM does. None for a message that is no
    /// call, and for a call that the clipboard answers later.
    fn answer(&mut self, call: &[u8]) -> Option<Vec<u8>> {
        let call: Value = serde_json::from_slice(call).ok()?;
        let id = call.get("id")?;
        let result = match (call["method"].as_str()?, &mut self.phase) {
            ("getVideoState", _) => Ok(self.video_state()),
            // A KVM is also a sound card of the computer it is plugged into,
            // which the viewer must not play on. This service is not.
            ("getUsbConfig", _) => Ok(Value::Null),
            ("getAudioConfig", _) => {
                let sounds = self.threads.sounds.as_ref();
                let enabled = sounds.is_some_and(|sounds| (sounds.is_available)());
                Ok(json!({"enabled": enabled}))
            }
            ("guestClipboardGet", Phase::Showing { clipboard, .. }) => {
                clipboard.get(id.clone());
                return None;
            }
            ("guestClipboardSet", Phase::Showing { clipboard, .. }) => {
                match call["params"]["text"].as_str() {
                    Some(text) => {
                        clipboard.set(id.clone(), text.to_owned());
                        return None;
                    }
                    None => Err(INVALID_PARAMS),
                }
            }
            ("guestFileDrop", Phase::Showing { files, .. }) => {
                files.announce(&call["params"]).ok_or(INVALID_PARAMS)
            }
            _ => Err(METHOD_NOT_FOUND),
        };
        Some(answer(id, result).to_string().into_bytes())
    }

    fn video_state(&self) -> Value {
        let (width, height) = self.size.unwrap_or_default();
        let shell = match &self.phase {
            Phase::Showing { shells, .. } => shells.are_allowed(),
            _ => false,
        };
        let clipboard = self.clipboard.map(|allowed| {
            let ClipboardCapabilities { read, write, .. } = allowed;
            json!({"read": read, "write": write})
        });
        let input = self
            .control
            .map(|Control { keyboard, mouse }| json!({"keyboard": keyboard, "mouse": mouse}));
        json!({
            // The viewer chooses this connection once it knows the picture size
            // and available controls.
            "ready": self.size.is_some() && self.control.is_some(),
            "width": width,
            "height": height,
            "source": "guest",
            "error": self.dark,
            "guestInput": input,
            "guestClipboard": clipboard,
            "guestFile": {"receive": matches!(self.phase, Phase::Showing { .. })},
            // Not the terminal of a KVM, which asks its viewer for no credit.
            "guestCreditTerminal": shell,
        })
    }

    fn report_state(&mut self) {
        self.notify("videoInputState", &self.video_state());
    }

    /// Sends a JSON-RPC notification, once the viewer has a channel for it.
    fn notify(&mut self, method: &str, params: &Value) {
        self.tell(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Sends a JSON-RPC message, like `notify`.
    fn tell(&mut self, message: &Value) {
        if let Some(id) = self.calls {
            self.outgoing.push_back(text(id, message));
        }
    }

    fn serve_input(&mut self) -> Result<(), Box<dyn Error>> {
        while let Phase::Showing { input, .. } = &self.phase {
            let Some(control) = input.next()? else {
                break;
            };
            self.control = Some(control);
            self.report_state();
        }
        Ok(())
    }

    fn serve_clipboard(&mut self) {
        while let Phase::Showing { clipboard, .. } = &self.phase {
            match clipboard.next() {
                None => break,
                Some(clipboard::Output::Opened(allowed)) => {
                    self.clipboard = Some(allowed);
                    self.report_state();
                }
                Some(clipboard::Output::Result { id, result }) => {
                    self.tell(&answer(&id, Ok(result)));
                }
            }
        }
    }

    fn serve_files(&mut self) {
        if let Phase::Showing { files, .. } = &self.phase {
            while let Some((channel, message)) = files.next() {
                self.outgoing.push_back(text(channel, &message));
            }
        }
    }

    /// Passes on what the shells print, once all else that waits is sent.
    fn serve_shells(&mut self) {
        let Phase::Showing { shells, .. } = &mut self.phase else {
            return;
        };
        let mut room = 0;
        if self.outgoing.is_empty() {
            let on_its_way: usize = shells.channels().map(|id| queued(&mut self.rtc, id)).sum();
            room = SHELL_OUTPUT.saturating_sub(on_its_way);
        }
        self.outgoing.extend(shells.next(room));
    }

    /// How long the shells' next output can wait, and the thread at most.
    fn shells_due_in(&self) -> Duration {
        let due = match &self.phase {
            Phase::Showing { shells, .. } => shells.due_in(),
            _ => None,
        };
        due.unwrap_or(SHUTDOWN_POLL)
    }

    /// Reads the packets that arrived. Returns whether there can be more.
    fn read_packets(&mut self) -> Result<bool, Box<dyn Error>> {
        let mut buffer = [0; DATAGRAM];
        for _ in 0..PACKETS_AT_ONCE {
            let (length, source) = match self.udp.recv_from(&mut buffer) {
                Ok(received) => received,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            // Only the computer that opened the WebSocket takes part.
            if source.ip() != self.connection.peer {
                continue;
            }
            let Ok(contents) = buffer[..length].try_into() else {
                continue;
            };
            let packet = Receive {
                proto: Protocol::Udp,
                source,
                destination: self.address,
                contents,
            };
            let now = Instant::now();
            let input = str0m::Input::Receive(now, packet);
            if self.rtc.accepts(&input) {
                self.heard = Some(now);
            }
            self.rtc.handle_input(input)?;
            self.drain()?;
        }
        Ok(true)
    }

    fn read_signals(&mut self) -> Result<(), Box<dyn Error>> {
        loop {
            match self.connection.socket.read() {
                Ok(Message::Text(text)) => match signaling::decode(&text)? {
                    Signal::Offer(sdp) => {
                        let offer = SdpOffer::from_sdp_string(&sdp)?;
                        let answer = self.rtc.sdp_api().accept_offer(offer)?;
                        self.drain()?;
                        self.signal(signaling::answer(&answer.to_sdp_string()))?;
                    }
                    // A viewer offers every address it has. Only the one it
                    // came from counts, and the others may have another form.
                    Signal::Candidate(line) => match Candidate::from_sdp_string(&line) {
                        Ok(candidate) if candidate.addr().ip() == self.connection.peer => {
                            self.rtc.add_remote_candidate(candidate);
                            self.drain()?;
                        }
                        _ => {}
                    },
                    Signal::Other => {}
                },
                Ok(Message::Close(_)) => return Err("the viewer left".into()),
                Ok(_) => {}
                Err(tungstenite::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(())
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn signal(&mut self, message: String) -> Result<(), Box<dyn Error>> {
        Ok(self.connection.socket.send(Message::text(message))?)
    }

    fn send_sound(&mut self) -> Result<(), Box<dyn Error>> {
        while let Phase::Showing {
            sound: Some((payload, sound)),
            ..
        } = &self.phase
        {
            let Some(packet) = sound.next() else {
                break;
            };
            let time = MediaTime::new(packet.position, Frequency::FORTY_EIGHT_KHZ);
            let writer = self.sound_track.and_then(|track| self.rtc.writer(track));
            let writer = writer.ok_or("the viewer takes no more sound")?;
            writer.write(*payload, Instant::now(), time, packet.data)?;
            self.drain()?;
        }
        Ok(())
    }

    fn send_pictures(&mut self) -> Result<(), Box<dyn Error>> {
        while let Phase::Showing {
            video: Some(video),
            input,
            ..
        } = &mut self.phase
        {
            match video.next()? {
                None => break,
                Some(Output::Began {
                    codec,
                    width,
                    height,
                    source,
                }) => {
                    input.show(Some(source))?;
                    self.payload = self.video_payload(codec);
                    self.dark = None;
                    self.size = Some((width, height));
                    self.report_state();
                }
                Some(Output::Dark(reason)) => {
                    input.show(None)?;
                    self.dark = Some(reason);
                    self.size = None;
                    self.report_state();
                }
                Some(Output::Pictures(pictures)) => {
                    for picture in pictures {
                        self.send_picture(picture)?;
                    }
                }
            }
            self.drain()?;
        }
        Ok(())
    }

    fn send_picture(&mut self, picture: Picture) -> Result<(), Box<dyn Error>> {
        let time = MediaTime::from_micros(picture.captured_us);
        let writer = self.track.and_then(|track| self.rtc.writer(track));
        let (writer, payload) = writer
            .zip(self.payload)
            .ok_or("the viewer takes no more video")?;
        writer.write(payload, Instant::now(), time, picture.data)?;
        self.drain()?;
        Ok(())
    }

    /// Orders the next picture as soon as the one before is encoded and what
    /// waits to be sent leaves quickly. Skipping a picture before it is
    /// encoded costs nothing; one that is encoded already is needed by all
    /// that follow.
    fn order_picture(&mut self) {
        let (
            Phase::Showing {
                video: Some(video), ..
            },
            Some(track),
        ) = (&mut self.phase, self.track)
        else {
            return;
        };
        if video.ordered {
            return;
        }
        let mut api = self.rtc.direct_api();
        let queued = api
            .stream_tx_by_mid(track, None)
            .and_then(|stream| stream.queue_info().map(|queue| queue.byte_size()));
        let bytes_a_second = self.bandwidth.as_f64() / 8.0;
        let leaves_in = queued.unwrap_or(0) as f64 / bytes_a_second.max(1.0);
        if leaves_in <= MOST_QUEUED.as_secs_f64() {
            video.order(Order {
                kbps: encoder_kbps(self.bandwidth),
                keyframe: std::mem::take(&mut self.keyframe),
            });
        }
    }
}

/// The service's end of the WebRTC connection, with `sound` or without.
fn peer(sound: bool, now: Instant) -> Rtc {
    Rtc::builder()
        .set_ice_lite(true)
        // The cheapest to encrypt on a computer; a viewer asks first for the
        // cheapest on a KVM.
        .set_srtp_profiles(&[SrtpProfile::AEAD_AES_128_GCM])
        .clear_codecs()
        .enable_h265(true)
        .enable_h264(true)
        .set_rtcp_report_interval_video(REPORT_INTERVAL)
        // Each packet of sound repeats the one before, so that a loss is made
        // good 10 ms later instead of heard.
        .enable_opus(sound, true)
        .enable_bwe(Some(FIRST_ESTIMATE))
        // The mean of three seconds is too old to follow a network that got
        // slower.
        .set_bwe_smoothing(false)
        .set_sctp_max_buffered_amount(LARGEST_MESSAGE)
        .build(now)
}

/// The bytes on this channel that the viewer has not received yet.
fn queued(rtc: &mut Rtc, id: ChannelId) -> usize {
    rtc.channel(id)
        .map_or(0, |mut channel| channel.buffered_amount())
}

/// A JSON message for a channel.
fn text(id: ChannelId, message: &Value) -> Outgoing {
    Outgoing::Message(ChannelData {
        id,
        binary: false,
        data: message.to_string().into_bytes(),
    })
}

/// The JSON-RPC answer to the call with this ID.
fn answer(id: &Value, result: Result<Value, (i32, &str)>) -> Value {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => {
            let error = json!({"code": code, "message": message});
            json!({"jsonrpc": "2.0", "id": id, "error": error})
        }
    }
}

/// The encoder's bitrate for a connection of this bandwidth.
fn encoder_kbps(bandwidth: Bitrate) -> i32 {
    (bandwidth.as_f64() / 1000.0 * ENCODER_SHARE).clamp(LEAST_KBPS, MOST_KBPS) as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use str0m::{change::SdpAnswer, media::Direction};

    #[test]
    fn the_encoder_gets_its_share_within_bounds() {
        assert_eq!(encoder_kbps(Bitrate::mbps(20)), 14_000);
        assert_eq!(encoder_kbps(Bitrate::kbps(100)), 1_000);
        assert_eq!(encoder_kbps(Bitrate::mbps(500)), 50_000);
    }

    #[test]
    fn a_viewer_that_wants_sound_connects_without_it() {
        for sound in [true, false] {
            let now = Instant::now();
            let mut viewer = Rtc::builder().build(now);
            let mut wanted = viewer.sdp_api();
            for kind in [MediaKind::Video, MediaKind::Audio] {
                wanted.add_media(kind, Direction::RecvOnly, None, None, None);
            }
            let (offer, pending) = wanted.apply().unwrap();
            let mut service = peer(sound, now);
            let answer = service.sdp_api().accept_offer(offer).unwrap();
            let answer = answer.to_sdp_string();
            assert!(answer.contains("H265/90000"));
            assert_eq!(answer.contains("opus/48000"), sound);
            // The viewer reads it from a message.
            let answer = SdpAnswer::from_sdp_string(&answer).unwrap();
            viewer.sdp_api().accept_answer(pending, answer).unwrap();
        }
    }
}
