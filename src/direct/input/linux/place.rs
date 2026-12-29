//! Where the desktop has a display, for the capture, which ends when that changes.

use crate::direct::input::Bounds;
use crate::services::accessibility::on_x11;
use crate::video::{
    display::{Area, CaptureTarget},
    wayland, x11,
};
use std::{
    error::Error,
    thread,
    time::{Duration, Instant},
};
use x11rb::{connection::Connection as _, protocol::Event, rust_connection::RustConnection};

/// How long to wait for the compositor's first answer, and how often to look for it.
/// It comes in a few milliseconds unless the compositor hangs.
const ANSWER_TIMEOUT: Duration = Duration::from_millis(500);
const ANSWER_LOOK: Duration = Duration::from_millis(2);

/// Follows the place of one display.
pub enum Place {
    X11(Box<RustConnection>, x11::Place),
    Wayland(wayland::Place),
}

impl Place {
    /// None without a desktop that has the display.
    pub fn follow(name: &str, target: &CaptureTarget) -> Option<Self> {
        if !on_x11() {
            return wayland::Place::follow(name).map(Self::Wayland);
        }
        let place = Self::follow_on_x11(target);
        place.unwrap_or_else(|error| {
            eprintln!("direct: the X server does not say where {name} is: {error}");
            None
        })
    }

    fn follow_on_x11(target: &CaptureTarget) -> Result<Option<Self>, Box<dyn Error>> {
        let (connection, screen) = x11rb::connect(None)?;
        let root = connection.setup().roots[screen].root;
        let place = x11::Place::follow(&connection, root, target)?;
        Ok(place.map(|place| Self::X11(Box::new(connection), place)))
    }

    /// Where the display is, once the desktop has said so.
    pub fn wait(&mut self) -> Option<Bounds> {
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        loop {
            let bounds = self.bounds();
            if self.answered() || Instant::now() >= deadline {
                return bounds;
            }
            thread::sleep(ANSWER_LOOK);
        }
    }

    /// Whether the display is somewhere else now.
    pub fn is_no_longer(&mut self, bounds: Option<Bounds>) -> bool {
        let now = self.bounds();
        self.answered() && now != bounds
    }

    fn answered(&self) -> bool {
        match self {
            Self::X11(..) => true,
            Self::Wayland(place) => place.answered(),
        }
    }

    fn bounds(&mut self) -> Option<Bounds> {
        match self {
            Self::X11(connection, place) => {
                while let Some(event) = connection.poll_for_event().ok()? {
                    if let Event::RandrNotify(event) = event {
                        place.take(&event);
                    }
                }
                place.area(connection).ok()?.map(on_the_x_screen)
            }
            Self::Wayland(place) => on_wayland(place),
        }
    }
}

/// In the pixels of the X screen.
pub fn on_the_x_screen(area: Area) -> Bounds {
    Bounds::new((area.x, area.y), (area.width as i32, area.height as i32))
}

/// In the positions of a mouse that a compositor spreads over all displays.
pub fn on_wayland(place: &mut wayland::Place) -> Option<Bounds> {
    // GNOME has a barrier on the edge between two displays, beside its
    // top bar. It holds a pointer that is right there.
    let along = |(first, last): (u16, u16)| (i32::from(first) + i32::from(first > 0), last.into());
    place.reach().map(|reach| Bounds {
        x: along(reach.x),
        y: along(reach.y),
    })
}
