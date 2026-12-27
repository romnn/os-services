//! The picture of a Mac, through the capture and the encoder for a KVM:
//! ScreenCaptureKit hands over each change of the screen with the pointer in
//! it, and VideoToolbox encodes the newest.

use super::{Capture, Failure, Picture, FPS};
use crate::direct::permissions;
use crate::macos::screen_capture::{Next, ScreenCapture};
use crate::protocol::VideoCodec;
use crate::video::{
    clock::now_us,
    display::Display,
    ram::{self, VideoEncoder},
    QualityTarget,
};
use core_foundation::{
    base::TCFType as _,
    string::{CFString, CFStringRef},
};
use core_graphics::display::{CGDirectDisplayID, CGDisplay};
use std::{
    thread,
    time::{Duration, Instant},
};

/// How often a still screen is sent again, which makes it sharper.
const REPEAT: Duration = Duration::from_millis(250);
/// How long the encoder has for a picture before it gets the same one again, for
/// a viewer that needs a keyframe.
const FRAME: Duration = Duration::from_micros(1_000_000 / FPS as u64);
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
#[derive(PartialEq)]
pub struct Source {
    pub id: CGDirectDisplayID,
}

impl Source {
    pub fn new(display: &Display) -> Self {
        Self { id: display.id() }
    }

    /// The tests only tell one display from another.
    #[cfg(test)]
    pub fn numbered(id: u32) -> Self {
        Self { id }
    }
}

/// Opens the capture of the display to show, and its encoder.
pub fn open(codec: VideoCodec, kbps: i32) -> Result<(Display, impl Capture), Failure> {
    permissions::screen().map_err(Failure::Fatal)?;
    let mut power = Power::default();
    let (display, size) = power.turn_on().map_err(Failure::Fatal)?;
    let (encoder, encoder_name) = open_encoder(codec, size, kbps).map_err(Failure::NoEncoder)?;
    let (width, height) = size;
    let screen = ScreenCapture::start(display.id(), width, height, FPS as u64).map_err(failed)?;
    let capture = Screen {
        display_id: display.id(),
        size,
        screen,
        power,
        encoder,
        encoder_name,
        nv12: Vec::new(),
        submitted_us: now_us(),
        next_look: Instant::now() + LOOK,
    };
    Ok((display, capture))
}

fn failed(error: impl ToString) -> Failure {
    Failure::Fatal(error.to_string())
}

/// The display to show now.
fn display() -> Result<Display, String> {
    let displays = Display::all().map_err(|error| error.to_string())?;
    super::choose(displays).ok_or_else(|| "no display shows a picture".into())
}

fn open_encoder(
    codec: VideoCodec,
    size: (usize, usize),
    kbps: i32,
) -> Result<(VideoEncoder, String), String> {
    let codecs = ram::probe().map_err(|error| error.to_string())?;
    let name = match codec {
        VideoCodec::H264 => Some(codecs.h264.clone()),
        VideoCodec::H265 => codecs.h265.clone(),
    };
    let name = name.ok_or("the Mac has no H.265 encoder")?;
    let quality = QualityTarget {
        max_fps: Some(FPS as u64),
        ..QualityTarget::default()
    };
    let opened = codecs.open(codec, size, quality);
    let mut encoder = opened.map_err(|error| error.to_string())?;
    // `quality` would allow no more than four times the default for a KVM.
    encoder.set_bitrate(kbps as u32);
    Ok((encoder, name))
}

/// An open capture of a display, and its encoder.
struct Screen {
    display_id: CGDirectDisplayID,
    size: (usize, usize),
    screen: ScreenCapture,
    power: Power,
    encoder: VideoEncoder,
    encoder_name: String,
    /// The last picture as the encoder takes it; empty before the first.
    nv12: Vec<u8>,
    /// When the encoder last got a picture, whether it dropped that or not.
    submitted_us: u64,
    next_look: Instant,
}

impl Capture for Screen {
    fn size(&self) -> (usize, usize) {
        self.size
    }

    fn encoder_name(&self) -> String {
        self.encoder_name.clone()
    }

    fn set_rate(&mut self, kbps: i32) -> bool {
        self.encoder.set_bitrate(kbps as u32);
        true
    }

    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure> {
        self.look().map_err(Failure::Changed)?;
        let began = !self.nv12.is_empty();
        let wait = if began {
            // A viewer that needs a keyframe sees nothing until it comes.
            let often = keyframe || self.encoder.takes_idle();
            let pause = if often { FRAME } else { REPEAT };
            let since = now_us().saturating_sub(self.submitted_us);
            pause.saturating_sub(Duration::from_micros(since))
        } else {
            REPEAT
        };
        let still = match self.screen.next(wait) {
            Next::Frame(frame) => {
                let layout = self.encoder.nv12_layout();
                frame.copy_into(&mut self.nv12, &layout).map_err(failed)?;
                false
            }
            Next::Idle if began => true,
            Next::Idle => return Ok(()),
            Next::Stopped(reason) => return Err(Failure::Fatal(reason)),
        };
        if keyframe {
            self.encoder.request_keyframe();
        }
        // VideoToolbox takes no two pictures with the same time, which is in
        // milliseconds.
        self.submitted_us = now_us().max(self.submitted_us + 1_000);
        let nv12 = Some(&self.nv12[..]).filter(|_| !(still && self.encoder.takes_idle()));
        let encoded = self.encoder.encode(nv12, self.submitted_us as i64 / 1_000);
        // There is no packet when the encoder drops the picture, as it may.
        for packet in encoded.map_err(failed)? {
            pictures.push(Picture {
                data: packet.data,
                keyframe: packet.key,
                captured_us: self.submitted_us,
            });
        }
        Ok(())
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
        if display.id() != self.display_id {
            return Err("another display is the main one".into());
        }
        if size(self.display_id) != Some(self.size) {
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
