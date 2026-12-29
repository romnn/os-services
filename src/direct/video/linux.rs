//! The picture of a Linux computer, through the captures for a KVM
//! (`video::kms`).

use super::{Capture, Dark, Failure, Order, Picture, FPS};
use crate::direct::{
    input::{Bounds, Place},
    logind,
};
use crate::protocol::VideoCodec;
use crate::services::accessibility::on_x11;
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
    pub bounds: Option<Bounds>,
}

impl Source {
    /// Where the mouse has to go for it. None while that is not known.
    pub fn bounds(&self) -> Option<Bounds> {
        self.bounds
    }

    #[cfg(test)]
    pub fn placed(number: u32, bounds: Bounds) -> Self {
        let output = format!("DP-{number}");
        Self {
            name: format!("x11-{output}"),
            target: CaptureTarget::X11 {
                output,
                nvidia: false,
            },
            bounds: Some(bounds),
        }
    }
}

/// An open capture of a display, and its encoder.
struct Screen {
    /// Tells when Wayland moves the display. An X11 capture ends on its own.
    place: Option<Place>,
    source: Source,
    refresh: kms::RefreshRate,
    capture: Box<dyn kms::Capture>,
    fps: i32,
    shared: bool,
}

/// Whether what is captured is the monitor, which the desktops of all users
/// share. An X server draws only the desktop of its own user.
fn is_shared(display: &Display) -> bool {
    matches!(display.target(), CaptureTarget::Drm { .. })
}

/// Opens the capture and its encoder. Under X11, a capture that ends when a
/// monitor moves reopens on the same monitor if it is still there.
pub fn open(
    codec: VideoCodec,
    order: Order,
    last: Option<&str>,
) -> Result<(Display, impl Capture), Failure> {
    let (mut displays, failure) = Display::probe();
    let anothers = logind::can_show_anothers();
    if anothers {
        displays.retain(|display| !is_shared(display));
    }
    let dark = if displays.is_empty() { NONE } else { ASLEEP };
    let last = last.filter(|_| on_x11());
    let display = super::choose(displays, last).ok_or(match failure {
        // A user can have no right to the graphics card meanwhile.
        _ if anothers => Failure::Dark(ANOTHERS),
        Some(failure) => Failure::Fatal(failure),
        None => Failure::Dark(dark),
    })?;
    let shared = is_shared(&display);
    let fps = display.shown_fps(FPS as u64) as i32;
    match display.target().open(codec, fps, order.kbps, GOP_FRAMES) {
        Ok(capture) => {
            let refresh = capture.watch_refresh();
            let (name, target) = (display.name(), display.target().clone());
            let (bounds, place) = match capture.area() {
                Some(area) => (Some(Bounds::on_the_x_screen(area)), None),
                None => {
                    let mut place = Place::follow(&name);
                    let bounds = place.as_mut().and_then(Place::wait);
                    (bounds, place)
                }
            };
            let source = Source {
                name,
                target,
                bounds,
            };
            let screen = Screen {
                place,
                source,
                refresh,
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

    fn refresh_hz(&self) -> u32 {
        self.refresh.hz()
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
        // Even where the capture itself goes on, as when another display is connected.
        let bounds = self.source.bounds;
        if self
            .place
            .as_mut()
            .is_some_and(|place| place.is_no_longer(bounds))
        {
            return Err(Failure::Changed("the display has another place".into()));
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Another monitor can be primary by the time the capture reopens.
    #[test]
    fn the_monitor_that_was_shown_stays_for_as_long_as_it_is_there() {
        let office = || Display::named("card0-DP-1", false);
        let studio = || Display::named("card0-HDMI-A-1", true);
        let shown = |displays, last| super::super::choose(displays, last).map(|one| one.name());
        let (first, primary) = (Some(office().name()), Some(studio().name()));
        assert_eq!(shown(vec![office(), studio()], None), primary);
        assert_eq!(shown(vec![office(), studio()], first.as_deref()), first);
        assert_eq!(shown(vec![studio()], first.as_deref()), primary);
    }
}
