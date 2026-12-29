//! The picture of a Mac, through the capture and the encoder for a KVM:
//! ScreenCaptureKit hands over each change of the screen, with the pointer in it
//! unless the viewer draws that, and VideoToolbox encodes the newest.

use super::{
    encoder::{failed, Encoder, REPEAT},
    Capture, Failure, Order, Picture, FPS,
};
use crate::direct::{
    input::{self, Bounds},
    permissions,
};
use crate::macos::screen_capture::{Frame, Next, ScreenCapture};
use crate::protocol::VideoCodec;
use crate::video::{clock::now_us, display::Display};
use core_foundation::{
    base::TCFType as _,
    string::{CFString, CFStringRef},
};
use core_graphics::display::{CGDirectDisplayID, CGDisplay};
use std::{
    thread,
    time::{Duration, Instant},
};

/// How often to keep the display on, and to look whether it is still the one to
/// show, in the same size.
const LOOK: Duration = Duration::from_secs(1);
/// How long a display has to turn on, or to take another size.
const TURN_ON: Duration = Duration::from_secs(5);
const TURN_ON_LOOK: Duration = Duration::from_millis(50);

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

/// The display that the pictures show.
#[derive(Clone, PartialEq)]
pub struct Source {
    pub id: CGDirectDisplayID,
    bounds: Option<Bounds>,
}

impl Source {
    /// The display as it is now.
    fn new(id: CGDirectDisplayID) -> Self {
        let bounds = input::bounds(CGDisplay::new(id));
        Self { id, bounds }
    }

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

/// Opens the capture of the display to show, and its encoder.
pub fn open(codec: VideoCodec, order: Order) -> Result<(Display, impl Capture), Failure> {
    permissions::screen().map_err(Failure::Fatal)?;
    let mut power = Power::default();
    let (display, size) = power.turn_on().map_err(Failure::Fatal)?;
    let source = Source::new(display.id());
    let encoder = Encoder::open(codec, size, FPS as u64, order.kbps)?;
    let (width, height) = size;
    let screen = ScreenCapture::start(display.id(), width, height, FPS as u64, order.pointer)
        .map_err(failed)?;
    let capture = Screen {
        source,
        size,
        screen,
        power,
        encoder,
        last: None,
        next_look: Instant::now() + LOOK,
    };
    Ok((display, capture))
}

/// The display to show now.
fn display() -> Result<Display, String> {
    let displays = Display::all().map_err(|error| error.to_string())?;
    super::choose(displays).ok_or_else(|| "no display shows a picture".into())
}

/// An open capture of a display, and its encoder.
struct Screen {
    source: Source,
    size: (usize, usize),
    screen: ScreenCapture,
    power: Power,
    encoder: Encoder,
    last: Option<Frame>,
    next_look: Instant,
}

impl Capture for Screen {
    fn size(&self) -> (usize, usize) {
        self.size
    }

    fn source(&self) -> Source {
        self.source.clone()
    }

    fn encoder_name(&self) -> String {
        self.encoder.name()
    }

    fn set_rate(&mut self, kbps: i32) -> bool {
        self.encoder.set_rate(kbps);
        true
    }

    fn draw_pointer(&mut self, drawn: bool) {
        self.screen.draw_pointer(drawn);
    }

    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure> {
        self.look().map_err(Failure::Changed)?;
        let began = self.last.is_some();
        let wait = if began {
            self.encoder.due_in(keyframe)
        } else {
            REPEAT
        };
        let (shown_us, still) = match self.screen.next(wait).map_err(failed)? {
            Next::Frame(frame) => {
                let shown_us = frame.shown_us;
                self.last = Some(frame);
                (shown_us, false)
            }
            // The display shows the last one still.
            Next::Idle if began => (Some(now_us()), true),
            Next::Idle => return Ok(()),
            Next::Resized => return Err(Failure::Changed("the display has another size".into())),
            Next::Stopped(reason) => return Err(Failure::Fatal(reason)),
        };
        if Source::new(self.source.id) != self.source {
            return Err(Failure::Changed("the display has another place".into()));
        }
        let last = self.last.as_ref();
        let picture = last.filter(|_| !(still && self.encoder.keeps_picture()));
        // VideoToolbox may drop the picture.
        self.encoder.encode(picture, shown_us, keyframe, pictures)
    }
}

impl Screen {
    /// Keeps the display on. An error when it is no longer the one to show, or
    /// no longer as it was opened.
    fn look(&mut self) -> Result<(), String> {
        let now = Instant::now();
        if now < self.next_look {
            return Ok(());
        }
        self.next_look = now + LOOK;
        self.power.keep_on();
        let display = display()?;
        if display.id() != self.source.id {
            return Err("another display is the main one".into());
        }
        if size(self.source.id) != Some(self.size) {
            return Err("the display has another size, or is off".into());
        }
        Ok(())
    }
}

/// Keeps the display on while a viewer sees it, as the mouse does for a user at
/// the Mac: a display that sleeps has no picture.
#[derive(Default)]
struct Power {
    /// What macOS calls this activity; 0 before there is one.
    assertion_id: u32,
}

impl Power {
    /// Turns the display to show on, waits for that, and returns it with its
    /// size. It can become another one meanwhile, as after a laptop left its
    /// dock.
    fn turn_on(&mut self) -> Result<(Display, (usize, usize)), String> {
        self.keep_on();
        let deadline = Instant::now() + TURN_ON;
        loop {
            let shown = display().and_then(|display| match size(display.id()) {
                Some(size) => Ok((display, size)),
                None => Err("the display does not turn on".into()),
            });
            if shown.is_ok() || Instant::now() >= deadline {
                return shown;
            }
            thread::sleep(TURN_ON_LOOK);
        }
    }

    /// Turns the display on, and puts its sleep off by as long as the user set.
    fn keep_on(&mut self) {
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

/// The size to capture a display in, or None while it shows nothing: that of
/// its place in the desktop, at the scale of its mode. The pointer moves in the
/// same shape, also while the display is rotated.
fn size(id: CGDirectDisplayID) -> Option<(usize, usize)> {
    let display = CGDisplay::new(id);
    let mode = display.display_mode().filter(|_| !display.is_asleep())?;
    let scale = mode.pixel_width() as f64 / mode.width() as f64;
    let place = display.bounds().size;
    pixels((place.width, place.height), scale)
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
}
