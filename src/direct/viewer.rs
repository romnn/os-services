//! One viewer's connection, on the network thread: the WebSocket that sets
//! it up, the WebRTC peer and its packets. The thread never waits for the
//! encoder, so packets leave when they are due and answers are read at once.

use super::{
    clipboard::{self, Clipboard},
    files::{self, Files},
    input::{self, Control, Input},
    microphone::{self, Answer, Microphone, Microphones},
    newcomer::{Arrival, Caller, Connection},
    pairing::watch::Seat,
    pointer::{self, Pointer},
    shells::Shells,
    signaling::{self, End},
    sound::{Sound, Sounds},
    video::{Dark, Order, Output, Picture, Stream, Video},
    Door, SHUTDOWN_POLL, SIGNALS,
};
use crate::protocol::{ClipboardCapabilities, VideoCodec};
use crate::video::message::{self, Reach};
use jetkvm_desktop_pairing::{service::Offer, Name};
use mio::{Events, Interest, Poll, Waker};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    error::Error,
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Weak,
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
    media::{Frequency, MediaData, MediaKind, MediaTime, Mid, Pt},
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
/// The largest datagram there is. str0m takes none this large, but Windows fails
/// a read that has too little room, and anyone in the tailnet can send one.
const DATAGRAM: usize = 65_535;
/// The most a message can have, and all that wait in the connection together. A
/// viewer takes no more.
pub const LARGEST_MESSAGE: usize = 256 * 1024;
/// The most output of the viewer's shells that is on its way at once, as a
/// picture waits for it to pass.
const SHELL_OUTPUT: usize = 32 * 1024;
/// The high profile of H.264 at level 5.2, as in SDP. The encoders here write
/// this profile, or main, which is a part of it. The level is enough for
/// 3840x2160 at 60 pictures a second.
const H264_HIGH: u32 = 0x64_0034;
/// The answer to the viewer's HID handshake: its type and version.
const HID_HANDSHAKE: [u8; 2] = [1, 1];

/// Why a viewer goes whose network went.
const CLOSED: &str = "the service no longer listens here";

/// The JSON-RPC errors that a KVM gives too.
const METHOD_NOT_FOUND: (i32, &str) = (-32601, "Method not found");
const INVALID_PARAMS: (i32, &str) = (-32602, "Invalid params");
const NO_MICROPHONE: (i32, &str) = (-32000, "The sound server adds no microphone");

/// The ways to the other threads, each of which serves one viewer after
/// another.
pub struct Threads {
    pub streams: mpsc::Sender<Stream>,
    pub inputs: mpsc::Sender<input::Session>,
    pub seats: mpsc::Sender<Weak<Seat>>,
    /// None at the sign-in screen.
    pub desktop: Option<Desktop>,
    /// Wakes the network thread, for the threads of the viewer's shells.
    pub waker: Arc<Waker>,
}

/// All that a viewer can use beside the picture, the keyboard and the mouse. It
/// belongs to the user who is signed in, so what is new belongs here too.
pub struct Desktop {
    pub clipboards: mpsc::Sender<clipboard::Session>,
    pub files: mpsc::Sender<files::Session>,
    /// None on a system whose sound the service cannot capture.
    pub sounds: Option<Sounds>,
    /// None on a system where the service cannot add a microphone.
    pub microphones: Option<Microphones>,
    /// None on a system whose pictures always have the pointer.
    pub pointers: Option<mpsc::Sender<pointer::Session>>,
    /// Whether a viewer can open a shell.
    pub terminal: bool,
}

/// Something for the network to do on a channel.
#[derive(Debug, PartialEq)]
pub enum Outgoing {
    Message(ChannelData),
    Close(ChannelId),
}

