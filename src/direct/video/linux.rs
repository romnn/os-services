//! The picture of a Linux computer, through the captures for a KVM
//! (`video::kms`).

mod layout;

use super::{frame_interval, Capture, Dark, Failure, Limits, Order, Picture, Target};
use crate::direct::{
    input::{Bounds, Place},
    logind,
    pointer::{
        theme::{Axes, Matcher},
        wayland::Cursor,
    },
    Stage,
};
use crate::protocol::VideoCodec;
use crate::video::{
    display::{shown_fps, CaptureTarget, Display},
    fit_size,
    kms::{self, KmsFailure, Pull, GOP_FRAMES},
    x11,
};
use layout::Layout;
use std::{
    sync::{Arc, Weak},
    time::Duration,
};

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
fn anothers(stage: &Stage) -> Dark {
    let reason = match stage {
        Stage::Ordinary | Stage::SignedIn(_) => {
            "another user has the screen, or nobody; the picture comes back with your own desktop"
        }
        Stage::SignIn(_) => "another user is signed in, or the sign-in screen is not there yet",
    };
    Dark {
        reason,
        takes_input: false,
    }
}

/// The display that the pictures show.
#[derive(Clone)]
pub struct Source {
    pub name: String,
    pub target: CaptureTarget,
    pub bounds: Option<Bounds>,
    /// Only the capture owns the mapping. A change of scanout retires it
    /// even while the viewer still has the last picture.
    pub sign_in: Weak<Layout>,
    pub plane: Weak<kms::PrimaryPlane>,
}

impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.target == other.target && self.bounds == other.bounds
    }
}

impl Source {
    /// Where the mouse has to go for it. None while that is not known.
    pub fn bounds(&self) -> Option<Bounds> {
        self.bounds
    }

    /// The range of the mouse while this capture still has the only display.
    pub fn sign_in_bounds(&self) -> Option<Bounds> {
        let bounds = self.bounds?;
        (!self.sign_in.upgrade()?.changed()).then_some(bounds)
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
            sign_in: Weak::new(),
            plane: Weak::new(),
        }
    }
}

/// An open capture of a display, and its encoder.
struct Screen {
    /// Tells when Wayland moves the display. An X11 capture ends on its own.
    place: Option<Place>,
    source: Source,
    watch: kms::DisplayWatch,
    sign_in: Option<Arc<Layout>>,
    capture: Box<dyn kms::Capture>,
    native_size: (usize, usize),
    display_hz: u32,
    fps: i32,
    stage: Stage,
}

/// Whether this run may open a graphics card now, which must never keep it from the
/// desktop or the sign-in screen that is about to draw with it. The desktop that
/// started this run draws already.
fn may_open(card: &str, stage: &Stage) -> bool {
    logind::can_show(stage) && (stage.has_desktop() || logind::has_taken(card))
}

/// The display to show and whether it is the only one with a picture.
fn probe(stage: &Stage, target: &Target) -> Result<(Display, bool), Failure> {
    let is_anothers = !logind::can_show(stage);
    if *stage != Stage::Ordinary && is_anothers {
        return Err(Failure::Dark(anothers(stage)));
    }
    let mut waits = false;
    let allowed = |card: &str| {
        let may = may_open(card, stage);
        waits |= !may;
        may
    };
    let (displays, failure) = if stage.has_desktop() {
        Display::on_desktop(allowed)
    } else {
        Display::on_cards(allowed)
    };
    let is_dark = !displays.iter().any(Display::is_online);
    let is_hidden = || stage.has_desktop() && x11::is_hidden();
    let dark = match () {
        // The sign-in screen can have a terminal of its own, and logind counts it as
        // this user's.
        () if is_anothers || is_dark && is_hidden() => anothers(stage),
        () if !displays.is_empty() => ASLEEP,
        () if waits => STARTING,
        () => NONE,
    };
    let alone = !waits
        && failure.is_none()
        && displays
            .iter()
            .filter(|display| display.is_online())
            .count()
            == 1;
    let unavailable = match failure {
        Some(failure) if !is_anothers => Failure::Fatal(failure),
        _ => Failure::Dark(dark),
    };
    let display = super::choose(displays, target, unavailable)?;
    Ok((display, alone))
}

