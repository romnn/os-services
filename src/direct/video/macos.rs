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
/// How often to keep the display on, and to look whether it has another size.
const LOOK: Duration = Duration::from_secs(1);
/// How long a display has to turn on, or to take another size.
const TURN_ON: Duration = Duration::from_secs(5);
const TURN_ON_LOOK: Duration = Duration::from_millis(50);

/// kIOPMUserActiveLocal
const USER_ACTIVE_LOCAL: u32 = 0;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMAssertionDeclareUserActivity(
        name: CFStringRef,
        user: u32,
        assertion_id: *mut u32,
    ) -> i32;
}

/// The display that the pictures show.
pub struct Source {
    pub id: CGDirectDisplayID,
}

impl Source {
    pub fn new(display: &Display) -> Self {
        Self { id: display.id() }
    }

    /// A display for the tests, which look at nothing of it.
    #[cfg(test)]
    pub fn any() -> Self {
        Self { id: 0 }
    }
}

/// Opens the capture of `display` and its encoder.
pub fn open(display: &Display, codec: VideoCodec, kbps: i32) -> Result<impl Capture, Failure> {
    let failed = |reason| Failure {
        reason,
        encoder_missing: false,
    };
    permissions::screen().map_err(failed)?;
    let mut power = Power::default();
    let display = CGDisplay::new(display.id());
    let size = power.turn_on(display).map_err(failed)?;
    let (encoder, encoder_name) = open_encoder(codec, size, kbps).map_err(|reason| Failure {
        reason,
        encoder_missing: true,
    })?;
    let (width, height) = size;
    let screen = ScreenCapture::start(display.id, width, height, FPS as u64)
        .map_err(|error| failed(error.to_string()))?;
    Ok(Screen {
        display,
        size,
        screen,
        power,
        encoder,
        encoder_name,
        nv12: Vec::new(),
        encoded: Instant::now(),
        next_look: Instant::now() + LOOK,
    })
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
        kbps: None,
        max_fps: Some(FPS as u64),
    };
    let opened = codecs.open(codec, size, quality);
    let mut encoder = opened.map_err(|error| error.to_string())?;
    // `quality` would allow no more than twice the default for a KVM.
    encoder.set_bitrate(kbps as u32);
    Ok((encoder, name))
}

/// An open capture of a display, and its encoder.
struct Screen {
    display: CGDisplay,
    size: (usize, usize),
    screen: ScreenCapture,
    power: Power,
    encoder: VideoEncoder,
    encoder_name: String,
    /// The last picture as the encoder takes it; empty before the first.
    nv12: Vec<u8>,
    /// When a picture was last encoded.
    encoded: Instant,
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

    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), String> {
        self.look()?;
        let began = !self.nv12.is_empty();
        let wait = if !began {
            REPEAT
        } else if keyframe {
            // A viewer that asks for one sees nothing until it comes.
            Duration::ZERO
        } else {
            REPEAT.saturating_sub(self.encoded.elapsed())
        };
        match self.screen.next(wait) {
            Next::Frame(frame) => frame
                .copy_into(&mut self.nv12, &self.encoder.nv12_layout())
                .map_err(|error| error.to_string())?,
            // The screen is still.
            Next::Idle if began => {}
            Next::Idle => return Ok(()),
            Next::Stopped(reason) => return Err(reason),
        }
        let captured_us = now_us();
        if keyframe {
            self.encoder.request_keyframe();
        }
        let packets = self.encoder.encode(&self.nv12, captured_us as i64 / 1_000);
        // There is none when VideoToolbox drops a picture, as it may. It is then
        // encoded again, if there is no newer one.
        for packet in packets.map_err(|error| error.to_string())? {
            self.encoded = Instant::now();
            pictures.push(Picture {
                data: packet.data,
                keyframe: packet.key,
                captured_us,
            });
        }
        Ok(())
    }
}

impl Screen {
    /// Keeps the display on. An error when it is no longer as it was opened.
    fn look(&mut self) -> Result<(), String> {
        let now = Instant::now();
        if now < self.next_look {
            return Ok(());
        }
        self.next_look = now + LOOK;
        self.power.keep_on();
        if size(self.display) != Some(self.size) {
            return Err("the display has another size, or is off".into());
        }
        Ok(())
    }
}

/// Keeps the display on while a viewer sees it, as the mouse does for a user at
/// the Mac: a display that sleeps has no picture.
#[derive(Default)]
struct Power {
    /// What macOS calls this activity.
    assertion_id: u32,
}

impl Power {
    /// Turns the display on and waits for that. Returns its size.
    fn turn_on(&mut self, display: CGDisplay) -> Result<(usize, usize), String> {
        self.keep_on();
        let deadline = Instant::now() + TURN_ON;
        loop {
            match size(display) {
                Some(size) => return Ok(size),
                None if Instant::now() >= deadline => {
                    return Err("the display does not turn on".into())
                }
                None => thread::sleep(TURN_ON_LOOK),
            }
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
                USER_ACTIVE_LOCAL,
                &mut self.assertion_id,
            );
        }
    }
}

/// The size of a display in pixels, or None while it shows nothing. A Retina
/// display has two for each point of the desktop. The shape is that of the
/// display's place in the desktop, where the pointer moves, also while the
/// display is rotated.
fn size(display: CGDisplay) -> Option<(usize, usize)> {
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
    fn a_picture_has_every_pixel_of_the_display() {
        assert_eq!(pixels((1512.0, 982.0), 2.0), Some((3024, 1964)));
        assert_eq!(pixels((1920.0, 1080.0), 1.0), Some((1920, 1080)));
        assert_eq!(pixels((1366.0, 768.0), 1.0), Some((1366, 768)));
        // The last row of an odd size is left out.
        assert_eq!(pixels((1352.0, 845.0), 1.0), Some((1352, 844)));
        // A display that is gone.
        assert_eq!(pixels((0.0, 0.0), 2.0), None);
        assert_eq!(pixels((1512.0, 982.0), f64::NAN), None);
    }
}
