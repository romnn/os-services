//! The picture of a Mac, through the capture and the encoder for a KVM:
//! ScreenCaptureKit hands over each change of the screen, with the pointer in it
//! unless the viewer draws that, and VideoToolbox encodes the newest.

use super::{
    encoder::{period, Encoder},
    feed::{self, Next, Selection, System},
    Capture, Dark, Failure, FrameRate, Order, Picture, Target, FPS,
};
use crate::direct::input::{self, Bounds};
use crate::macos::screen_capture::{self, Frame, Refusal, ScreenCapture};
use crate::protocol::VideoCodec;
use crate::video::{clock::now_us, display::Display};
use core_foundation::{
    base::{CFType, TCFType as _},
    boolean::CFBoolean,
    dictionary::{CFDictionary, CFDictionaryRef},
    string::{CFString, CFStringRef},
};
use core_graphics::display::{CGDirectDisplayID, CGDisplay};
use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2_app_kit::NSScreen;
use objc2_foundation::{ns_string, NSNumber};
use std::{
    io,
    sync::{mpsc, Arc, OnceLock},
    thread,
    time::{Duration, Instant},
};

/// What the viewer reads while the display takes its time to turn on.
const ASLEEP: Dark = Dark {
    reason: "the screen is off",
    takes_input: true,
};
const NONE: Dark = Dark {
    reason: "no display is connected",
    takes_input: true,
};
const ANOTHERS: Dark = Dark {
    reason: "another user has the screen, or nobody; the picture comes back with your own desktop",
    takes_input: false,
};

/// How often to tell macOS that the user is active, for the display to stay on.
const KEEP_ON: Duration = Duration::from_secs(1);
/// kIOPMUserActiveRemote
const USER_ACTIVE_REMOTE: u32 = 1;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMAssertionDeclareUserActivity(
        name: CFStringRef,
        user: u32,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
}

/// The display that the pictures show.
#[derive(Clone, PartialEq)]
pub struct Source {
    pub id: CGDirectDisplayID,
    bounds: Option<Bounds>,
}

impl Source {
    /// Where the mouse has to go for it.
    pub fn bounds(&self) -> Option<Bounds> {
        self.bounds
    }

    #[cfg(test)]
    pub fn placed(id: u32, bounds: Bounds) -> Self {
        let bounds = Some(bounds);
        Self { id, bounds }
    }
}

pub type Feed = feed::Feed<Mac>;

pub fn encoder(codec: VideoCodec, shown: Shown, order: Order) -> Result<Encoder, Failure> {
    Encoder::open(codec, shown.size, FPS as u64, order.kbps)
}

/// An open capture of a display, and its encoder. It ends with the picture that it
/// has, so that its encoder gives none from before.
pub struct Screen<'feed> {
    feed: &'feed mut Feed,
    shown: Shown,
    encoder: Encoder,
    due: Instant,
}

impl<'feed> Screen<'feed> {
    pub fn new(feed: &'feed mut Feed, shown: Shown, encoder: Encoder) -> Self {
        Self {
            feed,
            shown,
            encoder,
            due: Instant::now(),
        }
    }
}