/// Opens the capture of the display to show, and its encoder.
pub fn open(
    codec: VideoCodec,
    order: Order,
    limits: Limits,
    target: &Target,
    stage: Stage,
    cursor: &Arc<Cursor>,
) -> Result<(Display, impl Capture), Failure> {
    let sign_in = if matches!(stage, Stage::SignIn(Some(_))) {
        match Layout::watch() {
            Ok(Some(layout)) => Some(Arc::new(layout)),
            Ok(None) => return Err(Failure::Changed("a connector went away".into())),
            Err(error) => {
                eprintln!("direct: cannot follow the sign-in displays: {error}");
                None
            }
        }
    } else {
        None
    };
    let (display, alone) = probe(&stage, target)?;
    // The look at the displays took a while.
    if matches!(display.target(), CaptureTarget::Drm { device, .. } if !may_open(device, &stage)) {
        return Err(Failure::Changed("the screen changed hands".into()));
    }
    let fps = display.shown_fps(u64::from(limits.max_fps)) as i32;
    let mut capture = display
        .target()
        .open(codec, fps, order.kbps, GOP_FRAMES, limits.max_size)
        .map_err(open_failure)?;
    capture.draw_pointer(order.pointer);
    let watch = capture.watch_display();
    let plane = watch.plane.as_ref().map(Arc::downgrade).unwrap_or_default();
    let (name, target) = (display.name(), display.target().clone());
    let (bounds, place) = match capture.area() {
        Some(area) => (Some(Bounds::on_the_x_screen(area)), None),
        None if stage.has_desktop() => {
            let mut place = Place::follow(&name, plane.clone());
            (place.as_mut().and_then(Place::wait), place)
        }
        None => {
            let only = alone && sign_in.as_ref().is_some_and(|layout| layout.alone(&name));
            (only.then(|| Bounds::whole_display(&display)), None)
        }
    };
    let source = Source {
        name,
        target,
        bounds,
        plane,
        sign_in: sign_in.as_ref().map(Arc::downgrade).unwrap_or_default(),
    };
    let native_size = capture.area().map_or_else(
        || capture.snapshot_size(),
        |_| (display.width(), display.height()),
    );
    filter_cursor(&mut *capture, cursor, bounds.filter(|_| place.is_some()));
    let screen = Screen {
        place,
        source,
        watch,
        capture,
        native_size,
        display_hz: display.refresh_hz(),
        fps,
        stage,
        sign_in,
    };
    Ok((display, screen))
}

fn filter_cursor(capture: &mut dyn kms::Capture, cursor: &Arc<Cursor>, bounds: Option<Bounds>) {
    let Some(bounds) = bounds else { return };
    let mut matcher = Matcher::default();
    let size = capture.size();
    let native_size = capture.snapshot_size();
    let cursor = Arc::clone(cursor);
    let axes = Axes {
        swap: bounds.transposed,
        flip_x: bounds.x.0 > bounds.x.1,
        flip_y: bounds.y.0 > bounds.y.1,
    };
    capture.filter_cursor(Box::new(move |image| {
        if !cursor.enabled() {
            return false;
        }
        cursor.omit(image.and_then(|image| matcher.message(image, axes, native_size, size)))
    }));
}

fn open_failure(failure: KmsFailure) -> Failure {
    match failure {
        KmsFailure::NoScanout => Failure::Dark(ASLEEP),
        KmsFailure::EncoderUnavailable => Failure::NoEncoder(failure.to_string()),
        _ => Failure::Fatal(failure.to_string()),
    }
}

impl Capture for Screen {
    fn size(&self) -> (usize, usize) {
        self.capture.size()
    }

    fn refresh_hz(&self) -> u32 {
        self.watch.hz()
    }

