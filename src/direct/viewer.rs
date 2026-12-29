//! One viewer's connection, on the network thread: the WebSocket that sets
//! it up, the WebRTC peer and its packets. The thread never waits for the
//! encoder, so packets leave when they are due and answers are read at once.

use super::frame_rate::{self, Rate};
use super::{
    clipboard::{self, Clipboard},
    copied,
    displays::{self, Displays, Offered},
    files::{self, Files},
    input::{self, Control, Input},
    load::Load,
    microphone::{self, Microphone, Microphones, News},
    newcomer::{Arrival, Caller, Connection},
    pairing::{watch::Seat, Settings},
    pointer::{self, Pointer},
    shells::Shells,
    signaling::{self, End},
    sound::{Sound, Sounds},
    video::{Began, Dark, Order, Output, Picture, Stream, Video},
    Door, SHUTDOWN_POLL, SIGNALS,
};
use crate::protocol::{ClipboardCapabilities, VideoCodec};
use crate::video::message::{self, Reach};
use jetkvm_desktop_pairing::{service::Offer, Name};
use mio::{Events, Interest, Poll, Waker};
use serde::{Deserialize, Serialize};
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
    media::{Direction, Frequency, MediaData, MediaKind, MediaTime, Mid, Pt},
    net::{Protocol, Receive},
    rtp::{rtcp::Rtcp, RawPacket},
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
/// Leave a second for the reason to reach the viewer before its own
/// ten-second setup timeout.
const SETUP: Duration = Duration::from_secs(9);
/// What the viewer holds is released when nothing came from it for this long.
/// It sends more often even while nothing happens, and the connection counts
/// as lost much later.
pub(super) const SILENCE: Duration = Duration::from_secs(4);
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
const NO_VIDEO: &str = "the viewer takes no more video";

/// The JSON-RPC errors that a KVM gives too.
const METHOD_NOT_FOUND: (i32, &str) = (-32601, "Method not found");
pub(super) const INVALID_PARAMS: (i32, &str) = (-32602, "Invalid params");
const NO_LOAD: (i32, &str) = (-32000, "The load of the processor cannot be watched");
/// Its message says what someone has to do.
const NO_MICROPHONE: i32 = -32000;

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
    #[cfg(target_os = "linux")]
    pub awake: mpsc::Sender<super::awake::Request>,
    pub clipboards: mpsc::Sender<clipboard::Session>,
    pub files: mpsc::Sender<files::Session>,
    pub copies: Option<mpsc::SyncSender<copied::Request>>,
    pub displays: mpsc::Sender<displays::Session>,
    pub audio: Audio,
    /// None on a system whose pictures always have the pointer.
    pub pointers: Option<mpsc::Sender<pointer::Session>>,
    /// Whether a viewer can open a shell.
    pub terminal: bool,
}

/// Only the workers this desktop allows can serve a viewer.
pub struct Audio {
    sounds: Result<Sounds, NoSound>,
    microphones: Option<Microphones>,
    #[cfg(target_os = "linux")]
    devices: Option<super::pipewire::Devices>,
}

pub enum NoSound {
    Denied,
    Unsupported,
}

impl Audio {
    pub fn start<'scope>(
        scope: &'scope thread::Scope<'scope, '_>,
        waker: &'scope Waker,
        settings: &Settings,
    ) -> Self {
        let audio = Self::new(
            settings,
            || super::sound::start(scope, waker, settings.keep_speakers_on),
            || microphone::start(scope, waker),
        );
        #[cfg(target_os = "linux")]
        let audio = Self {
            devices: super::pipewire::Devices::start(scope, waker, settings),
            ..audio
        };
        audio
    }

    pub fn new(
        settings: &Settings,
        sound: impl FnOnce() -> Option<Sounds>,
        microphone: impl FnOnce() -> Microphones,
    ) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            devices: None,
            sounds: if settings.allow_sound {
                sound().ok_or(NoSound::Unsupported)
            } else {
                Err(NoSound::Denied)
            },
            microphones: settings.allow_microphone.then(microphone),
        }
    }
}

impl Threads {
    /// Sound and voice share one line. Keep only the directions the viewer
    /// wants and the desktop can serve, from the viewer's point of view.
    fn audio_direction(&self, wanted: Direction) -> Direction {
        let Some(Desktop { audio, .. }) = &self.desktop else {
            return Direction::Inactive;
        };
        let voice = wanted.is_sending() && audio.microphones.is_some();
        let sound = wanted.is_receiving() && audio.sounds.is_ok();
        match (voice, sound) {
            (true, true) => Direction::SendRecv,
            (true, false) => Direction::SendOnly,
            (false, true) => Direction::RecvOnly,
            (false, false) => Direction::Inactive,
        }
    }

    /// str0m reverses the directions in the offer to make its answer.
    fn limit_audio(&self, wanted: SdpOffer) -> SdpOffer {
        if self.audio_direction(Direction::SendRecv) == Direction::SendRecv {
            return wanted;
        }
        let mut offer = (*wanted).clone();
        for line in &mut offer.media_lines {
            if !line.typ.is_media() || !MediaKind::from(line.typ.clone()).is_audio() {
                continue;
            }
            let direction = self.audio_direction(line.direction());
            if direction != line.direction() {
                line.set_direction(direction);
            }
        }
        offer.into()
    }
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
    #[cfg(target_os = "linux")]
    burst: super::burst::Burst,
    threads: &'a Threads,
    rtc: Rtc,
    /// The answer to its offer, which it gets as soon as it is served.
    answer: String,
    phase: Phase<'a>,
    /// Stopping either stream in the menu bar ends sharing for this viewer.
    #[cfg(target_os = "macos")]
    refusal: Arc<crate::macos::screen_capture::Refusal>,
    /// The track for the video, if the viewer wants any.
    track: Option<Mid>,
    video_offer: Vec<PayloadParams>,
    /// The track for the sound, if the viewer wants any.
    sound_track: Option<Mid>,
    audio: AudioRoute,
    #[cfg(target_os = "linux")]
    pipewire: Option<&'a super::pipewire::Devices>,
    /// What brings the viewer's voice.
    voice_track: Option<VoiceTrack>,
    bandwidth: Bitrate,
    rate: Rate,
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
    /// What the current capture sends, from its first picture onward.
    picture: Option<PictureFormat>,
    /// The displays that it can choose from, once it has asked for one.
    displays: Option<Displays>,
    /// What it can control, once that is known.
    control: Option<Control>,
    /// What the viewer can do with the clipboard, once that is known.
    clipboard: Option<ClipboardCapabilities>,
}

