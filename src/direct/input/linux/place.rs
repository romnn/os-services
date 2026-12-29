//! Where a picture lies in the desktop. An X11 capture knows the area it
//! copied. Only the Wayland compositor knows where it put a scanout.

use crate::direct::input::{Bounds, ANSWER_LOOK, ANSWER_TIMEOUT};
use crate::video::{display::Area, wayland};
use std::{thread, time::Instant};

/// Follows a scanout while the compositor can move it.
pub struct Place(wayland::Place);

impl Place {
    pub fn follow(name: &str) -> Option<Self> {
        wayland::Place::follow(name).map(Self)
    }

    /// Where the display is, once the desktop has said so.
    pub fn wait(&mut self) -> Option<Bounds> {
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        loop {
            let bounds = on_wayland(&mut self.0);
            if self.0.answered() || Instant::now() >= deadline {
                return bounds;
            }
            thread::sleep(ANSWER_LOOK);
        }
    }

    /// Whether the display is somewhere else now.
    pub fn is_no_longer(&mut self, bounds: Option<Bounds>) -> bool {
        let now = on_wayland(&mut self.0);
        self.0.answered() && now != bounds
    }

    /// Once the compositor has answered, missing bounds mean that the mouse
    /// cannot reach this display.
    pub fn answered(&self) -> bool {
        self.0.answered()
    }
}

impl Bounds {
    /// In the pixels of the X screen.
    pub fn on_the_x_screen(area: Area) -> Self {
        Self::new((area.x, area.y), (area.width as i32, area.height as i32))
    }
}

/// In the positions of a mouse that a compositor spreads over all displays.
pub fn on_wayland(place: &mut wayland::Place) -> Option<Bounds> {
    // GNOME has a barrier on the edge between two displays, beside its
    // top bar. It holds a pointer that is right there.
    let along = |(first, last): (u16, u16)| (i32::from(first) + i32::from(first > 0), last.into());
    let (reach, size) = place.reach().zip(place.size())?;
    Some(Bounds {
        x: along(reach.x),
        y: along(reach.y),
        size: (size.0 as i32, size.1 as i32),
    })
}