pub struct Viewer<'a> {
    connection: Connection,
    /// Who it is.
    seat: Arc<Seat>,
    /// Where it came in, and its packets do.
    door: Arc<Door>,
    datagram: Box<[u8]>,
    threads: &'a Threads,
    rtc: Rtc,
    /// The answer to its offer, which it gets as soon as it is served.
    answer: String,
    phase: Phase,
    /// The track for the video, if the viewer wants any.
    track: Option<Mid>,
    /// The track for the sound, if the viewer wants any.
    sound_track: Option<Mid>,
    /// What brings the viewer's voice.
    voice_track: Option<Mid>,
    bandwidth: Bitrate,
    /// Whether the viewer needs a keyframe to go on.
    keyframe: bool,
    /// The channel for the viewer's calls, once it is open.
    calls: Option<ChannelId>,
    /// The channel for its keyboard and mouse.
    hid: Option<ChannelId>,
    /// What the pointer looks like, while the viewer draws it and the pictures leave
    /// it out.
    pointer: Option<Pointer>,
    /// What still has to go out on the channels, in order.
    outgoing: VecDeque<Outgoing>,
    /// When something last came from it; None once that is too long ago.
    heard: Option<Instant>,
    /// Why no display shows a picture, while none does.
    dark: Option<Dark>,
    /// The size and the format of the pictures, once the capture is open.
    size: Option<(usize, usize)>,
    format: Option<(VideoCodec, Pt)>,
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
        /// None at the sign-in screen.
        desktop: Option<Shared>,
    },
}

/// What one viewer uses of the [`Desktop`].
struct Shared {
    clipboard: Clipboard,
    files: Files,
    shells: Shells,
    /// None while the viewer has no track for it that takes Opus.
    sound: Option<(Pt, Sound)>,
    /// None where the service cannot add a microphone.
    microphone: Option<Microphone>,
}

impl Phase {
    fn desktop(&self) -> Option<&Shared> {
        match self {
            Self::Showing { desktop, .. } => desktop.as_ref(),
            Self::Setup { .. } => None,
        }
    }

    fn desktop_mut(&mut self) -> Option<&mut Shared> {
        match self {
            Self::Showing { desktop, .. } => desktop.as_mut(),
            Self::Setup { .. } => None,
        }
    }
}

/// What the viewer knows of the screen, and of what it can do here. Each of
/// these replaces the one before, and what is missing in it counts as not
/// there, so it always has every part.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoInputState {
    /// The viewer chooses this connection once it knows the picture size and
    /// the available controls.
    ready: bool,
    width: usize,
    height: usize,
    source: &'static str,
    /// Why there is no picture now.
    error: Option<&'static str>,
    /// None until that is known. While there is no picture, false means that
    /// nothing that the viewer enters brings it back.
    guest_input: Option<Control>,
    guest_clipboard: Option<GuestClipboard>,
    guest_file: GuestFile,
    /// Not the terminal of a KVM, which asks its viewer for no credit.
    guest_credit_terminal: bool,
    /// Whether the user of this computer has not signed in, which is why there is
    /// nothing but the picture and the input.
    before_sign_in: bool,
}

#[derive(Serialize)]
struct GuestClipboard {
    read: bool,
    write: bool,
}

#[derive(Serialize)]
struct GuestFile {
    receive: bool,
}

impl<'a> Viewer<'a> {
    /// The viewer that arrived, unless somebody else is `connected` whom it does
    /// not replace. None when it gets no place: that changes nothing for the one
    /// before.
    pub fn admit(arrival: Arrival, connected: Option<&Self>, threads: &'a Threads) -> Option<Self> {
        let Arrival {
            mut connection,
            caller: Caller { offer, guest },
            door,
            admission: _until_the_offer_is_answered,
        } = arrival;
        let peer = connection.peer;
        let connected = connected.and_then(|viewer| viewer.seat.guest().clone());
        if let Some(other) = connected.filter(|other| !offer.may_replace(&other.key)) {
            let (name, other_name) = (&guest.name, &other.name);
            eprintln!("direct: {name} at {peer} leaves the place to {other_name}");
            let occupied = offer.occupied(other.name, other.key);
            // Whoever left reads no more.
            let _ = connection.socket.send(Message::text(occupied));
            connection.end(signaling::answered());
            return None;
        }
        let Some(door) = door.upgrade().filter(|door| !door.is_closed()) else {
            connection.refuse(&*Box::<dyn Error>::from(CLOSED));
            return None;
        };
        let name = guest.name.clone();
        let seat = Arc::new(Seat::new(guest));
        let watched = Arc::downgrade(&seat);
        let mut viewer = Self::new(connection, seat, door, threads);
        // The one before is watched until this one has the place. Somebody can have
        // removed this one since its offer was checked, which the first look finds.
        let accepted = viewer
            .accept(offer)
            .and_then(|()| Ok(threads.seats.send(watched)?));
        if let Err(error) = accepted {
            viewer.connection.refuse(&*error);
            return None;
        }
        eprintln!("direct: {peer} connected as {name}");
        Some(viewer)
    }

