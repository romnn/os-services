//! The thread that captures and encodes the screen, for one viewer after the
//! other. It owns the capture and its encoder, whose setup can take seconds,
//! so the network thread never waits for it. A picture is taken only when
//! the network orders it.

#[cfg(not(target_os = "linux"))]
mod encoder;
#[cfg(any(target_os = "macos", test))]
mod feed;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

use super::Stage;
use crate::protocol::VideoCodec;
use crate::video::display::Display;
use crate::video::FIRST_FRAME_TIMEOUT;
use mio::Waker;
pub use platform::Source;
use std::{
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// The pictures of a second. The capture takes no more than the display
/// shows.
pub const FPS: i32 = 60;
/// How long to wait before the display is opened again after an open that gave
/// no picture: while none has one, or when it changed meanwhile.
const REOPEN_DELAY: Duration = Duration::from_millis(100);

/// The frame rate of an [`Order`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameRate {
    /// Keep the baseline 60 fps path unchanged.
    Baseline,
    /// Adapt at this target rate (at least [`FPS`]) while viewer reports are
    /// active.
    Adapted(i32),
}

impl FrameRate {
    pub fn fps(self) -> i32 {
        match self {
            Self::Baseline => FPS,
            Self::Adapted(fps) => fps,
        }
    }
}

/// The network's order for the next picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Order {
    pub fps: FrameRate,
    pub kbps: i32,
    pub keyframe: bool,
    /// Whether the picture has the pointer in it, where the capture can leave that
    /// out.
    pub pointer: bool,
}

/// Why no display shows a picture for now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dark {
    /// What the viewer reads in place of the picture.
    pub reason: &'static str,
    /// Whether what the viewer enters can bring the picture back, as a key does
    /// that wakes the display. False also where an X server still takes it, for a
    /// desktop that nobody sees while another user has the screen.
    pub takes_input: bool,
}

/// What the thread hands to the network.
pub enum Output {
    /// There is no picture, until a capture begins.
    Dark(Dark),
    /// The answer to an order, even while the screen is still and there is no
    /// new picture.
    Pictures {
        /// Only the first picture of a capture announces its display.
        began: Option<Began>,
        /// The latest rate of that display, as in `Capture::refresh_hz`.
        refresh_hz: u32,
        fps: i32,
        fps_limit: i32,
        pictures: Vec<Picture>,
    },
    /// The display requested by this choice could not be captured.
    Refused(u32),
}

/// What the pictures of a capture are.
pub struct Began {
    pub codec: VideoCodec,
    pub width: usize,
    pub height: usize,
    pub source: Source,
    /// The monitor ID that the viewer can save.
    pub display: Option<String>,
    pub choice: Option<u32>,
}

/// One encoded picture.
pub struct Picture {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub captured_us: u64,
    /// Capture and encode work for a new picture, excluding waits for refresh.
    pub work: Option<Duration>,
    /// Whether this capture included the pointer, even if it was hidden.
    pub pointer: bool,
    /// When the screen showed it, on the clock of `video::clock`: as the system
    /// tells where it hands pictures over, and otherwise when the capture began to
    /// read the screen. None for a picture that the system leaves out.
    pub shown_us: Option<u64>,
}

/// An open capture of one display, and its encoder.
trait Capture {
    fn size(&self) -> (usize, usize);
    /// The refresh rate of the display, rounded. 0 for one that changes it by itself,
    /// and when the system does not say for certain.
    fn refresh_hz(&self) -> u32;
    /// The display that the pictures show, and where it is. The capture ends when
    /// that changes.
    fn source(&self) -> Source;
    /// True only when the desktop has ruled out a mouse mapping.
    fn mouse_unreachable(&self) -> bool {
        false
    }
    fn encoder_name(&self) -> String;
    fn fps_limit(&self) -> i32;
    /// Changes the rate of the running encoder. False when it cannot.
    fn set_rate(&mut self, kbps: i32, fps: FrameRate) -> bool;
    /// Asks the capture to include or omit the pointer. Each picture says
    /// which setting the capture used.
    fn draw_pointer(&mut self, _drawn: bool) {}
    /// Waits a moment for the next picture and appends it to `pictures`: none
    /// when nothing came, and one from before it when the encoder held that
    /// back. An error when the capture ended.
    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure>;
}

/// Why there is no picture, with the reason.
#[derive(Debug, PartialEq)]
enum Failure {
    /// No display shows one now. One that wakes up does.
    Dark(Dark),
    /// The next capture can work: the display is no longer as it was when it was
    /// opened, or its encoder failed.
    Changed(String),
    /// The computer has no encoder for the codec, but can have one for another.
    NoEncoder(String),
    #[cfg(target_os = "linux")]
    RateRejected,
    /// Another try would end the same way.
    Fatal(String),
}

/// The network's end of a viewer's video. The capture ends once it is
/// dropped.
pub struct Video {
    orders: mpsc::Sender<Order>,
    output: mpsc::Receiver<Result<Output, String>>,
    choices: mpsc::Sender<Choice>,
    /// Whether the last order still waits for its answer.
    pub ordered: bool,
}

