//! The picture of a Linux computer, through the captures for a KVM
//! (`video::kms`).

use super::{Capture, Failure, Picture, FPS};
use crate::protocol::VideoCodec;
use crate::video::display::{CaptureTarget, Display};
use crate::video::kms::{self, KmsFailure, Pull, GOP_FRAMES};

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

    /// The tests only check whether a display is present.
    #[cfg(test)]
    pub fn any() -> Self {
        let output = "DP-1".into();
        Self {
            name: "x11-DP-1".into(),
            target: CaptureTarget::X11 { output },
        }
    }
}

/// Opens the capture of the display to show, and its encoder.
pub fn open(codec: VideoCodec, kbps: i32) -> Result<(Display, impl Capture), Failure> {
    let display = super::display()?;
    match display.target().open(codec, FPS, kbps, GOP_FRAMES) {
        Ok(capture) => Ok((display, capture)),
        Err(KmsFailure::NoScanout) => Err(Failure::Asleep),
        Err(failure @ KmsFailure::EncoderUnavailable) => {
            Err(Failure::NoEncoder(failure.to_string()))
        }
        Err(failure) => Err(Failure::Other(failure.to_string())),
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

    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), String> {
        let pull = kms::Capture::next(self.as_mut(), keyframe, &mut |unit| {
            pictures.push(Picture {
                data: unit.data.to_vec(),
                keyframe: unit.keyframe,
                captured_us: unit.captured_us,
            });
        });
        match pull {
            Pull::Encoded | Pull::Idle => Ok(()),
            ended => Err(format!("{ended:?}")),
        }
    }
}