/// Older viewers need packets before they can report playback. Newer ones
/// claim the sound before the first packet, even when muted.
enum AudioRoute {
    Legacy(AudioSession),
    Standby,
    Active {
        until: Instant,
        session: AudioSession,
    },
}

#[derive(Default)]
struct AudioSession {
    sound: Option<(Pt, Sound)>,
    microphone: Option<Microphone>,
    #[cfg(target_os = "linux")]
    claim: Option<super::pipewire::Claim>,
}

impl AudioSession {
    fn renew(&self) -> Instant {
        let now = Instant::now();
        #[cfg(target_os = "linux")]
        if let Some(claim) = &self.claim {
            claim.renew(now);
        }
        now + SILENCE
    }
}

impl AudioRoute {
    fn session(&self) -> Option<&AudioSession> {
        match self {
            Self::Legacy(session) | Self::Active { session, .. } => Some(session),
            Self::Standby => None,
        }
    }

    fn microphone(&mut self) -> Option<&mut Microphone> {
        match self {
            Self::Legacy(session) | Self::Active { session, .. } => session.microphone.as_mut(),
            Self::Standby => None,
        }
    }

    fn set_played(&self, params: &Value) -> Result<Value, (i32, &'static str)> {
        let Self::Legacy(session) = self else {
            return Err(METHOD_NOT_FOUND);
        };
        let (_, sound) = session.sound.as_ref().ok_or(METHOD_NOT_FOUND)?;
        sound.set_played(params["played"].as_bool().ok_or(INVALID_PARAMS)?);
        Ok(Value::Null)
    }

    fn release(&mut self) {
        match self {
            Self::Legacy(session) => {
                if let Some((_, sound)) = &session.sound {
                    sound.set_played(false);
                }
            }
            Self::Active { .. } => *self = Self::Standby,
            Self::Standby => {}
        }
    }
}

/// The viewer starts its RTP clock when it gets our answer to the offer
/// and keeps it across all its recordings.
struct VoiceTrack {
    mid: Mid,
    offered: Instant,
    /// How far the microphone's clock has run ahead of ours, in samples.
    ahead: i64,
    first: i64,
}

impl VoiceTrack {
    fn new(mid: Mid) -> Self {
        Self {
            mid,
            offered: Instant::now(),
            ahead: 0,
            first: 0,
        }
    }

    fn elapsed_samples(&self, now: Instant) -> i64 {
        MediaTime::from(now - self.offered)
            .rebase(Frequency::FORTY_EIGHT_KHZ)
            .numer() as i64
    }

    fn start(&mut self, now: Instant) {
        // Count up to the call even if the last packets are still on their
        // way. The first new packet can carry a copy of the last old one.
        self.first = self.elapsed_samples(now) + self.ahead;
    }

    fn accepts(&mut self, position: u64, arrived: Instant) -> bool {
        // The 32-bit RTP clock wraps about once a day, even if the viewer
        // sends nothing. Only the difference fits in a signed 32-bit count.
        let elapsed = self.elapsed_samples(arrived);
        let offset = i64::from((position as u32).wrapping_sub(elapsed as u32) as i32);
        // Count past this sample for the next recording, even while off.
        // Keep this recording's cutoff fixed so NetEq can reorder packets.
        self.ahead = self.ahead.max(offset + 1);
        elapsed + offset >= self.first
    }
}

struct PictureFormat {
    codec: VideoCodec,
    payload: Pt,
    size: (usize, usize),
    reach: Reach,
    refresh_hz: u32,
    codec_limit: i32,
    display: Option<String>,
    choice: Option<u32>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "there is one viewer at a time, and so one of these"
)]
enum Phase<'a> {
    /// The viewer connects, until this deadline.
    Setup { until: Instant },
    /// It sees and controls the screen.
    Showing {
        /// None while the viewer has no track for it.
        video: Option<Video>,
        input: Input,
        /// None at the sign-in screen.
        desktop: Option<Shared<'a>>,
    },
}

/// What one viewer uses of the [`Desktop`].
struct Shared<'a> {
    workers: &'a Desktop,
    #[cfg(target_os = "linux")]
    _awake: super::awake::Awake,
    load: Load,
    power: Option<super::power::Power>,
    clipboard: Clipboard,
    files: Files,
    shells: Shells,
}

impl Shared<'_> {
    fn start_copy(&mut self, id: ChannelId) -> bool {
        if self.files.copy.is_some() {
            return false;
        }
        self.files.copy = self
            .workers
            .copies
            .as_ref()
            .and_then(|worker| copied::Copy::start(id, worker));
        self.files.copy.is_some()
    }
}