/// The thread's end of a viewer's video.
pub struct Stream {
    #[cfg(target_os = "macos")]
    refusal: std::sync::Arc<crate::macos::screen_capture::Refusal>,
    /// Why there is no picture, as the viewer knows it.
    told: Option<Dark>,
    /// What the viewer can decode, the better codec first.
    codecs: Vec<VideoCodec>,
    pub(super) orders: mpsc::Receiver<Order>,
    /// An error is the last one, and says why the capture ended.
    pub(super) output: mpsc::Sender<Result<Output, String>>,
    pub(super) choices: mpsc::Receiver<Choice>,
    choice: Choice,
}

/// A choice belongs to the capture that answers it, even when the viewer asks
/// for another display before the first picture arrives.
#[derive(Default, Debug, PartialEq)]
pub(super) struct Choice {
    pub number: Option<u32>,
    pub target: Target,
}

#[derive(Clone, Default, Debug, PartialEq)]
pub(super) enum Target {
    #[default]
    Automatic,
    /// Until the viewer chooses, X11 keeps the same output when the desktop
    /// is rearranged, even if another monitor becomes primary.
    #[cfg(target_os = "linux")]
    LastX11(String),
    Wanted(String),
    Failed(String),
}

impl Target {
    /// Prefer the chosen display, then the main one, then the first with a
    /// picture. A failed display stays out even when it is the main one.
    fn rank(&self, display: &Display) -> Option<(bool, bool)> {
        let matches = |id: &str| display.monitor_id().as_deref() == Some(id);
        let wanted = match self {
            Self::Automatic => false,
            #[cfg(target_os = "linux")]
            Self::LastX11(name) => display.name() == *name,
            Self::Wanted(id) => matches(id),
            Self::Failed(id) if matches(id) => return None,
            Self::Failed(_) => false,
        };
        Some((!wanted, !display.is_primary()))
    }
}

impl Video {
    /// A viewer's video in one of `codecs`, and the stream that the thread
    /// has to serve for it.
    pub fn new(
        codecs: Vec<VideoCodec>,
        #[cfg(target_os = "macos")] refusal: std::sync::Arc<crate::macos::screen_capture::Refusal>,
    ) -> (Self, Stream) {
        let (orders, ordered) = mpsc::channel();
        let (sender, output) = mpsc::channel();
        let (choices, chosen) = mpsc::channel();
        let video = Self {
            orders,
            output,
            choices,
            ordered: false,
        };
        let stream = Stream {
            #[cfg(target_os = "macos")]
            refusal,
            told: None,
            codecs,
            orders: ordered,
            output: sender,
            choices: chosen,
            choice: Choice::default(),
        };
        (video, stream)
    }

    /// Unlike orders, choices can arrive while a display is still opening.
    pub fn choose(&self, number: u32, display: Option<&str>) {
        let target = display.map_or(Target::Automatic, |id| Target::Wanted(id.into()));
        let _ = self.choices.send(Choice {
            number: Some(number),
            target,
        });
    }

    pub fn order(&mut self, order: Order) {
        // `next` tells when the thread has given up the stream.
        let _ = self.orders.send(order);
        self.ordered = true;
    }

    /// The next output, if there is one; an error once the capture ended.
    pub fn next(&mut self) -> Result<Option<Output>, String> {
        let output = match self.output.try_recv() {
            Ok(output) => output?,
            Err(mpsc::TryRecvError::Empty) => return Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => return Err("the capture ended".into()),
        };
        self.ordered &= !matches!(output, Output::Pictures { .. });
        Ok(Some(output))
    }
}

/// Serves the streams one after the other. `waker` tells the network of
/// what there is for the viewer, and of the end of a stream.
pub fn run(streams: mpsc::Receiver<Stream>, stage: &Stage, waker: &Waker) {
    #[cfg(windows)]
    crate::session::raise_thread_priority();
    for mut stream in streams {
        if let Err(error) = stream.serve(stage, waker) {
            let _ = stream.output.send(Err(error));
            let _ = waker.wake();
        }
    }
}

impl Stream {
    /// Each new choice needs a fresh picture, even on the same still display.
    /// A new list can also bring a missing display back for the same choice.
    fn follow(&mut self) -> bool {
        let Some(mut next) = self.choices.try_iter().last() else {
            return false;
        };
        if next.number == self.choice.number && matches!(self.choice.target, Target::Failed(_)) {
            // The same monitor can be back at a different connector.
            let Target::Wanted(id) = next.target else {
                return false;
            };
            next.target = Target::Failed(id);
        }
        if next == self.choice {
            return false;
        }
        self.choice = next;
        true
    }