    fn new(connection: Connection, seat: Arc<Seat>, door: Arc<Door>, threads: &'a Threads) -> Self {
        let now = Instant::now();
        let sounds = threads.desktop.as_ref().and_then(|all| all.sounds.as_ref());
        Self {
            connection,
            seat,
            door,
            datagram: vec![0; DATAGRAM].into(),
            threads,
            rtc: peer(sounds.is_some(), now),
            answer: String::new(),
            phase: Phase::Setup { until: now + SETUP },
            track: None,
            sound_track: None,
            voice_track: None,
            bandwidth: FIRST_ESTIMATE,
            keyframe: false,
            calls: None,
            hid: None,
            pointer: None,
            outgoing: VecDeque::new(),
            heard: None,
            dark: None,
            size: None,
            format: None,
            control: None,
            clipboard: None,
        }
    }

    /// Makes the answer to its offer, which says all that the viewer wants.
    fn accept(&mut self, offer: Offer) -> Result<(), Box<dyn Error>> {
        let wanted = SdpOffer::from_sdp_string(offer.sdp())?;
        // str0m takes one change at a time, each followed by a drain.
        let candidate = Candidate::host(self.door.address, "udp")?;
        self.rtc.add_local_candidate(candidate);
        self.drain()?;
        self.rtc.bwe().set_bitrate(Bitrate::ZERO, MOST_BANDWIDTH);
        let answer = self.rtc.sdp_api().accept_offer(wanted)?;
        self.answer = offer.answer(&answer.to_sdp_string());
        self.drain()?;
        for line in &answer.media_lines {
            // The line for the channels is none.
            let Some(media) = self.rtc.media(line.mid()) else {
                continue;
            };
            let (kind, direction) = (media.kind(), media.direction());
            if direction.is_sending() {
                match kind {
                    MediaKind::Video => self.track = Some(line.mid()),
                    MediaKind::Audio => self.sound_track = Some(line.mid()),
                }
            }
            if direction.is_receiving() && kind == MediaKind::Audio {
                self.voice_track = Some(line.mid());
            }
        }
        // There is a track also for a viewer that takes none of the codecs.
        if self.track.is_some() && self.video_codecs().is_empty() {
            return Err("the viewer takes neither H.265 nor H.264".into());
        }
        Ok(())
    }

    /// Serves the viewer until it leaves, until one from `arrivals` takes its
    /// place, or until `shutdown`. Returns the one that took its place.
    pub fn run(
        mut self,
        poll: &mut Poll,
        arrivals: &mpsc::Receiver<Arrival>,
        shutdown: &AtomicBool,
    ) -> Option<Self> {
        let peer = self.connection.peer;
        let (next, reason) = match self.serve(poll, arrivals, shutdown) {
            Ok(Some(next)) => (Some(next), End::TakenOver.into()),
            Ok(None) => (None, "the service stops".into()),
            Err(error) => (None, error),
        };
        eprintln!("direct: {peer} disconnected: {reason}");
        let by = next.as_ref().and_then(|next| next.seat.guest().clone());
        if let Some(by) = by {
            self.say_who_takes_over(&by.name);
        }
        self.connection.end(signaling::end(&*reason));
        next
    }

    /// Tells the viewer whose turn it is now, where nobody else can read it. The
    /// close frame says the rest, so nothing waits for this to arrive.
    fn say_who_takes_over(&mut self, by: &Name) {
        let Some(id) = self.calls else { return };
        let message =
            json!({"jsonrpc": "2.0", "method": "otherSessionConnected", "params": {"by": by}});
        // Nothing else that waits still matters.
        self.outgoing.clear();
        self.outgoing.push_back(text(id, &message));
        if let Err(error) = self.send_outgoing() {
            eprintln!("direct: the viewer does not learn who took over: {error}");
        }
    }