impl<'a> Phase<'a> {
    fn desktop(&self) -> Option<&Shared<'a>> {
        match self {
            Self::Showing { desktop, .. } => desktop.as_ref(),
            Self::Setup { .. } => None,
        }
    }

    fn desktop_mut(&mut self) -> Option<&mut Shared<'a>> {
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
struct VideoInputState<'a> {
    /// The viewer chooses this connection once it knows the picture size and
    /// the available controls.
    ready: bool,
    width: usize,
    height: usize,
    /// The refresh rate of the display, 0 for none, by the name that a KVM gives to
    /// the rate of its input.
    fps: u32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    guest_frame_stats: bool,
    source: &'static str,
    /// Why there is no picture now.
    error: Option<&'static str>,
    /// None until that is known. While there is no picture, false means that
    /// nothing that the viewer enters brings it back.
    guest_input: Option<Control>,
    /// Also signals support for consumer-key reports when the keyboard is available.
    guest_system: &'static str,
    guest_clipboard: Option<GuestClipboard>,
    guest_file: GuestFile,
    guest_sound_allowed: bool,
    guest_microphone_allowed: bool,
    /// Not the terminal of a KVM, which asks its viewer for no credit.
    guest_credit_terminal: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    guest_power: Option<super::power::Controls>,
    /// Empty for a viewer that has not asked for one.
    guest_displays: Vec<Offered<'a>>,
    /// At the sign-in screen there is only the picture and the input.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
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
    send: bool,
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
        let audio = threads.audio_direction(Direction::SendRecv);
        Self {
            connection,
            seat,
            door,
            datagram: vec![0; DATAGRAM].into(),
            #[cfg(target_os = "linux")]
            burst: super::burst::Burst::default(),
            threads,
            rtc: peer(audio != Direction::Inactive, now),
            answer: String::new(),
            phase: Phase::Setup { until: now + SETUP },
            #[cfg(target_os = "macos")]
            refusal: Arc::default(),
            track: None,
            video_offer: Vec::new(),
            sound_track: None,
            audio: AudioRoute::Legacy(AudioSession::default()),
            #[cfg(target_os = "linux")]
            pipewire: None,
            voice_track: None,
            bandwidth: FIRST_ESTIMATE,
            rate: Rate::new(now),
            keyframe: false,
            calls: None,
            hid: None,
            pointer: None,
            outgoing: VecDeque::new(),
            heard: None,
            dark: None,
            picture: None,
            displays: None,
            control: None,
            clipboard: None,
        }
    }

    /// Makes the answer to its offer, which says all that the viewer wants.
    fn accept(&mut self, offer: Offer) -> Result<(), Box<dyn Error>> {
        // The signed offer tells us before any capture starts. Older
        // services ignore the extra SDP attribute.
        if offer.sdp().lines().any(|line| line == "a=x-guest-audio") {
            self.audio = AudioRoute::Standby;
        }
        let wanted = self
            .threads
            .limit_audio(SdpOffer::from_sdp_string(offer.sdp())?);
        let video_offers: Vec<_> = wanted
            .media_lines
            .iter()
            .filter(|line| line.typ.is_media() && MediaKind::from(line.typ.clone()).is_video())
            .map(|line| (line.mid(), line.rtp_params()))
            .collect();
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
                self.voice_track = Some(VoiceTrack::new(line.mid()));
            }
        }
        self.video_offer = video_offers
            .into_iter()
            .find_map(|(mid, formats)| (Some(mid) == self.track).then_some(formats))
            .unwrap_or_default();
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
            let mut due = self.drain()?;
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
            if let Phase::Setup { until } = self.phase {
                if Instant::now() >= until {
                    return Err(self.setup_timeout().into());
                }
                due = due.min(until);
            }
            self.order_picture();
            let mut wait = due.saturating_duration_since(Instant::now());
            wait = wait.min(self.shells_due_in()).min(self.silence_due_in());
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
            self.watch_silence();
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

    // macOS lets the viewer in over TCP but may ask for Local Network
    // access only when we send the first UDP packet (Apple TN3179).
    fn setup_timeout(&self) -> &'static str {
        if cfg!(target_os = "macos") && self.door.place.is_local_network() {
            "connection timed out. On macOS 15 or later, check IP-KVM OS Services in \
             Privacy & Security > Local Network"
        } else {
            "it did not connect in time"
        }
    }

    /// Passes on what the threads have for the viewer.
    fn pass_on(&mut self) -> Result<(), Box<dyn Error>> {
        #[cfg(target_os = "macos")]
        if let Some(reason) = self.refusal.reason() {
            return Err(reason.into());
        }
        self.send_sound()?;
        self.send_pictures()?;
        self.serve_input()?;
        self.serve_clipboard();
        if let Some(Shared {
            power: Some(power), ..
        }) = self.phase.desktop_mut()
        {
            if let Some((id, accepted)) = power.reply() {
                let result = accepted
                    .then_some(Value::Null)
                    .ok_or((-32000, "The computer could not confirm the power request"));
                self.tell(&answer(&id, result));
            }
        }
        self.serve_files();
        self.serve_shells();
        self.serve_microphone();
        self.serve_pointer();
        self.serve_load();
        self.serve_displays();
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
                        #[cfg(target_os = "linux")]
                        {
                            // The pacer leaves one microsecond between packets
                            // of a burst. Let it elapse before asking for more.
                            if now < end && self.burst.waits_for_more(&self.rtc) {
                                continue;
                            }
                            self.burst.send(&self.door.udp);
                        }
                        return Ok(due);
                    }
                    self.rtc.handle_input(str0m::Input::Timeout(now))?;
                }
                #[cfg(target_os = "linux")]
                str0m::Output::Transmit(packet) if self.door.udp_segment => {
                    self.burst.add(packet, &self.door.udp);
                }
                str0m::Output::Transmit(packet) => super::send_one(&packet, &self.door.udp),
                str0m::Output::Event(event) => {
                    // Observing packets must leave a pending UDP burst intact.
                    #[cfg(target_os = "linux")]
                    if !matches!(
                        event,
                        Event::RawPacket(_) | Event::PeerStats(_) | Event::MediaEgressStats(_)
                    ) {
                        self.burst.send(&self.door.udp);
                    }
                    self.on_event(event)?;
                }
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
            Event::KeyframeRequest(request) => {
                self.keyframe = true;
                if Some(request.mid) == self.track {
                    self.rate.network_pressure(Instant::now());
                }
            }
            Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => {
                self.bandwidth = estimate;
            }
            Event::PeerStats(stats) => {
                if let Some(estimate) = stats.bwe_tx {
                    self.rate
                        .estimate(estimate.as_f64(), FIRST_ESTIMATE.as_f64());
                }
            }
            Event::RawPacket(packet) if matches!(*packet, RawPacket::RtcpRx(Rtcp::Twcc(_))) => {
                if let Some(arrived) = self.heard {
                    self.rate.feedback(arrived);
                }
            }
            Event::MediaEgressStats(stats) if Some(stats.mid) == self.track => {
                self.rate.egress(
                    stats.nacks,
                    stats.loss.is_some_and(|loss| loss > 0.0),
                    stats.timestamp,
                );
            }
            Event::ChannelOpen(id, label) => self.open_channel(id, &label),
            Event::ChannelClose(id) => self.close_channel(id),
            Event::ChannelData(data) => self.on_message(data)?,
            _ => {}
        }
        Ok(())
    }

    fn open_channel(&mut self, id: ChannelId, label: &str) {
        match label {
            "rpc" => {
                self.audio.release();
                self.rate.withdraw(Instant::now());
                self.calls = Some(id);
                self.report_state();
            }
            "hidrpc" => self.hid = Some(id),
            copied::LABEL => {
                if !self
                    .phase
                    .desktop_mut()
                    .is_some_and(|shared| shared.start_copy(id))
                {
                    self.outgoing.push_back(Outgoing::Close(id));
                }
            }
            _ => {
                if let Some(Shared { files, shells, .. }) = self.phase.desktop_mut() {
                    files.channel_opened(id, label);
                    shells.channel_opened(id, label);
                }
            }
        }
    }

    fn close_channel(&mut self, id: ChannelId) {
        if self.calls == Some(id) {
            self.calls = None;
            self.rate.withdraw(Instant::now());
            self.audio.release();
        } else if self.hid == Some(id) {
            self.hid = None;
            self.release_input();
        } else if let Some(Shared { files, shells, .. }) = self.phase.desktop_mut() {
            files.channel_closed(id);
            shells.channel_closed(id);
        }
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

    fn share(&mut self, desktop: &'a Desktop) -> Result<Shared<'a>, Box<dyn Error>> {
        let (clipboard, session) = Clipboard::new();
        desktop.clipboards.send(session)?;
        let (files, session) = Files::new();
        desktop.files.send(session)?;
        let audio = &desktop.audio;
        #[cfg(target_os = "linux")]
        {
            self.pipewire = audio.devices.as_ref().filter(|_| super::pipewire::loaded());
        }
        if matches!(self.audio, AudioRoute::Legacy(_)) {
            self.audio = AudioRoute::Legacy(self.start_audio(audio));
        }
        Ok(Shared {
            workers: desktop,
            clipboard,
            files,
            shells: Shells::new(desktop.terminal, self.threads.waker.clone()),
            load: Load::default(),
            power: desktop
                .terminal
                .then(|| super::power::Power::new(self.door.place.wake_address())),
            #[cfg(target_os = "linux")]
            _awake: super::awake::Awake::new(&desktop.awake),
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
        let (pictures, stream) = Video::new(
            codecs,
            #[cfg(target_os = "macos")]
            self.refusal.clone(),
        );
        self.threads.streams.send(stream)?;
        Ok(Some(pictures))
    }

    fn start_audio(&mut self, audio: &Audio) -> AudioSession {
        let payload = self.payload(self.sound_track, Codec::Opus);
        #[cfg(target_os = "linux")]
        {
            let hear = audio.sounds.is_ok() && payload.is_some();
            // A listener still owns the microphone while muted.
            let speak = audio.microphones.is_some() && (hear || self.voice_track.is_some());
            if let Some(devices) = self.pipewire.filter(|_| hear || speak) {
                let (claim, sound, microphone) = devices.open(hear, speak);
                return AudioSession {
                    sound: payload.zip(sound),
                    microphone,
                    claim,
                };
            }
        }
        let sound = payload
            .zip(audio.sounds.as_ref().ok())
            .and_then(|(payload, sounds)| {
                let (packets, session) = Sound::new(
                    #[cfg(target_os = "macos")]
                    self.refusal.clone(),
                );
                packets.set_played(matches!(self.audio, AudioRoute::Standby));
                sounds.sessions.send(session).ok()?;
                Some((payload, packets))
            });
        AudioSession {
            sound,
            microphone: audio.microphones.as_ref().and_then(Microphones::open),
            #[cfg(target_os = "linux")]
            claim: None,
        }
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
            if let Some(data) = self.rpc(&message.data) {
                let answer = ChannelData { data, ..message };
                self.outgoing.push_back(Outgoing::Message(answer));
            }
        } else if self.hid != Some(message.id) {
            if let Some(Shared { files, shells, .. }) = self.phase.desktop_mut() {
                if let Some(copy) = files
                    .copy
                    .as_ref()
                    .filter(|copy| copy.channel == message.id)
                {
                    if !copy.receive(&message) {
                        files.copy = None;
                        self.outgoing.push_back(Outgoing::Close(message.id));
                    }
                    return Ok(());
                }
                files.receive(&message);
                shells.receive(&message);
            }
        } else if message.data.first() == HID_HANDSHAKE.first() {
            let data = HID_HANDSHAKE.to_vec();
            let answer = ChannelData { data, ..message };
            self.outgoing.push_back(Outgoing::Message(answer));
        } else if let Phase::Showing { input, .. } = &self.phase {
            // On a Mac the event would go to another user's desktop.
            if cfg!(target_os = "macos") && !self.takes_input() {
                input.observe_buttons(&message.data);
            } else {
                input.enter(message.data);
            }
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

    /// A packet that wakes us after the deadline cannot renew what the
    /// viewer held before the interruption.
    fn watch_silence(&mut self) {
        let now = Instant::now();
        if self.heard.is_some_and(|last| now >= last + SILENCE) {
            self.heard = None;
            self.release_input();
            if matches!(self.audio, AudioRoute::Legacy(_)) {
                self.audio.release();
            }
        }
        if matches!(self.audio, AudioRoute::Active { until, .. } if now >= until) {
            self.audio.release();
            self.notify("guestAudioExpired", &json!({}));
        }
    }

    fn silence_due_in(&self) -> Duration {
        let now = Instant::now();
        let due = self.heard.unwrap_or(now) + SILENCE;
        match self.audio {
            AudioRoute::Active { until, .. } => due.min(until),
            _ => due,
        }
        .saturating_duration_since(now)
    }

    fn set_audio(&mut self, audio: &Audio, params: &Value) -> Result<Value, (i32, &'static str)> {
        if matches!(self.audio, AudioRoute::Legacy(_)) {
            return Err(METHOD_NOT_FOUND);
        }
        let active = params["active"].as_bool().ok_or(INVALID_PARAMS)?;
        self.watch_silence();
        if active {
            match &mut self.audio {
                AudioRoute::Active { until, session } => *until = session.renew(),
                _ => {
                    let session = self.start_audio(audio);
                    self.audio = AudioRoute::Active {
                        until: session.renew(),
                        session,
                    };
                }
            }
        } else {
            self.audio.release();
        }
        let session = self.audio.session();
        Ok(json!({
            "sound": session.is_some_and(|session| session.sound.is_some()),
            "microphone": session.is_some_and(|session| session.microphone.is_some()),
        }))
    }

    fn release_input(&self) {
        if let Phase::Showing { input, .. } = &self.phase {
            input.release_all();
        }
    }

    fn microphone_state(&self, audio: &Audio) -> Result<Value, (i32, &'static str)> {
        let Some(microphones) = &audio.microphones else {
            return Ok(json!({"enabled": false}));
        };
        if matches!(&self.audio, AudioRoute::Legacy(session) if session.microphone.is_none()) {
            return Err(METHOD_NOT_FOUND);
        }
        #[cfg(target_os = "linux")]
        if match self.audio.session() {
            Some(session) => session.claim.is_some() && session.microphone.is_some(),
            None => self.pipewire.is_some(),
        } {
            return Ok(json!({"enabled": true}));
        }
        match (microphones.missing)() {
            None => Ok(json!({"enabled": true})),
            Some(remedy) => Err((NO_MICROPHONE, remedy)),
        }
    }

    fn set_microphone(&mut self, params: &Value, id: &Value) -> Result<(), (i32, &'static str)> {
        let microphone = self.audio.microphone().ok_or(METHOD_NOT_FOUND)?;
        let on = params["enabled"].as_bool().ok_or(INVALID_PARAMS)?;
        if on {
            let track = self
                .voice_track
                .as_mut()
                .ok_or((NO_MICROPHONE, "The viewer has no line for its voice"))?;
            track.start(Instant::now());
        }
        microphone.turn(on, params["notifyEnded"] == true, id.clone());
        Ok(())
    }

    /// Answers a JSON-RPC call, as a KVM does. None for a message that is no
    /// call, and for one that another thread answers later.
    fn rpc(&mut self, call: &[u8]) -> Option<Vec<u8>> {
        let call: Value = serde_json::from_slice(call).ok()?;
        let method = call["method"].as_str()?;
        let params = &call["params"];
        if method == "guestFrameStats" && call.get("id").is_none() {
            if let Ok(report) = frame_rate::Report::deserialize(params) {
                self.rate.report(report, Instant::now());
            }
            return None;
        }
        self.answer(method, call.get("id")?, params)
    }

    fn answer(&mut self, method: &str, id: &Value, params: &Value) -> Option<Vec<u8>> {
        let result = match (method, self.phase.desktop_mut()) {
            ("getVideoState", _) => Ok(json!(self.video_state())),
            // A KVM is also a sound card of the computer it is plugged into,
            // which the viewer must not play on. This service is not.
            ("getUsbConfig", _) => Ok(Value::Null),
            ("getAudioConfig", _) => Ok(self.audio_config()),
            ("getMicrophoneState", Some(shared)) => {
                let audio = &shared.workers.audio;
                self.microphone_state(audio)
            }
            ("guestMicrophoneSet", _) => match self.set_microphone(params, id) {
                Ok(()) => return None,
                Err(error) => Err(error),
            },
            ("guestPointerSet", _) => self.set_pointer(params),
            ("guestAudioSet", Some(shared)) => {
                let audio = &shared.workers.audio;
                self.set_audio(audio, params)
            }
            ("guestSoundSet", Some(_)) => self.audio.set_played(params),
            ("guestNumbers", Some(Shared { load, .. })) => {
                match load.request(id.clone(), &self.threads.waker) {
                    Ok(()) => return None,
                    Err(_) => Err(NO_LOAD),
                }
            }
            ("guestDisplaySet", _) => self.set_display(params),
            ("guestClipboardGet", Some(Shared { clipboard, .. })) => {
                clipboard.get(id.clone());
                return None;
            }
            ("guestClipboardSet", Some(Shared { clipboard, .. })) => {
                if let Some(text) = params["text"].as_str() {
                    clipboard.set(id.clone(), text.to_owned());
                    return None;
                }
                Err(INVALID_PARAMS)
            }
            (
                "guestPower",
                Some(Shared {
                    power: Some(power), ..
                }),
            ) => match power.request(id, params, &self.threads.waker) {
                Ok(()) => return None,
                Err(error) => Err(error),
            },
            ("guestFileDrop", Some(Shared { files, .. })) => {
                files.announce(params).ok_or(INVALID_PARAMS)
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
            let height = self.picture.as_ref().map_or(0, |picture| picture.size.1);
            self.pointer = drawn.then(|| Pointer::open(pointers, height)).flatten();
        }
        Ok(Value::Null)
    }

    fn takes_input(&self) -> bool {
        self.dark.is_none_or(|dark| dark.takes_input)
    }

    fn audio_config(&self) -> Value {
        let enabled = self.threads.desktop.as_ref().is_some_and(|desktop| {
            let audio = &desktop.audio;
            audio.sounds.as_ref().is_ok_and(|worker| {
                #[cfg(target_os = "linux")]
                if match self.audio.session() {
                    Some(session) => session.claim.is_some(),
                    None => self.pipewire.is_some(),
                } {
                    return true;
                }
                (worker.is_available)()
            })
        });
        json!({"enabled": enabled})
    }

    /// Acknowledges the request. Only the picture itself confirms the switch.
    fn set_display(&mut self, params: &Value) -> Result<Value, (i32, &'static str)> {
        let desktop = self.threads.desktop.as_ref().ok_or(METHOD_NOT_FOUND)?;
        let Phase::Showing {
            video: Some(video), ..
        } = &self.phase
        else {
            return Err(METHOD_NOT_FOUND);
        };
        let id = Option::<String>::deserialize(params.get("id").ok_or(INVALID_PARAMS)?)
            .map_err(|_| INVALID_PARAMS)?;
        let number = params["choice"]
            .as_u64()
            .filter(|&n| n < 1 << 30 && (n != 0 || id.is_none()))
            .ok_or(INVALID_PARAMS)? as u32;
        if self.displays.is_none() {
            self.displays = Displays::open(&desktop.displays);
        }
        let displays = self.displays.as_mut().ok_or(METHOD_NOT_FOUND)?;
        if displays.want(number, id) {
            displays.apply(video);
            self.rate.capture(Instant::now());
            self.report_state();
        }
        Ok(json!(true))
    }

    fn video_state(&self) -> VideoInputState<'_> {
        let picture = self.picture.as_ref();
        let (width, height) = picture.map(|picture| picture.size).unwrap_or_default();
        let shown = picture.and_then(|picture| picture.display.as_deref());
        let desktop = self.phase.desktop();
        let clipboard = self.clipboard.map(|allowed| {
            let ClipboardCapabilities { read, write, .. } = allowed;
            GuestClipboard { read, write }
        });
        let audio = desktop.map(|shared| &shared.workers.audio);
        let before_sign_in = self.threads.desktop.is_none();
        let no_clipboard = before_sign_in.then_some(GuestClipboard {
            read: false,
            write: false,
        });
        VideoInputState {
            ready: picture.is_some() && self.control.is_some(),
            width,
            height,
            fps: picture.map_or(0, |picture| picture.refresh_hz),
            guest_frame_stats: picture.is_some() && self.rate.supported(),
            source: "guest",
            error: self.dark.map(|dark| dark.reason),
            guest_input: if self.takes_input() {
                self.control
            } else {
                Some(Control::NONE)
            },
            guest_system: std::env::consts::OS,
            guest_clipboard: clipboard.or(no_clipboard),
            guest_file: GuestFile {
                receive: desktop.is_some(),
                send: desktop.is_some_and(|shared| shared.workers.copies.is_some()),
            },
            guest_sound_allowed: audio.is_some_and(|a| !matches!(a.sounds, Err(NoSound::Denied))),
            guest_microphone_allowed: audio.is_some_and(|a| a.microphones.is_some()),
            guest_credit_terminal: desktop.is_some_and(|all| all.shells.are_allowed()),
            before_sign_in,
            guest_power: desktop.and_then(|all| all.power.as_ref().map(|power| power.controls)),
            guest_displays: self
                .displays
                .as_ref()
                .map_or_else(Vec::new, |displays| displays.offered(shown)),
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

    fn serve_displays(&mut self) {
        let Phase::Showing {
            video: Some(video), ..
        } = &self.phase
        else {
            return;
        };
        let Some(displays) = &mut self.displays else {
            return;
        };
        if displays.next(video) {
            self.report_state();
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
            if let Some(copy) = &files.copy {
                if self.outgoing.is_empty() && queued(&mut self.rtc, copy.channel) < 64 * 1024 {
                    self.outgoing
                        .extend(std::iter::from_fn(|| copy.next()).take(2));
                }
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
        while let Some(news) = self.audio.microphone().and_then(Microphone::news) {
            match news {
                News::Answer { call, result } => {
                    let result = match &result {
                        Ok(()) => Ok(Value::Null),
                        Err(reason) => Err((NO_MICROPHONE, reason.as_str())),
                    };
                    self.tell(&answer(&call, result));
                }
                News::Ended { reason, .. } => {
                    self.notify("guestMicrophoneEnded", &json!({"reason": reason}));
                }
            }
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

    fn serve_load(&mut self) {
        let Some(Shared { load, .. }) = self.phase.desktop_mut() else {
            return;
        };
        if let Some((id, share)) = load.next() {
            self.tell(&answer(&id, Ok(json!({"load": share}))));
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
            #[cfg(target_os = "linux")]
            if let AudioRoute::Legacy(session) = &self.audio {
                if let Some(claim) = &session.claim {
                    claim.renew(now);
                }
            }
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
    fn play_voice(&mut self, voice: MediaData) {
        let Some(track) = &mut self.voice_track else {
            return;
        };
        if track.mid != voice.mid || voice.params.spec().codec != Codec::Opus {
            return;
        }
        let position = voice.time.rebase(Frequency::FORTY_EIGHT_KHZ).numer();
        if !track.accepts(position, voice.network_time) {
            return;
        }
        if let Some(microphone) = self.audio.microphone() {
            microphone.play(microphone::Packet {
                number: **voice.seq_range.start(),
                position,
                data: voice.data,
            });
        }
    }

    fn send_sound(&mut self) -> Result<(), Box<dyn Error>> {
        let speakers = match &self.audio {
            AudioRoute::Active { session, .. } => session
                .sound
                .as_ref()
                .and_then(|(_, sound)| sound.speakers()),
            _ => None,
        };
        if let Some(playing) = speakers {
            self.notify("guestSpeakers", &json!({"playing": playing}));
        }
        while let Some((payload, sound)) =
            self.audio.session().and_then(|audio| audio.sound.as_ref())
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
                Some(Output::Refused(number)) => {
                    self.displays.iter_mut().for_each(|list| list.fail(number));
                    self.report_state();
                }
                Some(Output::Dark(dark)) => {
                    self.displays.iter().for_each(Displays::look);
                    input.show_nothing();
                    #[cfg(target_os = "macos")]
                    if !dark.takes_input {
                        input.release_all();
                    }
                    self.dark = Some(dark);
                    self.picture = None;
                    self.rate.capture(Instant::now());
                    self.report_state();
                }
                Some(Output::Pictures {
                    began,
                    refresh_hz,
                    fps,
                    fps_limit,
                    pictures,
                }) => {
                    if let Some(shown) = began {
                        self.displays.iter().for_each(Displays::look);
                        input.show(shown.source.clone());
                        let reach = input.reach();
                        self.begin_capture(shown, reach, refresh_hz, fps_limit)?;
                    } else if let Some(format) = &mut self.picture {
                        let supported = self.rate.supported();
                        self.rate.limit(refresh_hz, fps_limit, format.codec_limit);
                        if format.refresh_hz != refresh_hz || supported != self.rate.supported() {
                            format.refresh_hz = refresh_hz;
                            self.report_state();
                        }
                    }
                    for picture in pictures {
                        self.send_picture(picture, fps)?;
                    }
                }
            }
            self.drain()?;
        }
        Ok(())
    }

    fn begin_capture(
        &mut self,
        shown: Began,
        reach: Reach,
        refresh_hz: u32,
        fps_limit: i32,
    ) -> Result<(), Box<dyn Error>> {
        self.rate.capture(Instant::now());
        let size = (shown.width, shown.height);
        let codec = match shown.codec {
            VideoCodec::H264 => Codec::H264,
            VideoCodec::H265 => Codec::H265,
        };
        let writer = self
            .track
            .and_then(|track| self.rtc.writer(track))
            .ok_or(NO_VIDEO)?;
        let params = writer
            .payload_params()
            .find(|params| params.spec().codec == codec)
            .ok_or(NO_VIDEO)?;
        let codec_limit = frame_rate::codec_limit(params, &self.video_offer, size);
        self.rate.limit(refresh_hz, fps_limit, codec_limit);
        self.picture = Some(PictureFormat {
            reach,
            codec: shown.codec,
            payload: params.pt(),
            size,
            codec_limit,
            refresh_hz,
            display: shown.display,
            choice: shown.choice,
        });
        self.dark = None;
        if let Some(pointer) = &self.pointer {
            pointer.set_height(shown.height);
        }
        self.report_state();
        Ok(())
    }

    fn send_picture(&mut self, picture: Picture, fps: i32) -> Result<(), Box<dyn Error>> {
        let time = MediaTime::from_micros(picture.captured_us);
        let writer = self.track.and_then(|track| self.rtc.writer(track));
        let (writer, format) = writer.zip(self.picture.as_ref()).ok_or(NO_VIDEO)?;
        let marked = message::mark(
            format.codec,
            &picture.data,
            format.reach,
            picture.shown_us,
            format.choice,
            picture.pointer,
        );
        let bytes = picture.data.len();
        let now = Instant::now();
        writer.write(format.payload, now, time, marked.unwrap_or(picture.data))?;
        if self.rate.supported() {
            let age = Duration::from_micros(
                crate::video::clock::now_us().saturating_sub(picture.captured_us),
            );
            if let Some(captured) = now.checked_sub(age) {
                let rtp = time.rebase(Frequency::NINETY_KHZ).numer() as u32;
                self.rate.sent(now, captured, rtp, fps, picture.work, bytes);
            }
        }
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
        let fps = self.rate.order(Instant::now(), leaves_in);
        if let Some(fps) = fps.filter(|_| leaves_in <= MOST_QUEUED.as_secs_f64()) {
            video.order(Order {
                fps,
                kbps: encoder_kbps(self.bandwidth),
                keyframe: std::mem::take(&mut self.keyframe),
                pointer: self.pointer.is_none(),
            });
        }
    }
}

/// The service's end of the WebRTC connection, with Opus for either direction.
fn peer(audio: bool, now: Instant) -> Rtc {
    let mut config = Rtc::builder()
        .set_ice_lite(true)
        // The cheapest to encrypt on a computer first, so a viewer that wants the
        // stronger one offers it alone. The channels have a cipher of their own,
        // for which the order of the viewer counts.
        .set_srtp_profiles(&[SrtpProfile::AEAD_AES_128_GCM, SrtpProfile::AEAD_AES_256_GCM])
        .clear_codecs()
        .enable_h265(true)
        .set_rtcp_report_interval_video(REPORT_INTERVAL)
        .set_stats_interval(Some(frame_rate::TICK))
        .enable_raw_packets(true)
        // Each packet of sound repeats the one before, so that a loss is made
        // good 10 ms later instead of heard.
        .enable_opus(audio, true)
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
    use std::net::{Ipv4Addr, SocketAddr};
    use str0m::change::SdpAnswer;
    #[cfg(target_os = "linux")]
    use {
        crate::{direct::video::FPS, video::openh264::OpenH264},
        yuv::{YuvChromaSubsampling, YuvPlanarImageMut},
    };

    fn exchange(sender: &mut Rtc, receiver: &mut Rtc, now: Instant) -> Vec<Event> {
        sender.handle_input(str0m::Input::Timeout(now)).unwrap();
        let mut events = Vec::new();
        loop {
            match sender.poll_output().unwrap() {
                str0m::Output::Timeout(_) => return events,
                str0m::Output::Event(event) => events.push(event),
                str0m::Output::Transmit(packet) => {
                    let received = Receive::new(
                        packet.proto,
                        packet.source,
                        packet.destination,
                        &packet.contents,
                    )
                    .unwrap();
                    receiver
                        .handle_input(str0m::Input::Receive(now, received))
                        .unwrap();
                }
            }
        }
    }

    fn video_peers(now: Instant) -> (Rtc, Rtc, Mid, ChannelId, Pt) {
        let mut viewer = Rtc::builder().clear_codecs().enable_h265(false);
        viewer
            .codec_config()
            .add_h264(Pt::from(114), Some(Pt::from(115)), true, H264_HIGH);
        let mut viewer = viewer.build(now);
        let mut service = peer(false, now);
        for (peer, port) in [(&mut viewer, 1000), (&mut service, 1001)] {
            let at = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            peer.add_local_candidate(Candidate::host(at, Protocol::Udp).unwrap());
        }
        let mut want = viewer.sdp_api();
        let track = want.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let rpc = want.add_channel("rpc".into());
        let (offer, pending) = want.apply().unwrap();
        let video_offer = offer.media_lines[0].rtp_params();
        let answer = service.sdp_api().accept_offer(offer).unwrap();
        viewer.sdp_api().accept_answer(pending, answer).unwrap();
        let writer = service.writer(track).unwrap();
        let codec = writer.payload_params().next().unwrap();
        assert_eq!(
            frame_rate::codec_limit(codec, &video_offer, (3840, 2160)),
            64
        );
        let payload = codec.pt();
        (service, viewer, track, rpc, payload)
    }

    fn send_report(viewer: &mut Rtc, rpc: ChannelId, submitted: &[u32]) {
        let report = json!({"jsonrpc": "2.0", "method": "guestFrameStats", "params": {
            "hz": 120, "firstRtp": submitted[0], "lastRtp": submitted.last().unwrap(),
            "frames": submitted.len(), "workUs": 2_000 * submitted.len(), "misses": 0
        }});
        viewer
            .channel(rpc)
            .unwrap()
            .write(false, &serde_json::to_vec(&report).unwrap())
            .unwrap();
    }

    #[test]
    fn submitted_rtp_times_and_twcc_drive_orders_over_a_virtual_connection() {
        let start = Instant::now();
        let (mut service, mut viewer, track, rpc, payload) = video_peers(start);
        let mut rate = Rate::new(start);
        rate.limit(144, 144, 144);
        rate.estimate(20_000_000.0, FIRST_ESTIMATE.as_f64());
        let mut submitted = Vec::new();
        let mut next = None;
        let mut fastest = 0;
        for ms in 0_u64..4_000 {
            let now = start + Duration::from_millis(ms);
            for event in exchange(&mut viewer, &mut service, now) {
                if let Event::MediaData(media) = event {
                    submitted.push(media.time.rebase(Frequency::NINETY_KHZ).numer() as u32);
                }
            }
            for event in exchange(&mut service, &mut viewer, now) {
                match event {
                    Event::ChannelOpen(_, label) if label == "rpc" => next = Some(now),
                    Event::ChannelData(message) => {
                        let rpc: Value = serde_json::from_slice(&message.data).unwrap();
                        assert_eq!(rpc["method"], "guestFrameStats");
                        rate.report(
                            frame_rate::Report::deserialize(&rpc["params"]).unwrap(),
                            now,
                        );
                    }
                    Event::RawPacket(packet)
                        if matches!(*packet, RawPacket::RtcpRx(Rtcp::Twcc(_))) =>
                    {
                        rate.feedback(now);
                    }
                    _ => {}
                }
            }
            if ms.is_multiple_of(100) && !submitted.is_empty() {
                send_report(&mut viewer, rpc, &submitted);
                submitted.clear();
            }
            if let Some(at) = next.filter(|&at| now >= at) {
                let fps = rate.order(now, 0.0).unwrap();
                fastest = fastest.max(fps);
                let time = MediaTime::from_micros(47_721_700_000 + ms * 1_000);
                let unit = vec![0, 0, 0, 1, 0x65, 0x88];
                service
                    .writer(track)
                    .unwrap()
                    .write(payload, now, time, unit.clone())
                    .unwrap();
                rate.sent(
                    now,
                    now,
                    time.rebase(Frequency::NINETY_KHZ).numer() as u32,
                    fps,
                    Some(Duration::from_millis(2)),
                    unit.len(),
                );
                next = Some(at + Duration::from_secs(1) / fps as u32);
            }
        }
        assert!(fastest > 60, "{fastest}");
    }

    #[test]
    fn restarting_the_microphone_leaves_the_previous_recording_behind() {
        let mut track = VoiceTrack::new(Mid::new());
        let restart = track.offered + Duration::from_secs(1);
        let before = restart - Duration::from_millis(10);
        let after = restart + Duration::from_millis(40);
        track.start(track.offered);
        assert!(track.accepts(46_080, before));

        // One packet arrives while the microphone is off. Its successor
        // arrives only after it comes back on, ahead of the new voice.
        assert!(track.accepts(46_560, before));
        track.start(restart);
        assert!(!track.accepts(47_040, after));
        assert!(track.accepts(48_960, after));
        assert!(!track.accepts(46_560, after));
        assert!(track.accepts(48_480, after));
    }

    #[test]
    fn a_fast_microphone_can_wrap_its_timestamp_before_the_restart() {
        let mut track = VoiceTrack::new(Mid::new());
        let last = u64::from(u32::MAX) + 1;
        let before = track.offered + Duration::from_secs(last / 48_000);
        let restart = before + Duration::from_millis(20);
        assert!(track.accepts(last, before));
        track.start(restart);
        assert!(!track.accepts(last, restart));
        assert!(!track.accepts(last + 480, restart));
        assert!(track.accepts(1_440, restart));
    }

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
            let video_offer = offer.media_lines[0].rtp_params();
            let mut service = peer(false, now);
            service.sdp_api().accept_offer(offer).unwrap();
            let writer = service.writer(track).unwrap();
            let formats = writer.payload_params();
            formats
                .map(|format| {
                    let cap = frame_rate::codec_limit(format, &video_offer, (1920, 1080));
                    (*format.pt(), format.spec().format.profile_level_id, cap)
                })
                .collect()
        };
        let (baseline, high_at_a_lower_level) = (0x42_e01f, 0x64_001f);
        assert_eq!(agreed(&[(true, baseline), (false, H264_HIGH)]), []);
        let mut offered = vec![(true, baseline), (true, high_at_a_lower_level)];
        assert_eq!(agreed(&offered), [(101, Some(H264_HIGH), 60)]);
        offered.push((true, H264_HIGH));
        assert_eq!(agreed(&offered), [(102, Some(H264_HIGH), 144)]);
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
    fn denied_audio_never_starts_a_worker() {
        let mut settings = Settings::default();
        let microphone = || panic!("started the microphone");
        let denied = Audio::new(&settings, || panic!("asked for sound"), microphone);
        assert!(matches!(denied.sounds, Err(NoSound::Denied)));
        assert!(denied.microphones.is_none());

        // An older system that cannot capture sound still allows it.
        settings.allow_sound = true;
        let older = Audio::new(&settings, || None, microphone);
        assert!(matches!(older.sounds, Err(NoSound::Unsupported)));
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