    fn fallback(&mut self, reason: String, waker: &Waker) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        if let Some(refused) = self.refusal.reason() {
            return Err(refused);
        }
        // An open can take seconds. Its failure belongs to that choice alone.
        if self.follow() {
            return Ok(());
        }
        let (Some(number), Target::Wanted(id)) = (self.choice.number, &self.choice.target) else {
            return Err(reason);
        };
        eprintln!("direct: the chosen display cannot be shown: {reason}");
        self.choice.target = Target::Failed(id.clone());
        let _ = self.output.send(Ok(Output::Refused(number)));
        let _ = waker.wake();
        Ok(())
    }

    /// Captures the display until the viewer is gone. While none shows a
    /// picture it waits for one, since the viewer can wake it. An error when
    /// there will be no picture.
    fn serve(&mut self, _stage: &Stage, waker: &Waker) -> Result<(), String> {
        let Ok(mut order) = self.orders.recv() else {
            return Ok(());
        };
        #[cfg(not(target_os = "linux"))]
        crate::video::ram::forget_failures();
        // When the first picture has to be there, however often the display
        // changes before it.
        let mut deadline = None;
        let mut fps_disabled = false;
        #[cfg(target_os = "macos")]
        let mut feed = platform::Feed::new(platform::Mac::new(self.refusal.clone()));
        loop {
            if self.follow() {
                deadline = None;
                fps_disabled = false;
            }
            order.fps = FrameRate::Baseline;
            #[cfg(target_os = "macos")]
            super::permissions::screen()?;
            #[cfg(target_os = "macos")]
            let opened = self.open(order, &mut feed);
            #[cfg(not(target_os = "macos"))]
            let opened = self.open(order, _stage);
            let captured = match opened {
                Ok(Some((mut capture, began))) => {
                    deadline = deadline.or_else(due);
                    let fps_limit = if fps_disabled {
                        FPS
                    } else {
                        capture.fps_limit()
                    };
                    self.fill(
                        &mut order,
                        &mut capture,
                        (began, fps_limit),
                        deadline,
                        waker,
                    )
                }
                Ok(None) => return Ok(()),
                Err(failure) => Err(failure),
            };
            match captured {
                Ok(end) => {
                    if end == Filled::ViewerLeft {
                        return Ok(());
                    }
                    deadline = None;
                    fps_disabled = end == Filled::RateRejected;
                    continue;
                }
                Err(Failure::Changed(reason)) => eprintln!("direct: the capture ended: {reason}"),
                Err(failure) => {
                    deadline = None;
                    fps_disabled = false;
                    if !self.recover(failure, waker)? {
                        continue;
                    }
                }
            }
            thread::sleep(REOPEN_DELAY);
        }
    }

    /// Returns whether to wait for the display before opening it again.
    fn recover(&mut self, failure: Failure, waker: &Waker) -> Result<bool, String> {
        match failure {
            Failure::Dark(dark) => {
                self.tell(dark, waker);
                Ok(true)
            }
            Failure::NoEncoder(reason) | Failure::Fatal(reason) => {
                self.fallback(reason, waker)?;
                Ok(false)
            }
            Failure::Changed(_) => unreachable!("a changed display is tried again"),
            #[cfg(target_os = "linux")]
            Failure::RateRejected => unreachable!("only a running encoder can refuse a rate"),
        }
    }

    fn tell(&mut self, dark: Dark, waker: &Waker) {
        if self.told == Some(dark) {
            return;
        }
        self.told = Some(dark);
        eprintln!("direct: {}", dark.reason);
        let _ = self.output.send(Ok(Output::Dark(dark)));
        let _ = waker.wake();
    }

    /// Whether the viewer is gone. Its channel tells even while an order is
    /// being filled, when no other order can come.
    fn abandoned(&self) -> bool {
        self.orders.try_recv() == Err(mpsc::TryRecvError::Disconnected)
    }

    /// Opens the display with the first codec that this computer can encode
    /// and prepares the announcement for its first picture.
    /// None when the viewer is gone.
    #[cfg(not(target_os = "macos"))]
    fn open(
        &mut self,
        order: Order,
        _stage: &Stage,
    ) -> Result<Option<(impl Capture, Began)>, Failure> {
        let opened = self.first_codec(|codec| {
            platform::open(
                codec,
                order,
                &self.choice.target,
                #[cfg(target_os = "linux")]
                _stage.clone(),
            )
        })?;
        Ok(opened.map(|(codec, (display, capture))| {
            let id = display.monitor_id();
            if matches!(&self.choice.target, Target::Wanted(wanted) if Some(wanted) != id.as_ref())
            {
                self.choice.target = Target::Automatic;
            }
            let began = began(codec, &display.name(), id, &capture, self.choice.number);
            (capture, began)
        }))
    }

    /// The same with the picture that `feed` has, for which it waits a moment.
    #[cfg(target_os = "macos")]
    fn open<'feed>(
        &self,
        order: Order,
        feed: &'feed mut platform::Feed,
    ) -> Result<Option<(impl Capture + 'feed, Began)>, Failure> {
        if self.abandoned() {
            return Ok(None);
        }
        if !feed.set_capture_fps(FPS) {
            feed.retire();
            feed.set_capture_fps(FPS);
        }
        feed.target.clone_from(&self.choice.target);
        let shown = feed.first(order.pointer)?;
        let opened = self.first_codec(|codec| platform::encoder(codec, shown, order));
        Ok(opened
            .map_err(|err| feed.not_encoded(err, Instant::now()))?
            .map(|(codec, encoder)| {
                let capture = platform::Screen::new(feed, shown, encoder);
                let began = began(
                    codec,
                    &shown.id.to_string(),
                    Display::from(shown.id).monitor_id(),
                    &capture,
                    self.choice.number,
                );
                (capture, began)
            }))
    }

    /// What `open` gives for the first of the viewer's codecs that this computer has
    /// an encoder for. None when the viewer is gone.
    fn first_codec<T>(
        &self,
        open: impl Fn(VideoCodec) -> Result<T, Failure>,
    ) -> Result<Option<(VideoCodec, T)>, Failure> {
        let mut missing = Failure::NoEncoder(String::new());
        for &codec in &self.codecs {
            if self.abandoned() {
                return Ok(None);
            }
            match open(codec) {
                Ok(opened) => return Ok(Some((codec, opened))),
                Err(failure @ Failure::NoEncoder(_)) => missing = failure,
                Err(failure) => return Err(failure),
            }
        }
        Err(missing)
    }

    /// Fills orders from a capture that was opened for the first, and sends `began`
    /// with its first picture. An order that the capture did not fill stays in
    /// `order`, for the next capture.
    fn fill(
        &mut self,
        order: &mut Order,
        capture: &mut impl Capture,
        (began, fps_limit): (Began, i32),
        mut deadline: Option<Instant>,
        waker: &Waker,
    ) -> Result<Filled, Failure> {
        let mut applied = AppliedOrder {
            order: *order,
            fps_limit,
            retimed: false,
        };
        let mut began = Some(began);
        loop {
            // A choice can overtake even the first picture of this capture.
            if self.follow() {
                return Ok(Filled::UntilCaptureEnded);
            }
            if let Err(end) = applied.change(capture, *order) {
                return Ok(end);
            }
            let pictures = match self.take(capture, order.keyframe, deadline) {
                // A Mac knows why the picture is gone. Other systems reopen a
                // working capture to find out, also after a rejected bitrate.
                #[cfg(target_os = "linux")]
                Err(Failure::RateRejected) => return Ok(applied.rejected()),
                Err(failure @ Failure::Dark(_)) => return Err(failure),
                Err(failure @ Failure::Fatal(_)) if deadline.is_none() => {
                    return Err(failure);
                }
                Err(failure) if began.is_none() => {
                    eprintln!("direct: the capture ended: {failure:?}");
                    return Ok(Filled::UntilCaptureEnded);
                }
                taken => taken?,
            };
            if self.abandoned() {
                return Ok(Filled::ViewerLeft);
            }
            let empty = pictures.is_empty();
            if let Some(first) = &began {
                if empty {
                    continue;
                }
                self.started(first);
            }
            // The encoder can still hold a picture from before the keyframe.
            let keyframe = order.keyframe && !pictures.iter().any(|picture| picture.keyframe);
            let answer = Output::Pictures {
                began: began.take(),
                refresh_hz: capture.refresh_hz(),
                fps: applied.order.fps.fps(),
                fps_limit: applied.fps_limit,
                pictures,
            };
            if self.output.send(Ok(answer)).is_err() {
                return Ok(Filled::ViewerLeft);
            }
            let _ = waker.wake();
            match self.orders.recv() {
                Ok(next) => *order = next,
                Err(_) => return Ok(Filled::ViewerLeft),
            }
            order.keyframe |= keyframe;
            if !empty && deadline.is_some() {
                deadline = due();
            }
        }
    }

    fn started(&mut self, _first: &Began) {
        self.told = None;
        #[cfg(target_os = "linux")]
        if let (None, crate::video::display::CaptureTarget::X11 { .. }) =
            (self.choice.number, &_first.source.target)
        {
            self.choice.target = Target::LastX11(_first.source.name.clone());
        }
    }

    /// Captures once. Empty when nothing came, and when the viewer is gone.
    fn take(
        &self,
        capture: &mut impl Capture,
        keyframe: bool,
        deadline: Option<Instant>,
    ) -> Result<Vec<Picture>, Failure> {
        let mut pictures = Vec::new();
        if !self.abandoned() {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(Failure::Fatal("the display gave no picture".into()));
            }
            capture.next(keyframe, &mut pictures)?;
            // The desktop can answer while the first picture is being captured.
            if matches!(self.choice.target, Target::Wanted(_)) && capture.mouse_unreachable() {
                return Err(Failure::Fatal(
                    "the mouse cannot reach the chosen display".into(),
                ));
            }
        }
        Ok(pictures)
    }
}

