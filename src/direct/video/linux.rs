//! The picture of a Linux computer, through the captures for a KVM
//! (`video::kms`).

use super::{Capture, Dark, Failure, Order, Picture, FPS};
use crate::direct::logind;
use crate::protocol::VideoCodec;
use crate::video::display::{CaptureTarget, Display};
use crate::video::kms::{self, KmsFailure, Pull, GOP_FRAMES};
use std::time::Duration;

/// The longest that a pull waits for a still screen to change, and with it a
/// keyframe that the viewer asks for meanwhile.
const PULL_WAIT: Duration = Duration::from_micros(1_000_000 / FPS as u64);
/// What the viewer reads while no display shows a picture. A monitor that
/// sleeps can count as one that is not connected.
const ASLEEP: Dark = Dark {
    reason: "the screen is off; a key or a mouse move may wake it",
    takes_input: true,
};
const NONE: Dark = Dark {
    reason: "no display is connected, or it sleeps; a key or a mouse move may wake it",
    takes_input: true,
};
const ANOTHERS: Dark = Dark {
    reason: logind::ANOTHERS,
    takes_input: false,
};

/// The display that the pictures show.
#[derive(Clone, PartialEq)]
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

/// An open capture of a display, and its encoder.
struct Screen {
    source: Source,
    capture: Box<dyn kms::Capture>,
    fps: i32,
    shared: bool,
}

/// Whether what is captured is the monitor, which the desktops of all users
/// share. An X server draws only the desktop of its own user.
fn is_shared(display: &Display) -> bool {
    matches!(display.target(), CaptureTarget::Drm { .. })
}

/// Opens the capture of the display to show, and its encoder.
pub fn open(codec: VideoCodec, order: Order) -> Result<(Display, impl Capture), Failure> {
    let (mut displays, failure) = Display::probe();
    let anothers = logind::can_show_anothers();
    if anothers {
        displays.retain(|display| !is_shared(display));
    }
    let dark = if displays.is_empty() { NONE } else { ASLEEP };
    let display = super::choose(displays).ok_or(match failure {
        // A user can have no right to the graphics card meanwhile.
        _ if anothers => Failure::Dark(ANOTHERS),
        Some(failure) => Failure::Fatal(failure),
        None => Failure::Dark(dark),
    })?;
    let shared = is_shared(&display);
    let fps = display.shown_fps(FPS as u64) as i32;
    match display.target().open(codec, fps, order.kbps, GOP_FRAMES) {
        Ok(capture) => {
            let screen = Screen {
                source: Source::new(&display),
                capture,
                fps,
                shared,
            };
            Ok((display, screen))
        }
        Err(KmsFailure::NoScanout) => Err(Failure::Dark(ASLEEP)),
        Err(failure @ KmsFailure::EncoderUnavailable) => {
            Err(Failure::NoEncoder(failure.to_string()))
        }
        Err(failure) => Err(Failure::Fatal(failure.to_string())),
    }
}

impl Capture for Screen {
    fn size(&self) -> (usize, usize) {
        self.capture.size()
    }

    fn source(&self) -> Source {
        self.source.clone()
    }

    fn encoder_name(&self) -> String {
        self.capture.encoder_name()
    }

    fn set_rate(&mut self, kbps: i32) -> bool {
        self.capture.set_rate(self.fps, kbps)
    }

    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure> {
        let pull = self.capture.next(keyframe, PULL_WAIT, &mut |unit| {
            pictures.push(Picture {
                data: unit.data.to_vec(),
                keyframe: unit.keyframe,
                captured_us: unit.captured_us,
                shown_us: Some(unit.captured_us),
            });
        });
        // Asked after the capture, since the screen can change hands at any time,
        // and there and back between two captures. Even without a picture the
        // encoder can have one of the other desktop, which it would hand out later.
        if self.shared && logind::can_show_anothers() {
            return Err(Failure::Changed(logind::ANOTHERS.into()));
        }
        match pull {
            Pull::Encoded | Pull::Idle => Ok(()),
            Pull::ScanoutChanged => Err(Failure::Changed("the display changed".into())),
            ended => Err(Failure::Fatal(format!(
                "the capture failed ({ended:?}); the log has why"
            ))),
        }
    }
}