    /// Serves the viewer until another one takes its place, which it returns,
    /// until `shutdown`, or until an error.
    fn serve(
        &mut self,
        poll: &mut Poll,
        arrivals: &mpsc::Receiver<Arrival>,
        shutdown: &AtomicBool,
    ) -> Result<Option<Self>, Box<dyn Error>> {
        let signals = self.connection.socket.get_mut().source();
        poll.registry()
            .register(signals, SIGNALS, Interest::READABLE)?;
        let answer = std::mem::take(&mut self.answer);
        self.signal(answer)?;
        let mut events = Events::with_capacity(16);
        let mut more_packets = false;
        while !shutdown.load(Ordering::Relaxed) {
            let due = self.drain()?;
            if !self.rtc.is_alive() {
                return Err("the connection was lost".into());
            }
            if self.door.is_closed() {
                return Err(CLOSED.into());
            }
            // Comes before the arrivals: one that has to go hears this, and not that
            // somebody took over.
            if self.seat.guest().is_none() {
                return Err(End::NotKnown.into());
            }
            let successor = arrivals
                .try_recv()
                .ok()
                .and_then(|arrival| Self::admit(arrival, Some(self), self.threads));
            if successor.is_some() {
                return Ok(successor);
            }
            if matches!(self.phase, Phase::Setup { until } if Instant::now() >= until) {
                return Err("it did not connect in time".into());
            }
            self.order_picture();
            let mut wait = due.saturating_duration_since(Instant::now());
            wait = wait.min(self.shells_due_in()).min(self.watch_silence());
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
            self.send_outgoing()?;
            self.rtc
                .handle_input(str0m::Input::Timeout(Instant::now()))?;
        }
        Ok(None)
    }