struct AppliedOrder {
    order: Order,
    fps_limit: i32,
    retimed: bool,
}

impl AppliedOrder {
    fn clamp(&self, fps: FrameRate, hz: u32) -> FrameRate {
        let FrameRate::Adapted(fps) = fps else {
            return FrameRate::Baseline;
        };
        if self.fps_limit <= FPS || hz <= FPS as u32 {
            return FrameRate::Baseline;
        }
        let cap = self.fps_limit.min(hz.min(i32::MAX as u32) as i32);
        FrameRate::Adapted(fps.min(cap).max(FPS))
    }

    fn change(&mut self, capture: &mut impl Capture, mut wanted: Order) -> Result<(), Filled> {
        wanted.fps = self.clamp(wanted.fps, capture.refresh_hz());
        let same_rate =
            |wanted: Order| (wanted.kbps, wanted.fps) == (self.order.kbps, self.order.fps);
        if !same_rate(wanted) && !capture.set_rate(wanted.kbps, wanted.fps) {
            if wanted.fps == self.order.fps {
                return Err(self.rejected());
            }
            self.fps_limit = FPS;
            wanted.fps = FrameRate::Baseline;
            if !same_rate(wanted) && !capture.set_rate(wanted.kbps, FrameRate::Baseline) {
                return Err(Filled::RateRejected);
            }
        }
        self.retimed |= wanted.fps.fps() != self.order.fps.fps();
        if wanted.pointer != self.order.pointer {
            capture.draw_pointer(wanted.pointer);
        }
        self.order = wanted;
        Ok(())
    }

    fn rejected(&self) -> Filled {
        if self.retimed {
            Filled::RateRejected
        } else {
            Filled::UntilCaptureEnded
        }
    }
}

