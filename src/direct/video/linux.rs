//! The picture of a Linux computer, through the captures for a KVM
//! (`video::kms`).

use super::{Capture, Dark, Failure, Order, Picture, FPS};
use crate::direct::{logind, Stage};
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
/// What the viewer reads while a desktop or a sign-in screen starts, and for as long
/// as there is one that does not draw, but writes text.
const STARTING: Dark = Dark {
    reason: "nothing is on the screen yet that the service can show",
    takes_input: true,
};

/// What the viewer reads while this user does not have the screen.
fn anothers(stage: Stage) -> Dark {
    let reason = match stage {
        Stage::Desktop => {
            "another user has the screen, or nobody; the picture comes back with your own desktop"
        }
        Stage::SignIn => "another user is signed in, or the sign-in screen is not there yet",
    };
    Dark {
        reason,
        takes_input: false,
    }
}

/// The display that the pictures show.
#[derive(Clone, PartialEq)]
pub struct Source {
    pub name: String,
    pub target: CaptureTarget,
    /// Whether no other display shows a picture.
    pub alone: bool,
}

#[cfg(test)]
impl Source {
    /// The tests only tell one display from another.
    pub fn numbered(number: u32) -> Self {
        let output = format!("DP-{number}");
        Self {
            name: format!("x11-{output}"),
            target: CaptureTarget::X11 { output },
            alone: true,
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

/// Whether this run may open a graphics card now, which must never keep it from the
/// desktop or the sign-in screen that is about to draw with it. The desktop that
/// started this run draws already.
fn may_open(card: &str, stage: Stage) -> bool {
    let is_own_desktop = || stage == Stage::Desktop && !logind::is_at_sign_in();
    !logind::can_show_anothers() && (is_own_desktop() || logind::has_taken(card))
}

/// Opens the capture of the display to show, and its encoder.
pub fn open(
    codec: VideoCodec,
    order: Order,
    stage: Stage,
) -> Result<(Display, impl Capture), Failure> {
    let is_anothers = logind::can_show_anothers();
    let mut waits = false;
    let (displays, failure) = Display::probe(|card| {
        let may = may_open(card, stage);
        waits |= !may;
        may
    });
    let dark = match () {
        () if is_anothers => anothers(stage),
        () if !displays.is_empty() => ASLEEP,
        () if waits => STARTING,
        () => NONE,
    };
    let alone = displays
        .iter()
        .filter(|display| display.is_online())
        .count()
        == 1;
    let display = super::choose(displays).ok_or(match failure {
        Some(failure) if !is_anothers => Failure::Fatal(failure),
        _ => Failure::Dark(dark),
    })?;
    // The look at the displays took a while.
    if let CaptureTarget::Drm { device, .. } = display.target() {
        if !may_open(device, stage) {
            return Err(Failure::Changed("the screen changed hands".into()));
        }
    }
    let shared = is_shared(&display);
    let fps = display.shown_fps(FPS as u64) as i32;
    match display.target().open(codec, fps, order.kbps, GOP_FRAMES) {
        Ok(capture) => {
            let screen = Screen {
                source: Source {
                    name: display.name(),
                    target: display.target().clone(),
                    alone,
                },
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
            return Err(Failure::Changed("the screen changed hands".into()));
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