impl Capture for Screen<'_> {
    fn size(&self) -> (usize, usize) {
        self.shown.size
    }

    fn refresh_hz(&self) -> u32 {
        match &self.feed.system.refresh {
            Some(rate) if rate.fixed.get() == Some(&Some(true)) => rate.mode.hz,
            _ => 0,
        }
    }

    fn source(&self) -> Source {
        Source {
            id: self.shown.id,
            bounds: self.shown.bounds,
        }
    }

    fn encoder_name(&self) -> String {
        self.encoder.name()
    }

    fn fps_limit(&self) -> i32 {
        self.encoder.fps_limit()
    }

    fn set_rate(&mut self, kbps: i32, fps: FrameRate) -> bool {
        let old = self.feed.system.fps;
        let capture = capture_fps(self.refresh_hz(), fps);
        if !self.feed.set_capture_fps(capture) {
            return false;
        }
        if self.encoder.set_rate(kbps, fps.fps() as u64) {
            if capture > FPS && old <= FPS {
                self.due = Instant::now();
            }
            return true;
        }
        if !self.feed.set_capture_fps(old) {
            self.feed.retire();
        }
        false
    }

    fn draw_pointer(&mut self, drawn: bool) {
        self.feed.start(self.shown, drawn);
    }

    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure> {
        let paced = self.feed.system.fps > FPS;
        if paced {
            thread::sleep(self.due.saturating_duration_since(Instant::now()));
        }
        let wait = self.encoder.due_in(keyframe);
        let is_new = self.feed.next(wait, Instant::now())?;
        let taken = Instant::now();
        if input::bounds(CGDisplay::new(self.shown.id)) != self.shown.bounds {
            return Err(Failure::Changed("the display has another place".into()));
        }
        let frame = self.feed.last();
        let shown_us = if is_new {
            frame.and_then(|(frame, _)| frame.shown_us)
        } else {
            Some(now_us())
        };
        let picture = frame.filter(|_| is_new || !self.encoder.keeps_picture());
        let work = is_new.then_some((taken, Duration::ZERO));
        let encoded = self
            .encoder
            .encode(picture, shown_us, keyframe, work, pictures);
        if paced {
            let period = period(self.encoder.fps().max(FPS as u64));
            self.due = (self.due + period).clamp(taken, taken + period * 19 / 20);
        }
        encoded.map_err(|err| {
            eprintln!("direct: {err:?}");
            self.feed.not_encoded(err, Instant::now())
        })?;
        // VideoToolbox can drop a frame even when encoding succeeds.
        if !pictures.is_empty() {
            self.feed.reset_encoder_deadline();
        }
        Ok(())
    }
}

/// A display, its place in the desktop and the size of its pictures.
#[derive(Clone, Copy, PartialEq)]
pub struct Shown {
    pub id: CGDirectDisplayID,
    bounds: Option<Bounds>,
    size: (usize, usize),
}

/// ScreenCaptureKit can take seconds to start and to stop a stream. Neither keeps
/// the viewer from reading why it waits.
pub enum Stream {
    Starts(mpsc::Receiver<io::Result<Running>>),
    Runs(Running),
}

pub struct Running {
    screen: Option<ScreenCapture>,
    fps: i32,
}

impl Running {
    fn set_fps(&mut self, fps: i32) -> bool {
        if fps == self.fps {
            return true;
        }
        if !self
            .screen
            .as_mut()
            .is_some_and(|screen| screen.set_fps(fps))
        {
            return false;
        }
        self.fps = fps;
        true
    }
}

impl Feed {
    pub fn set_capture_fps(&mut self, fps: i32) -> bool {
        if let Some(Stream::Runs(running)) = self.active_stream_mut() {
            if !running.set_fps(fps) {
                return false;
            }
        }
        self.system.fps = fps;
        true
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(screen) = self.screen.take() {
            // Nobody waits for the answer.
            drop(screen.stop());
        }
    }
}

pub struct Mac {
    power: Power,
    fps: i32,
    refusal: Arc<Refusal>,
    /// A change of rate alone leaves the stream and its last picture valid.
    refresh: Option<Refresh>,
    /// Why ScreenCaptureKit gave no stream the last time, as the log knows it.
    told: String,
}

impl System for Mac {
    type Shown = Shown;
    type Stream = Stream;
    type Frame = Frame;

    fn refusal(&self) -> Option<String> {
        self.refusal.reason()
    }

    /// A display that sleeps does not stand in the way of another that is on.
    fn shown(&mut self, target: &Target) -> Result<Selection<Shown>, Dark> {
        let previous = self.refresh.take();
        if !has_the_screen() {
            return Err(ANOTHERS);
        }
        // Without a display too: a monitor that sleeps can count as one that is not
        // connected.
        self.power.keep_on();
        let displays = Display::all().unwrap_or_default();
        let none = if displays.is_empty() { NONE } else { ASLEEP };
        let mut active = 0;
        let on = displays.into_iter().filter_map(|display| {
            let mode = Mode::current(display.id())?;
            let rank = target.rank(&display)?;
            active += 1;
            Some((rank, mode))
        });
        let (_, mode) = on.min_by_key(|(rank, _)| *rank).ok_or(none)?;
        let shown = mode.shown;
        // AppKit may not have the display yet just after it woke.
        self.refresh = Some(match previous {
            Some(rate) if rate.mode == mode && rate.fixed.get() != Some(&None) => rate,
            _ => Refresh {
                mode,
                fixed: fixed_rate(shown.id),
            },
        });
        Ok(Selection {
            shown,
            has_alternative: active > 1,
        })
    }