/// Logs the capture now and prepares the announcement for its first picture.
fn began(
    codec: VideoCodec,
    name: &str,
    display: Option<String>,
    capture: &impl Capture,
    choice: Option<u32>,
) -> Began {
    let (width, height) = capture.size();
    let encoder = capture.encoder_name();
    eprintln!("direct: capturing {name} at {width}x{height} with {encoder}");
    Began {
        codec,
        width,
        height,
        source: capture.source(),
        display,
        choice,
    }
}

/// When a picture ordered now has to be there. A Mac can wait indefinitely
/// for a display. Its feed times encoder failures at a single resolution.
fn due() -> Option<Instant> {
    (!cfg!(target_os = "macos")).then(|| Instant::now() + FIRST_FRAME_TIMEOUT)
}

/// How far a capture got with the orders.
#[derive(Debug, PartialEq)]
enum Filled {
    /// The capture ended or a newer choice replaced it.
    UntilCaptureEnded,
    RateRejected,
    ViewerLeft,
}

#[cfg(not(target_os = "macos"))]
fn choose(displays: Vec<Display>, target: &Target, dark: Failure) -> Result<Display, Failure> {
    let mut online = displays.into_iter().filter(Display::is_online).peekable();
    online.peek().ok_or(dark)?;
    online
        .filter_map(|display| Some((target.rank(&display)?, display)))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, display)| display)
        .ok_or_else(|| Failure::Fatal("no other display can be captured".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video() -> (Video, Stream) {
        Video::new(
            vec![VideoCodec::H265],
            #[cfg(target_os = "macos")]
            Default::default(),
        )
    }

    enum Answer {
        /// The picture that was asked for.
        Picture,
        /// A picture from before, without the keyframe that was asked for.
        OldPicture,
        Idle,
        Rate(u32),
        Ended,
        Failed,
        Dark,
    }

    const ASLEEP: Dark = Dark {
        reason: "asleep",
        takes_input: true,
    };

    /// Gives the answers in turn and records what it was asked for.
    struct Fake {
        /// The number of the display it shows.
        display: u8,
        refresh_hz: u32,
        refuse_above: i32,
        mouse_unreachable: bool,
        answers: std::vec::IntoIter<Answer>,
        asked: Vec<String>,
    }

    impl Fake {
        fn new(answers: Vec<Answer>) -> Self {
            Self {
                display: 1,
                refresh_hz: 60,
                refuse_above: 0,
                mouse_unreachable: false,
                answers: answers.into_iter(),
                asked: Vec::new(),
            }
        }
    }

    fn picture(keyframe: bool) -> Picture {
        Picture {
            data: vec![0],
            keyframe,
            captured_us: 0,
            work: None,
            pointer: true,
            shown_us: None,
        }
    }

    impl Capture for Fake {
        fn size(&self) -> (usize, usize) {
            (1920, 1080)
        }

        fn refresh_hz(&self) -> u32 {
            self.refresh_hz
        }

        fn source(&self) -> Source {
            Source::numbered(self.display.into())
        }

        fn mouse_unreachable(&self) -> bool {
            self.mouse_unreachable
        }

        fn encoder_name(&self) -> String {
            "fake".into()
        }

        fn fps_limit(&self) -> i32 {
            FPS
        }

        fn set_rate(&mut self, kbps: i32, fps: FrameRate) -> bool {
            if let FrameRate::Adapted(fps) = fps {
                self.asked.push(format!("fps {fps}"));
                return fps <= self.refuse_above;
            }
            self.asked.push(format!("rate {kbps}"));
            true
        }

        fn draw_pointer(&mut self, drawn: bool) {
            self.asked.push(format!("pointer {drawn}"));
        }

        fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure> {
            let asked = if keyframe { "keyframe" } else { "picture" };
            self.asked.push(asked.into());
            match self.answers.next().expect("one picture for each order") {
                Answer::Picture => pictures.push(picture(keyframe)),
                Answer::OldPicture => pictures.push(picture(false)),
                Answer::Idle => {}
                Answer::Rate(hz) => self.refresh_hz = hz,
                Answer::Ended => return Err(Failure::Changed("it changed".into())),
                Answer::Failed => return Err(Failure::Fatal("no encoder left".into())),
                Answer::Dark => return Err(Failure::Dark(ASLEEP)),
            }
            Ok(())
        }
    }

    fn first_began() -> Began {
        began(VideoCodec::H265, "fake", None, &Fake::new(Vec::new()), None)
    }

    /// What an order got.
    struct Answered {
        /// The display of a capture that began with it.
        began: Option<Source>,
        refresh_hz: u32,
        /// For each picture whether it is a keyframe.
        keyframes: Vec<bool>,
    }

    /// Orders a picture and waits for the answer, as the network does.
    fn order(video: &mut Video, poll: &mut mio::Poll, order: Order) -> Answered {
        let mut events = mio::Events::with_capacity(1);
        assert!(!video.ordered);
        video.order(order);
        loop {
            poll.poll(&mut events, Some(Duration::from_secs(5)))
                .unwrap();
            assert!(!events.is_empty(), "the order has no answer");
            match video.next().unwrap() {
                Some(Output::Pictures {
                    began,
                    refresh_hz,
                    pictures,
                    ..
                }) => {
                    return Answered {
                        began: began.map(|shown| shown.source),
                        refresh_hz,
                        keyframes: pictures.iter().map(|picture| picture.keyframe).collect(),
                    };
                }
                Some(Output::Dark(dark)) => panic!("{dark:?}"),
                Some(Output::Refused(number)) => panic!("{number}"),
                None => continue,
            }
        }
    }

    /// Orders until there is a picture.
    /// The display of its capture, when it is the first picture of that.
    fn get_picture(
        video: &mut Video,
        poll: &mut mio::Poll,
        kbps: i32,
        keyframe: bool,
    ) -> Option<Source> {
        let mut next = Order {
            fps: FrameRate::Baseline,
            kbps,
            keyframe,
            pointer: true,
        };
        loop {
            let answer = order(video, poll, next);
            if !answer.keyframes.is_empty() {
                return answer.began;
            }
            assert!(answer.began.is_none());
            next.keyframe = false;
        }
    }

    #[test]
    fn each_order_gets_its_picture() {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        video.choose(1, Some("studio"));
        assert!(stream.follow());
        let mut first = Fake::new(vec![
            Answer::Picture,
            Answer::Idle,
            Answer::OldPicture,
            Answer::Picture,
            // The encoder rejected the new rate after accepting the request.
            Answer::Failed,
        ]);
        let mut second = Fake::new(vec![Answer::Picture]);

        thread::scope(|scope| {
            let (first, second) = (&mut first, &mut second);
            scope.spawn(move || {
                let mut order = stream.orders.recv().unwrap();
                let deadline = Some(Instant::now() + FIRST_FRAME_TIMEOUT);
                let filled = stream.fill(&mut order, first, (first_began(), FPS), deadline, &waker);
                assert_eq!(filled, Ok(Filled::UntilCaptureEnded));
                assert_eq!(stream.choice.target, Target::Wanted("studio".into()));
                let (kbps, keyframe) = (20_000, false);
                let expected = Order {
                    fps: FrameRate::Baseline,
                    kbps,
                    keyframe,
                    pointer: true,
                };
                assert_eq!(order, expected);
                let filled = stream.fill(&mut order, second, (first_began(), FPS), due(), &waker);
                assert_eq!(filled, Ok(Filled::ViewerLeft));
            });
            assert!(get_picture(&mut video, &mut poll, 7_000, false).is_some());
            // The first picture prompts another list of displays. The same
            // choice must leave the capture running.
            video.choose(1, Some("studio"));
            assert!(get_picture(&mut video, &mut poll, 28_000, true).is_none());
            assert!(get_picture(&mut video, &mut poll, 28_000, false).is_none());
            assert!(get_picture(&mut video, &mut poll, 20_000, false).is_some());
            drop(video);
        });

        let asked = [
            // It opened at the rate of the first order.
            "picture",
            // The second order has no picture, and the one after it none that is
            // the keyframe, so each next order asks for it again.
            "rate 28000",
            "keyframe",
            "keyframe",
            "keyframe",
            // The capture ends before it fills the fourth order.
            "rate 20000",
            "picture",
        ];
        assert_eq!(first.asked, asked);
        assert_eq!(second.asked, ["picture"]);
    }

    fn apply_rates(capture: &mut Fake, rates: &[FrameRate]) -> Vec<(i32, i32)> {
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        let mut results = Vec::new();
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut first = stream.orders.recv().unwrap();
                assert_eq!(
                    stream.fill(&mut first, capture, (first_began(), 144), None, &waker),
                    Ok(Filled::ViewerLeft)
                );
            });
            for &fps in rates {
                video.order(Order {
                    fps,
                    kbps: 7_000,
                    keyframe: false,
                    pointer: true,
                });
                let Output::Pictures { fps, fps_limit, .. } = video
                    .output
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap()
                else {
                    panic!("expected pictures");
                };
                results.push((fps, fps_limit));
            }
            drop(video);
        });
        results
    }

    #[test]
    fn refusing_a_live_rate_leaves_the_capture_at_baseline() {
        let mut capture = Fake::new(vec![Answer::Picture, Answer::OldPicture, Answer::Picture]);
        capture.refresh_hz = 144;
        let rates = [
            FrameRate::Baseline,
            FrameRate::Adapted(FPS),
            FrameRate::Adapted(66),
        ];
        assert_eq!(
            apply_rates(&mut capture, &rates),
            [(FPS, 144), (FPS, FPS), (FPS, FPS)]
        );
        assert_eq!(capture.asked, ["picture", "fps 60", "picture", "picture"]);

        let mut capture = Fake::new(vec![
            Answer::Picture,
            Answer::Picture,
            Answer::OldPicture,
            Answer::Picture,
        ]);
        capture.refresh_hz = 144;
        capture.refuse_above = FPS;
        let rates = [
            FrameRate::Baseline,
            FrameRate::Adapted(FPS),
            FrameRate::Adapted(66),
            FrameRate::Adapted(66),
        ];
        assert_eq!(
            apply_rates(&mut capture, &rates),
            [(FPS, 144), (FPS, 144), (FPS, FPS), (FPS, FPS)]
        );
        assert_eq!(
            capture.asked,
            [
                "picture",
                "fps 60",
                "picture",
                "fps 66",
                "rate 7000",
                "picture",
                "picture"
            ]
        );
    }

    #[test]
    fn a_keyframe_can_be_ordered_while_the_screen_is_still() {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        let mut capture = Fake::new(vec![
            Answer::Idle,
            Answer::Picture,
            Answer::Idle,
            Answer::Idle,
            Answer::Picture,
        ]);

        let kbps = 7_000;
        let picture = Order {
            fps: FrameRate::Baseline,
            kbps,
            keyframe: false,
            pointer: true,
        };
        let hidden = Order {
            pointer: false,
            ..picture
        };
        let keyframe = Order {
            keyframe: true,
            ..hidden
        };
        thread::scope(|scope| {
            let capture = &mut capture;
            scope.spawn(move || {
                let mut order = stream.orders.recv().unwrap();
                let filled = stream.fill(&mut order, capture, (first_began(), FPS), due(), &waker);
                assert_eq!(filled, Ok(Filled::ViewerLeft));
            });
            // The first answer waits for a picture.
            let first = order(&mut video, &mut poll, picture);
            assert!(first.began.is_some() && first.keyframes == [false]);
            for (next, expected) in [(hidden, vec![]), (keyframe, vec![]), (picture, vec![true])] {
                let answer = order(&mut video, &mut poll, next);
                assert!(answer.began.is_none());
                assert_eq!(answer.keyframes, expected);
            }
            drop(video);
        });

        let asked = [
            "picture",
            "picture",
            "pointer false",
            "picture",
            "keyframe",
            "pointer true",
            "keyframe",
        ];
        assert_eq!(capture.asked, asked);
    }

    /// The input takes its place from what began, so that comes with the first
    /// picture of the capture, and only with that one.
    #[test]
    fn the_first_picture_of_a_capture_announces_its_display() {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        // Two displays of one size.
        let mut first = Fake::new(vec![Answer::Picture, Answer::Ended]);
        let mut second = Fake::new(vec![Answer::Idle, Answer::Picture, Answer::Picture]);
        second.display = 2;

        thread::scope(|scope| {
            let (first, second) = (&mut first, &mut second);
            scope.spawn(move || {
                let mut order = stream.orders.recv().unwrap();
                for capture in [first, second] {
                    let began = began(VideoCodec::H265, "fake", None, capture, None);
                    stream
                        .fill(&mut order, capture, (began, FPS), due(), &waker)
                        .unwrap();
                    #[cfg(target_os = "linux")]
                    assert_eq!(stream.choice.target, Target::LastX11(capture.source().name));
                }
            });
            let mut announced = || get_picture(&mut video, &mut poll, 7_000, false);
            assert!(announced() == Some(Source::numbered(1)));
            assert!(announced() == Some(Source::numbered(2)));
            assert!(announced().is_none());
            drop(video);
        });
    }

    /// As when a game has the display wait for its pictures.
    #[test]
    fn a_capture_that_goes_on_tells_another_refresh_rate() {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        let mut capture = Fake::new(vec![Answer::Picture, Answer::Rate(0), Answer::Picture]);
        thread::scope(|scope| {
            scope.spawn(move || {
                let mut next = stream.orders.recv().unwrap();
                let filled =
                    stream.fill(&mut next, &mut capture, (first_began(), FPS), due(), &waker);
                assert_eq!(filled, Ok(Filled::ViewerLeft));
            });
            let next = Order {
                fps: FrameRate::Baseline,
                kbps: 7_000,
                keyframe: false,
                pointer: true,
            };
            let first = order(&mut video, &mut poll, next);
            assert!(first.began.is_some());
            assert_eq!(first.refresh_hz, 60);
            // Even an idle answer carries the change, without announcing the display again.
            for pictures in [0, 1] {
                let answer = order(&mut video, &mut poll, next);
                assert!(answer.began.is_none());
                assert_eq!(answer.refresh_hz, 0);
                assert_eq!(answer.keyframes.len(), pictures);
            }
            drop(video);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_chosen_display_comes_first_unless_it_failed() {
        let office = "card0-DP-1";
        let studio = "card0-DP-2";
        let displays = || vec![Display::named(studio, false), Display::named(office, true)];
        let dark = || Failure::Dark(ASLEEP);
        let id = |name| format!("@{name}");
        for (target, expected) in [
            (Target::Automatic, office),
            (Target::LastX11(studio.into()), studio),
            (Target::LastX11("missing".into()), office),
            (Target::Wanted(id(studio)), studio),
            (Target::Wanted("missing".into()), office),
            (Target::Failed(id(office)), studio),
        ] {
            let display = choose(displays(), &target, dark()).unwrap();
            assert_eq!(display.name(), expected);
        }
        let target = Target::Failed(id(office));
        let only = vec![Display::named(office, true)];
        assert!(matches!(
            choose(only, &target, dark()),
            Err(Failure::Fatal(_))
        ));
        assert_eq!(choose(vec![], &target, dark()).err(), Some(dark()));
    }

    /// Even a still screen needs a fresh picture for the newest choice.
    #[test]
    fn a_capture_ends_for_the_display_that_the_viewer_chose() {
        let (video, mut stream) = video();
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let mut order = Order {
            fps: FrameRate::Baseline,
            kbps: 7_000,
            keyframe: true,
            pointer: true,
        };
        video.choose(1, Some("office"));
        video.choose(2, Some("studio"));
        let mut capture = Fake::new(Vec::new());
        let filled = stream.fill(
            &mut order,
            &mut capture,
            (first_began(), FPS),
            due(),
            &waker,
        );
        assert_eq!(filled, Ok(Filled::UntilCaptureEnded));
        assert!(capture.asked.is_empty() && order.keyframe);
        assert_eq!(stream.choice.number, Some(2));
        assert_eq!(stream.choice.target, Target::Wanted("studio".into()));

        for (number, target, changes) in [
            (2, Some("studio"), false),
            (3, Some("studio"), true),
            (3, None, true),
            (3, Some("studio"), true),
            (4, None, true),
        ] {
            video.choose(number, target);
            assert_eq!(stream.follow(), changes);
        }
    }

    #[test]
    fn only_a_new_choice_retries_a_failed_capture() {
        let (mut video, mut stream) = video();
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        video.choose(1, Some("studio"));
        assert!(stream.follow());
        stream.fallback("no encoder".into(), &waker).unwrap();
        assert!(matches!(video.next(), Ok(Some(Output::Refused(1)))));
        assert_eq!(stream.choice.number, Some(1));
        assert_eq!(stream.choice.target, Target::Failed("studio".into()));

        // Neither a reconnect of the monitor nor a retry of the call counts.
        for target in [None, Some("studio")] {
            video.choose(1, target);
            assert!(!stream.follow());
        }
        video.choose(1, Some("studio@DP-3"));
        assert!(stream.follow());
        assert_eq!(stream.choice.target, Target::Failed("studio@DP-3".into()));
        assert!(stream.fallback("no fallback".into(), &waker).is_err());
        video.choose(2, Some("studio"));
        assert!(stream.follow());
        assert_eq!(stream.choice.target, Target::Wanted("studio".into()));
    }

    #[test]
    fn a_chosen_display_without_a_mouse_fails_before_its_first_picture() {
        let (mut video, mut stream) = video();
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        video.choose(1, Some("studio"));
        assert!(stream.follow());
        let mut capture = Fake::new(vec![Answer::Picture]);
        capture.mouse_unreachable = true;
        let Err(Failure::Fatal(reason)) = stream.take(&mut capture, true, due()) else {
            panic!("expected the choice to fail");
        };
        stream.fallback(reason, &waker).unwrap();
        assert!(matches!(video.next(), Ok(Some(Output::Refused(1)))));
        assert!(video.next().unwrap().is_none());
        let mut fallback = Fake::new(vec![Answer::Picture]);
        assert_eq!(stream.take(&mut fallback, true, due()).unwrap().len(), 1);
    }

    #[test]
    fn a_capture_without_a_picture_never_began() {
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        let mut order = Order {
            fps: FrameRate::Baseline,
            kbps: 7_000,
            keyframe: true,
            pointer: true,
        };
        for (answer, failure) in [
            (Answer::Ended, Failure::Changed("it changed".into())),
            (Answer::Failed, Failure::Fatal("no encoder left".into())),
        ] {
            let mut capture = Fake::new(vec![Answer::Idle, answer]);
            let filled = stream.fill(
                &mut order,
                &mut capture,
                (first_began(), FPS),
                due(),
                &waker,
            );
            assert_eq!(filled, Err(failure));
            assert_eq!(stream.choice.target, Target::Automatic);
            assert!(video.next().unwrap().is_none());
        }

        // The attempts before this one took all the time.
        let mut capture = Fake::new(Vec::new());
        let filled = stream.fill(
            &mut order,
            &mut capture,
            (first_began(), FPS),
            Some(Instant::now()),
            &waker,
        );
        assert!(matches!(filled, Err(Failure::Fatal(_))));
    }

    /// The next frame is ready at once. The viewer must still hear that the last
    /// picture went away, even if the display went dark for the same reason before.
    #[test]
    fn a_viewer_hears_of_darkness_before_the_next_picture() {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        thread::scope(|scope| {
            scope.spawn(move || {
                let mut order = stream.orders.recv().unwrap();
                for _ in 0..2 {
                    let mut capture = Fake::new(vec![Answer::Picture, Answer::Dark]);
                    let filled =
                        stream.fill(&mut order, &mut capture, (first_began(), FPS), None, &waker);
                    let Err(Failure::Dark(dark)) = filled else {
                        panic!("expected darkness, got {filled:?}");
                    };
                    stream.tell(dark, &waker);
                }
                let mut capture = Fake::new(vec![Answer::Picture]);
                let filled =
                    stream.fill(&mut order, &mut capture, (first_began(), FPS), None, &waker);
                assert_eq!(filled, Ok(Filled::ViewerLeft));
            });
            assert!(get_picture(&mut video, &mut poll, 7_000, false).is_some());
            for _ in 0..2 {
                video.order(Order {
                    fps: FrameRate::Baseline,
                    kbps: 9_000,
                    keyframe: true,
                    pointer: true,
                });
                let until = Instant::now() + Duration::from_secs(1);
                let next = || {
                    video
                        .output
                        .recv_timeout(until.saturating_duration_since(Instant::now()))
                        .unwrap()
                        .unwrap()
                };
                assert!(matches!(next(), Output::Dark(ASLEEP)));
                assert!(matches!(
                    next(),
                    Output::Pictures { began: Some(_), refresh_hz: 60, pictures, .. }
                        if pictures[0].keyframe
                ));
            }
            drop(video);
        });
    }

    #[test]
    fn nothing_is_captured_for_a_viewer_that_left() {
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        let mut capture = Fake::new(Vec::new());
        video.order(Order {
            fps: FrameRate::Baseline,
            kbps: 7_000,
            keyframe: true,
            pointer: true,
        });
        drop(video);

        let mut order = stream.orders.recv().unwrap();
        let filled = stream.fill(
            &mut order,
            &mut capture,
            (first_began(), FPS),
            due(),
            &waker,
        );

        assert_eq!(filled, Ok(Filled::ViewerLeft));
        assert!(capture.asked.is_empty());
    }
}