    /// Passes on what the threads have for the viewer.
    fn pass_on(&mut self) -> Result<(), Box<dyn Error>> {
        self.send_sound()?;
        self.send_pictures()?;
        self.serve_input()?;
        self.serve_clipboard();
        self.serve_files();
        self.serve_shells();
        self.serve_microphone();
        self.serve_pointer();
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
                    let _ = self.door.udp.send_to(&packet.contents, packet.destination);
                }
                str0m::Output::Event(event) => self.on_event(event)?,
            }
        }
    }

    fn on_event(&mut self, event: Event) -> Result<(), Box<dyn Error>> {
        match event {
            Event::MediaData(voice) => self.play_voice(voice),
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
                self.release_input();
            }
            Event::ChannelData(data) => self.on_message(data)?,
            Event::ChannelOpen(id, label) => {
                if let Some(Shared { files, shells, .. }) = self.phase.desktop_mut() {
                    files.channel_opened(id, &label);
                    shells.channel_opened(id, &label);
                }
            }
            Event::ChannelClose(id) => {
                if let Some(Shared { files, shells, .. }) = self.phase.desktop_mut() {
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
        // The viewer signed the fingerprint of its certificate, which str0m has
        // compared. SHA-1 would prove nothing, and str0m takes that too.
        let shown = self.rtc.direct_api().remote_dtls_fingerprint().cloned();
        if shown.is_none_or(|shown| !shown.hash_func.eq_ignore_ascii_case("sha-256")) {
            return Err("the viewer did not sign its certificate with SHA-256".into());
        }
        let (input, session) = Input::new(self.threads.waker.clone());
        self.threads.inputs.send(session)?;
        let desktop = self.threads.desktop.as_ref();
        self.phase = Phase::Showing {
            video: self.start_video()?,
            input,
            desktop: desktop.map(|all| self.share(all)).transpose()?,
        };
        Ok(())
    }

    fn share(&mut self, desktop: &Desktop) -> Result<Shared, Box<dyn Error>> {
        let (clipboard, session) = Clipboard::new();
        desktop.clipboards.send(session)?;
        let (files, session) = Files::new();
        desktop.files.send(session)?;
        Ok(Shared {
            clipboard,
            files,
            shells: Shells::new(desktop.terminal, self.threads.waker.clone()),
            sound: self.start_sound(desktop.sounds.as_ref())?,
            microphone: desktop.microphones.as_ref().and_then(Microphones::open),
        })
    }

    /// The codecs that the viewer can decode, the better one first. Empty when it
    /// has no track for them.
    fn video_codecs(&mut self) -> Vec<VideoCodec> {
        [VideoCodec::H265, VideoCodec::H264]
            .into_iter()
            .filter(|&codec| self.video_payload(codec).is_some())
            .collect()
    }

    fn start_video(&mut self) -> Result<Option<Video>, Box<dyn Error>> {
        let codecs = self.video_codecs();
        if codecs.is_empty() {
            return Ok(None);
        }
        let (pictures, stream) = Video::new(codecs);
        self.threads.streams.send(stream)?;
        Ok(Some(pictures))
    }

    fn start_sound(
        &mut self,
        sounds: Option<&Sounds>,
    ) -> Result<Option<(Pt, Sound)>, Box<dyn Error>> {
        let payload = self.payload(self.sound_track, Codec::Opus);
        let (Some(payload), Some(sounds)) = (payload, sounds) else {
            return Ok(None);
        };
        let (packets, session) = Sound::new();
        sounds.sessions.send(session)?;
        Ok(Some((payload, packets)))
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
            if let Some(Shared { files, shells, .. }) = self.phase.desktop_mut() {
                files.receive(&message);
                shells.receive(&message);
            }
        } else if message.data.first() == HID_HANDSHAKE.first() {
            let data = HID_HANDSHAKE.to_vec();
            let answer = ChannelData { data, ..message };
            self.outgoing.push_back(Outgoing::Message(answer));
        } else if let Phase::Showing { input, .. } = &self.phase {
            input.enter(message.data);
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
    fn watch_silence(&mut self) -> Duration {
        let Some(heard) = self.heard else {
            return SILENCE;
        };
        let left = SILENCE.saturating_sub(heard.elapsed());
        if left.is_zero() {
            self.heard = None;
            self.release_input();
            return SILENCE;
        }
        left
    }

    fn release_input(&self) {
        if let Phase::Showing { input, .. } = &self.phase {
            input.release_all();
        }
    }

    /// Answers a JSON-RPC call, as a KVM does. None for a message that is no
    /// call, and for a call that the clipboard answers later.
    fn answer(&mut self, call: &[u8]) -> Option<Vec<u8>> {
        let call: Value = serde_json::from_slice(call).ok()?;
        let id = call.get("id")?;
        let desktop = self.threads.desktop.as_ref();
        let sounds = desktop.and_then(|all| all.sounds.as_ref());
        let microphones = desktop.and_then(|all| all.microphones.as_ref());
        let result = match (call["method"].as_str()?, self.phase.desktop_mut()) {
            ("getVideoState", _) => Ok(json!(self.video_state())),
            // A KVM is also a sound card of the computer it is plugged into,
            // which the viewer must not play on. This service is not.
            ("getUsbConfig", _) => Ok(Value::Null),
            ("getAudioConfig", _) => {
                let enabled = sounds.is_some_and(|sounds| (sounds.is_available)());
                Ok(json!({"enabled": enabled}))
            }
            (
                "getMicrophoneState",
                Some(Shared {
                    microphone: Some(_),
                    ..
                }),
            ) if microphones.is_some_and(|all| (all.is_available)()) => {
                Ok(json!({"enabled": true}))
            }
            (
                "guestMicrophoneSet",
                Some(Shared {
                    microphone: Some(microphone),
                    ..
                }),
            ) => match call["params"]["enabled"].as_bool() {
                Some(true) if self.voice_track.is_none() => Err(NO_MICROPHONE),
                Some(on) => {
                    microphone.turn(on, id.clone());
                    return None;
                }
                None => Err(INVALID_PARAMS),
            },
            ("guestPointerSet", _) => self.set_pointer(&call["params"]),
            ("guestClipboardGet", Some(Shared { clipboard, .. })) => {
                clipboard.get(id.clone());
                return None;
            }
            ("guestClipboardSet", Some(Shared { clipboard, .. })) => {
                match call["params"]["text"].as_str() {
                    Some(text) => {
                        clipboard.set(id.clone(), text.to_owned());
                        return None;
                    }
                    None => Err(INVALID_PARAMS),
                }
            }
            ("guestFileDrop", Some(Shared { files, .. })) => {
                files.announce(&call["params"]).ok_or(INVALID_PARAMS)
            }
            _ => Err(METHOD_NOT_FOUND),
        };
        Some(answer(id, result).to_string().into_bytes())
    }

    /// Leaves the pointer to the viewer, which hears what it looks like from then
    /// on, or draws it into the pictures again.
    fn set_pointer(&mut self, params: &Value) -> Result<Value, (i32, &'static str)> {
        let desktop = self.threads.desktop.as_ref();
        let pointers = desktop.and_then(|all| all.pointers.as_ref());
        let pointers = pointers.ok_or(METHOD_NOT_FOUND)?;
        let drawn = params["drawn"].as_bool().ok_or(INVALID_PARAMS)?;
        if drawn != self.pointer.is_some() {
            self.pointer = drawn.then(|| Pointer::open(pointers)).flatten();
        }
        Ok(Value::Null)
    }

    fn video_state(&self) -> VideoInputState {
        let (width, height) = self.size.unwrap_or_default();
        let desktop = self.phase.desktop();
        let clipboard = self.clipboard.map(|allowed| {
            let ClipboardCapabilities { read, write, .. } = allowed;
            GuestClipboard { read, write }
        });
        let before_sign_in = self.threads.desktop.is_none();
        let (read, write) = (false, false);
        let no_clipboard = before_sign_in.then_some(GuestClipboard { read, write });
        let takes_input = self.dark.is_none_or(|dark| dark.takes_input);
        VideoInputState {
            ready: self.size.is_some() && self.control.is_some(),
            width,
            height,
            source: "guest",
            error: self.dark.map(|dark| dark.reason),
            guest_input: if takes_input {
                self.control
            } else {
                Some(Control::NONE)
            },
            guest_clipboard: clipboard.or(no_clipboard),
            guest_file: GuestFile {
                receive: desktop.is_some(),
            },
            guest_credit_terminal: desktop.is_some_and(|all| all.shells.are_allowed()),
            before_sign_in,
        }
    }

    fn report_state(&mut self) {
        let state = json!(self.video_state());
        self.notify("videoInputState", &state);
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
        while let Some(Shared { clipboard, .. }) = self.phase.desktop() {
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
        if let Some(Shared { files, .. }) = self.phase.desktop() {
            while let Some((channel, message)) = files.next() {
                self.outgoing.push_back(text(channel, &message));
            }
        }
    }

    /// Passes on what the shells print, once all else that waits is sent.
    fn serve_shells(&mut self) {
        let Some(Shared { shells, .. }) = self.phase.desktop_mut() else {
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
        let due = self.phase.desktop().and_then(|all| all.shells.due_in());
        due.unwrap_or(SHUTDOWN_POLL)
    }

    fn serve_microphone(&mut self) {
        while let Some(Shared {
            microphone: Some(microphone),
            ..
        }) = self.phase.desktop()
        {
            let Some(Answer { call, done }) = microphone.answer() else {
                break;
            };
            let result = done.then_some(Value::Null).ok_or(NO_MICROPHONE);
            self.tell(&answer(&call, result));
        }
    }

    fn serve_pointer(&mut self) {
        let (Some(pointer), Some(calls)) = (&mut self.pointer, self.calls) else {
            return;
        };
        let room = self.outgoing.is_empty() && queued(&mut self.rtc, calls) == 0;
        if let Some(look) = pointer.next(room) {
            self.notify("guestPointer", &look);
        }
    }

    /// Reads the packets that arrived. Returns whether there can be more.
    fn read_packets(&mut self) -> Result<bool, Box<dyn Error>> {
        for _ in 0..PACKETS_AT_ONCE {
            let (length, source) = match self.door.udp.recv_from(&mut self.datagram) {
                Ok(received) => received,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            let Ok(contents) = self.datagram[..length].try_into() else {
                continue;
            };
            let packet = Receive {
                proto: Protocol::Udp,
                source,
                destination: self.door.address,
                contents,
            };
            let now = Instant::now();
            let input = str0m::Input::Receive(now, packet);
            // The port is open to all, and a packet that is not part of this
            // connection, as one of the viewer before, can end it.
            if source.ip() != self.connection.peer || !self.rtc.accepts(&input) {
                continue;
            }
            self.heard = Some(now);
            self.rtc.handle_input(input)?;
            self.drain()?;
        }
        Ok(true)
    }

    /// Nothing counts on the WebSocket after the answer but its end.
    fn read_signals(&mut self) -> Result<(), Box<dyn Error>> {
        loop {
            match self.connection.socket.read() {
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

    /// Plays what the viewer says, while its microphone is on.
    fn play_voice(&self, voice: MediaData) {
        let is_voice =
            self.voice_track == Some(voice.mid) && voice.params.spec().codec == Codec::Opus;
        if let Some(Shared {
            microphone: Some(microphone),
            ..
        }) = self.phase.desktop()
        {
            if is_voice {
                microphone.play(microphone::Packet {
                    number: **voice.seq_range.start(),
                    position: voice.time.rebase(Frequency::FORTY_EIGHT_KHZ).numer(),
                    data: voice.data,
                });
            }
        }
    }

    fn send_sound(&mut self) -> Result<(), Box<dyn Error>> {
        while let Some(Shared {
            sound: Some((payload, sound)),
            ..
        }) = self.phase.desktop()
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
                    input.show(Some(source));
                    self.format = self.video_payload(codec).map(|payload| (codec, payload));
                    self.dark = None;
                    self.size = Some((width, height));
                    self.report_state();
                }
                Some(Output::Dark(dark)) => {
                    input.show(None);
                    self.dark = Some(dark);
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
        let (writer, (codec, payload)) = writer
            .zip(self.format)
            .ok_or("the viewer takes no more video")?;
        let Picture { data, shown_us, .. } = picture;
        // The input of this viewer needs no reach: it names a place on the display.
        let marked = message::mark(codec, &data, Reach::ALL, shown_us);
        writer.write(payload, Instant::now(), time, marked.unwrap_or(data))?;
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
                pointer: self.pointer.is_none(),
            });
        }
    }
}

/// The service's end of the WebRTC connection, with `sound` or without.
fn peer(sound: bool, now: Instant) -> Rtc {
    let mut config = Rtc::builder()
        .set_ice_lite(true)
        // The cheapest to encrypt on a computer; a viewer asks first for the
        // cheapest on a KVM.
        .set_srtp_profiles(&[SrtpProfile::AEAD_AES_128_GCM])
        .clear_codecs()
        .enable_h265(true)
        .set_rtcp_report_interval_video(REPORT_INTERVAL)
        // Each packet of sound repeats the one before, so that a loss is made
        // good 10 ms later instead of heard.
        .enable_opus(sound, true)
        // The microphone puts the viewer's voice in order itself.
        .set_reordering_size_audio(0)
        .enable_bwe(Some(FIRST_ESTIMATE))
        // The mean of three seconds is too old to follow a network that got
        // slower.
        .set_bwe_smoothing(false)
        .set_sctp_max_buffered_amount(LARGEST_MESSAGE);
    // The numbers are str0m's own for this format. The viewer's count.
    let (format, resend) = (Pt::from(114), Some(Pt::from(115)));
    config
        .codec_config()
        .add_h264(format, resend, true, H264_HIGH);
    config.build(now)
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
    use std::net::SocketAddr;
    use str0m::{change::SdpAnswer, media::Direction};
    #[cfg(target_os = "linux")]
    use {
        crate::{direct::video::FPS, video::openh264::OpenH264},
        yuv::{YuvChromaSubsampling, YuvPlanarImageMut},
    };

    #[test]
    fn the_encoder_gets_its_share_within_bounds() {
        assert_eq!(encoder_kbps(Bitrate::mbps(20)), 14_000);
        assert_eq!(encoder_kbps(Bitrate::kbps(100)), 1_000);
        assert_eq!(encoder_kbps(Bitrate::mbps(500)), 50_000);
    }

    /// str0m always sends in the packetization mode 1.
    #[test]
    fn h264_is_only_agreed_on_as_it_is_sent() {
        // Which of these the viewer gets, and as what.
        let agreed = |offered: &[(bool, u32)]| -> Vec<_> {
            let now = Instant::now();
            let mut takes = Rtc::builder().clear_codecs();
            for (number, &(mode, format)) in (100..).zip(offered) {
                let codecs = takes.codec_config();
                codecs.add_h264(Pt::from(number), None, mode, format);
            }
            let mut viewer = takes.build(now);
            let mut wanted = viewer.sdp_api();
            let track = wanted.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
            let (offer, _) = wanted.apply().unwrap();
            let mut service = peer(false, now);
            service.sdp_api().accept_offer(offer).unwrap();
            let writer = service.writer(track).unwrap();
            let formats = writer.payload_params();
            formats
                .map(|format| (*format.pt(), format.spec().format.profile_level_id))
                .collect()
        };
        let (baseline, high_at_a_lower_level) = (0x42_e01f, 0x64_001f);
        assert_eq!(agreed(&[(true, baseline), (false, H264_HIGH)]), []);
        let mut offered = vec![(true, baseline), (true, high_at_a_lower_level)];
        assert_eq!(agreed(&offered), [(101, Some(H264_HIGH))]);
        offered.push((true, H264_HIGH));
        assert_eq!(agreed(&offered), [(102, Some(H264_HIGH))]);
    }

    /// The largest pictures are those that ask for the highest level.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_largest_picture_is_within_what_is_agreed_on() {
        let (width, height) = (3840, 2160);
        let mut encoder = OpenH264::new((width, height), FPS, MOST_KBPS as i32).unwrap();
        let sampling = YuvChromaSubsampling::Yuv420;
        let picture = YuvPlanarImageMut::alloc(width as u32, height as u32, sampling);
        let picture = encoder.encode(&picture.to_fixed(), false, true, Instant::now());
        let picture = picture.unwrap().unwrap().data;
        // The parameters of the sequence start with the profile and the level.
        let start = [0, 0, 1, 0x67];
        let at = picture.windows(4).position(|bytes| bytes == start).unwrap();
        let [profile, _constraints, level] = *picture[at + 4..].first_chunk().unwrap();
        let [_, high, _, most] = H264_HIGH.to_be_bytes();
        let main = 77;
        assert!([main, high].contains(&profile), "{profile}");
        assert_eq!(level, most);
    }

    /// A viewer that also has a KVM goes over to it when it hears nothing for
    /// two seconds.
    #[test]
    fn a_viewer_hears_of_a_screen_that_stands_still() {
        let start = Instant::now();
        let mut now = start;
        let [here, there] = [1, 2].map(|port| SocketAddr::from(([127, 0, 0, 1], port)));
        let mut service = peer(false, now);
        let mut viewer = Rtc::builder().build(now);
        for (rtc, address) in [(&mut service, here), (&mut viewer, there)] {
            rtc.add_local_candidate(Candidate::host(address, "udp").unwrap());
        }
        let mut wanted = viewer.sdp_api();
        wanted.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, pending) = wanted.apply().unwrap();
        let answer = service.sdp_api().accept_offer(offer).unwrap();
        viewer.sdp_api().accept_answer(pending, answer).unwrap();

        // The clock of the test, which nobody waits for.
        let (mut heard, mut longest) = (now, Duration::ZERO);
        while now < start + Duration::from_secs(60) {
            let mut due = now + Duration::from_secs(1);
            for to_viewer in [true, false] {
                let (from, to, source, destination) = if to_viewer {
                    (&mut service, &mut viewer, here, there)
                } else {
                    (&mut viewer, &mut service, there, here)
                };
                loop {
                    match from.poll_output().unwrap() {
                        str0m::Output::Timeout(at) => break due = due.min(at),
                        str0m::Output::Event(_) => {}
                        str0m::Output::Transmit(packet) => {
                            if to_viewer {
                                longest = longest.max(now - heard);
                                heard = now;
                            }
                            let proto = Protocol::Udp;
                            let packet = Receive::new(proto, source, destination, &packet.contents);
                            let input = str0m::Input::Receive(now, packet.unwrap());
                            to.handle_input(input).unwrap();
                        }
                    }
                }
            }
            now = due.max(now + Duration::from_millis(1));
            for rtc in [&mut service, &mut viewer] {
                rtc.handle_input(str0m::Input::Timeout(now)).unwrap();
            }
        }
        assert!(service.is_connected() && viewer.is_connected());
        assert!(longest < Duration::from_secs(1), "{longest:?}");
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