    fn monitor_id(shown: Shown) -> Option<String> {
        Display::from(shown.id).monitor_id()
    }

    fn start(&mut self, shown: Shown, pointer: bool) -> Stream {
        let (sender, started) = mpsc::channel();
        let refusal = self.refusal.clone();
        let fps = self.fps;
        thread::spawn(move || {
            let (width, height) = shown.size;
            let started =
                ScreenCapture::start(shown.id, width, height, fps as u64, pointer, Some(&refusal));
            // Dropping a queued result must not make the video thread wait for a stop.
            let _ = sender.send(started.map(|screen| Running {
                screen: Some(screen),
                fps,
            }));
        });
        Stream::Starts(started)
    }

    fn next(&mut self, stream: &mut Stream, wait: Duration) -> Next<Frame> {
        let until = Instant::now() + wait;
        if let Stream::Starts(started) = stream {
            match started.recv_timeout(wait) {
                Ok(Ok(running)) => *stream = Stream::Runs(running),
                Ok(Err(error)) => return self.ended(error.to_string()),
                Err(mpsc::RecvTimeoutError::Timeout) => return Next::Nothing,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Next::Ended,
            }
        }
        let Stream::Runs(running) = stream else {
            return Next::Nothing;
        };
        if !running.set_fps(self.fps) {
            return self.ended("ScreenCaptureKit refused a new frame rate".into());
        }
        let screen = running.screen.as_mut().unwrap();
        match screen.next(until.saturating_duration_since(Instant::now())) {
            Ok(screen_capture::Next::Frame(frame)) => Next::Frame(frame),
            Ok(screen_capture::Next::Idle) => Next::Nothing,
            Ok(screen_capture::Next::Blank) => Next::Blank,
            Ok(screen_capture::Next::Resized) => Next::Ended,
            Ok(screen_capture::Next::Stopped(reason)) => self.ended(reason),
            Err(error) => self.ended(error.to_string()),
        }
    }
}

impl Mac {
    pub fn new(refusal: Arc<Refusal>) -> Self {
        Self {
            power: Power::default(),
            fps: FPS,
            refusal,
            refresh: None,
            told: String::new(),
        }
    }

    fn ended(&mut self, reason: String) -> Next<Frame> {
        if reason != self.told {
            eprintln!("direct: macOS does not capture the display: {reason}");
            self.told.clone_from(&reason);
        }
        Next::Failed(reason)
    }
}

/// Whether the desktop of this user is on the displays, and not that of another one
/// or the login window.
fn has_the_screen() -> bool {
    // SAFETY: this takes nothing, and returns a dictionary to release, or null for a
    // program without a desktop.
    let session = unsafe {
        let session = CGSessionCopyCurrentDictionary();
        if session.is_null() {
            return false;
        }
        CFDictionary::<CFString, CFType>::wrap_under_create_rule(session)
    };
    // kCGSessionOnConsoleKey
    let key = CFString::from_static_string("kCGSSessionOnConsoleKey");
    let on = session.find(&key).and_then(|on| on.downcast::<CFBoolean>());
    on.is_some_and(bool::from)
}

/// Turns the display on and keeps it on while a viewer is there, as the mouse does
/// for a user at the Mac: a display that sleeps has no picture. It is one activity
/// for as long, since macOS writes each new one into its log.
#[derive(Default)]
struct Power {
    /// What macOS calls this activity; 0 before there is one.
    assertion_id: u32,
    /// When to tell macOS again.
    next: Option<Instant>,
}

impl Power {
    /// Turns the display on, and puts its sleep off by as long as the user set.
    /// Any number of calls costs one a second.
    fn keep_on(&mut self) {
        let now = Instant::now();
        if self.next.is_some_and(|next| now < next) {
            return;
        }
        self.next = Some(now + KEEP_ON);
        let name = CFString::from_static_string("IP-KVM OS Services shows the screen");
        // When it fails, the display sleeps as it does without a viewer.
        //
        // SAFETY: the name lives until the call returns, and the ID is the one
        // of the last call, which this one can write to.
        unsafe {
            IOPMAssertionDeclareUserActivity(
                name.as_concrete_TypeRef(),
                USER_ACTIVE_REMOTE,
                &mut self.assertion_id,
            );
        }
    }
}