    fn source(&self) -> Source {
        self.source.clone()
    }

    fn mouse_unreachable(&self) -> bool {
        self.source.bounds.is_none() && self.place.as_ref().is_some_and(Place::answered)
    }

    fn encoder_name(&self) -> String {
        self.capture.encoder_name()
    }

    fn needs_reopen(&self, max_size: (usize, usize)) -> bool {
        self.capture.scales() && fit_size(self.native_size, max_size) != self.capture.size()
    }

    fn set_rate(&mut self, max_fps: u32, kbps: i32) -> bool {
        let fps = shown_fps(u64::from(max_fps), self.display_hz) as i32;
        if self.capture.set_rate(fps, kbps) {
            self.fps = fps;
            true
        } else {
            false
        }
    }

    fn draw_pointer(&mut self, drawn: bool) {
        self.capture.draw_pointer(drawn);
    }

    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure> {
        let wait = frame_interval(self.fps as u32).min(Duration::from_millis(17));
        let pull = self.capture.next(keyframe, wait, &mut |unit| {
            pictures.push(Picture {
                data: unit.data.to_vec(),
                keyframe: unit.keyframe,
                captured_us: unit.captured_us,
                pointer: unit.pointer,
                shown_us: Some(unit.captured_us),
            });
        });
        // Asked after the capture, since the screen can change hands at any time,
        // and there and back between two captures. Even without a picture the
        // encoder can have one of the other desktop, which it would hand out later.
        if (self.stage != Stage::Ordinary
            || matches!(self.source.target, CaptureTarget::Drm { .. }))
            && !logind::can_show(&self.stage)
        {
            return Err(Failure::Changed("the screen changed hands".into()));
        }
        // Even where the capture itself goes on, as when another display is connected.
        let bounds = self.source.bounds;
        if self
            .place
            .as_mut()
            .is_some_and(|place| place.is_no_longer(bounds))
            || self.sign_in.as_ref().is_some_and(|layout| layout.changed())
        {
            return Err(Failure::Changed("the display has another place".into()));
        }
        match pull {
            Pull::Encoded | Pull::Idle => Ok(()),
            Pull::ScanoutChanged | Pull::RateRejected => {
                Err(Failure::Changed("the display or rate changed".into()))
            }
            ended => Err(Failure::Fatal(format!(
                "the capture failed ({ended:?}); the log has why"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another monitor can be primary when the capture reopens, and the
    /// same RandR output can have lost its connector information.
    #[test]
    fn the_monitor_that_was_shown_stays_for_as_long_as_it_is_there() {
        let output = |name: &str, primary, connector| x11::Output {
            name: name.into(),
            primary,
            connector,
            edid: Vec::new(),
            shown: Some(x11::Shown::default()),
        };
        let displays = |outputs| {
            let screen = x11::Outputs {
                outputs,
                nvidia: false,
            };
            Display::on_x11(screen, &[])
        };
        let shown = |outputs, target: &Target| {
            super::super::choose(displays(outputs), target, Failure::Dark(NONE))
                .unwrap()
                .name()
        };
        let panel = |primary, connector| output("eDP-1", primary, connector);
        let external = || output("DP-1", true, Some(95));
        let first = shown(
            vec![panel(true, Some(103)), output("DP-1", false, Some(95))],
            &Target::Automatic,
        );
        assert_eq!(first, "x11-eDP-1");
        let last = Target::LastX11(first.clone());
        // The viewer can also choose the panel by its listed ID when the
        // external monitor is primary.
        let listed = displays(vec![panel(false, Some(103))]).pop().unwrap();
        let chosen = Target::Wanted(listed.monitor_id().unwrap());
        for connector in [None, Some(103)] {
            for target in [&last, &chosen] {
                assert_eq!(
                    shown(vec![external(), panel(false, connector)], target),
                    first
                );
            }
        }
        assert_eq!(shown(vec![external()], &last), "x11-DP-1");
    }
}
