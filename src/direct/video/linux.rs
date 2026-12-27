//! The picture of a Linux computer, through the captures for a KVM
//! (`video::kms`).

use super::{Capture, Failure, Picture, FPS};
use crate::protocol::VideoCodec;
use crate::video::display::{CaptureTarget, Display};
use crate::video::kms::{self, KmsFailure, Pull, GOP_FRAMES};

/// What the viewer reads while no display shows a picture. A monitor that
/// sleeps can count as one that is not connected.
const ASLEEP: &str = "the screen is off; a key or a mouse move may wake it";
const NONE: &str = "no display is connected, or it sleeps; a key or a mouse move may wake it";

/// The display that the pictures show.
#[derive(PartialEq)]
pub struct Source {
    pub name: String,
    pub target: CaptureTarget,
}

impl Source {
    pub fn new(display: &Display) -> Self {
        Self {
            name: display.name(),
            target: display.target().clone(),
        }
    }

    /// The tests only tell one display from another.
    #[cfg(test)]
    pub fn numbered(number: u32) -> Self {
        let output = format!("DP-{number}");
        Self {
            name: format!("x11-{output}"),
            target: CaptureTarget::X11 { output },
        }
    }
}

/// Opens the capture of the display to show, and its encoder.
pub fn open(codec: VideoCodec, kbps: i32) -> Result<(Display, impl Capture), Failure> {
    let (displays, failure) = Display::probe();
    let dark = if displays.is_empty() { NONE } else { ASLEEP };
    let display = super::choose(displays).ok_or_else(|| match failure {
        Some(failure) => Failure::Fatal(failure.to_string()),
        None => Failure::Dark(dark.into()),
    })?;
    match display.target().open(codec, FPS, kbps, GOP_FRAMES) {
        Ok(capture) => Ok((display, capture)),
        Err(KmsFailure::NoScanout) => Err(Failure::Dark(ASLEEP.into())),
        Err(failure @ KmsFailure::EncoderUnavailable) => {
            Err(Failure::NoEncoder(failure.to_string()))
        }
        Err(failure) => Err(Failure::Fatal(failure.to_string())),
    }
}

impl Capture for Box<dyn kms::Capture> {
    fn size(&self) -> (usize, usize) {
        kms::Capture::size(self.as_ref())
    }

    fn encoder_name(&self) -> String {
        kms::Capture::encoder_name(self.as_ref())
    }

    fn set_rate(&mut self, kbps: i32) -> bool {
        kms::Capture::set_rate(self.as_mut(), FPS, kbps)
    }

    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure> {
        let pull = kms::Capture::next(self.as_mut(), keyframe, &mut |unit| {
            pictures.push(Picture {
                data: unit.data.to_vec(),
                keyframe: unit.keyframe,
                captured_us: unit.captured_us,
            });
        });
        match pull {
            Pull::Encoded | Pull::Idle => Ok(()),
            Pull::ScanoutChanged => Err(Failure::Changed("the display changed".into())),
            ended => Err(Failure::Fatal(format!(
                "the capture failed ({ended:?}); the log has why"
            ))),
        }
    }
}