impl Drop for Power {
    fn drop(&mut self) {
        // SAFETY: the ID is this activity's own, or 0, which macOS refuses.
        unsafe { IOPMAssertionRelease(self.assertion_id) };
    }
}

struct Refresh {
    mode: Mode,
    /// A late answer for another mode goes to its own cell.
    fixed: Arc<OnceLock<Option<bool>>>,
}

#[derive(PartialEq)]
struct Mode {
    shown: Shown,
    id: i32,
    hz: u32,
}

impl Mode {
    /// The size and rate of the same mode, or None while the display sleeps or
    /// mirrors another. The picture has the shape of the display's place in the
    /// desktop, also while rotated, at the scale of the mode.
    fn current(id: CGDirectDisplayID) -> Option<Self> {
        let display = CGDisplay::new(id);
        let mode = display.display_mode().filter(|_| display.is_active())?;
        let scale = mode.pixel_width() as f64 / mode.width() as f64;
        let place = display.bounds().size;
        let size = pixels((place.width, place.height), scale)?;
        let bounds = input::bounds(display);
        Some(Self {
            shown: Shown { id, bounds, size },
            id: mode.mode_id(),
            hz: mode.refresh_rate().round() as u32,
        })
    }
}

/// Asks the main thread whether the display has a fixed refresh rate.
/// A missing screen leaves the question open for the next look.
fn fixed_rate(id: CGDirectDisplayID) -> Arc<OnceLock<Option<bool>>> {
    let answer = Arc::new(OnceLock::new());
    let result = answer.clone();
    DispatchQueue::main().exec_async(move || {
        let main = MainThreadMarker::new().unwrap();
        let fixed = NSScreen::screens(main).iter().find_map(|screen| {
            let number = screen
                .deviceDescription()
                .objectForKey(ns_string!("NSScreenNumber"))?
                .downcast::<NSNumber>()
                .ok()?;
            (number.as_u32() == id)
                .then(|| screen.minimumRefreshInterval() == screen.maximumRefreshInterval())
        });
        let _ = result.set(fixed);
    });
    answer
}

/// The ScreenCaptureKit cadence for `fps`: baseline 60 fps when not adapting,
/// or the display's native refresh rate while viewer reports are active so
/// `Screen::due` paces every step without per-step reconfigurations.
fn capture_fps(refresh_hz: u32, fps: FrameRate) -> i32 {
    match fps {
        FrameRate::Baseline => FPS,
        FrameRate::Adapted(_) => refresh_hz.clamp(FPS as u32, 1000) as i32,
    }
}

fn pixels((width, height): (f64, f64), scale: f64) -> Option<(usize, usize)> {
    // The encoders take even sizes only.
    let even = |points: f64| (points * scale).round() as usize & !1;
    Some((even(width), even(height))).filter(|&(width, height)| width > 0 && height > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_has_the_scale_of_the_display() {
        assert_eq!(pixels((1512.0, 982.0), 2.0), Some((3024, 1964)));
        assert_eq!(pixels((1920.0, 1080.0), 1.0), Some((1920, 1080)));
        assert_eq!(pixels((1366.0, 768.0), 1.0), Some((1366, 768)));
        // An even size, which the encoders need.
        assert_eq!(pixels((1352.0, 845.0), 1.0), Some((1352, 844)));
        // A display that is gone.
        assert_eq!(pixels((0.0, 0.0), 2.0), None);
        assert_eq!(pixels((1512.0, 982.0), f64::NAN), None);
    }

    #[test]
    fn screen_capture_stays_at_native_cadence_while_adapting() {
        for hz in [75, 90, 100, 120, 144, 165, 240] {
            assert_eq!(capture_fps(hz, FrameRate::Baseline), FPS);
            assert_eq!(capture_fps(hz, FrameRate::Adapted(FPS)), hz as i32);
            assert_eq!(capture_fps(hz, FrameRate::Adapted(66)), hz as i32);
            assert_eq!(capture_fps(hz, FrameRate::Adapted(144)), hz as i32);
        }
        assert_eq!(capture_fps(0, FrameRate::Adapted(FPS)), FPS);
    }
}
