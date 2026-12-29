//! Where a picture lies in the desktop. An X11 capture knows the area it
//! copied. Only the Wayland compositor knows where it put a scanout.

use crate::direct::input::{Bounds, ANSWER_LOOK, ANSWER_TIMEOUT};
use crate::video::{
    display::Area,
    kms::{Orientation, PrimaryPlane},
    wayland,
};
use std::{sync::Weak, thread, time::Instant};
use wayland_client::protocol::wl_output::Transform;

// The connector's DRM panel orientation names the edge at the top of the case.
const NORMAL: u32 = 0;
const BOTTOM_UP: u32 = 1;
const LEFT_UP: u32 = 2;
const RIGHT_UP: u32 = 3;

// The bits of the DRM plane's rotation property.
const ROTATE_0: u32 = 1;
const ROTATE_90: u32 = 2;
const ROTATE_180: u32 = 4;
const ROTATE_270: u32 = 8;
const REFLECT_X: u32 = 16;
const REFLECT_Y: u32 = 32;

/// Both capture and input follow the compositor and the plane that scans
/// out this capture. Closing the capture retires the plane for input too.
pub struct Place {
    desktop: wayland::Place,
    plane: Weak<PrimaryPlane>,
}

impl Place {
    pub fn follow(name: &str, plane: Weak<PrimaryPlane>) -> Option<Self> {
        Some(Self {
            desktop: wayland::Place::follow(name)?,
            plane,
        })
    }

    pub fn answered(&self) -> bool {
        self.desktop.answered()
    }

    /// In the positions of a mouse that a compositor spreads over all displays.
    pub fn bounds(&mut self) -> Option<Bounds> {
        let mapping = self.desktop.mapping()?;
        let orientation = self.plane.upgrade()?.orientation();
        Bounds::on_wayland(mapping, self.desktop.transform_space.remaining(orientation))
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

    /// Whether a position in the picture now points somewhere else.
    pub fn is_no_longer(&mut self, bounds: Option<Bounds>) -> bool {
        let now = self.bounds();
        self.answered() && now != bounds
    }
}

impl Bounds {
    /// In the pixels of the X screen.
    pub fn on_the_x_screen(area: Area) -> Self {
        Self::new((area.x, area.y), (area.width as i32, area.height as i32))
    }

    /// The positions of the absolute mouse along each axis of the framebuffer.
    pub fn on_wayland(mapping: wayland::Mapping, orientation: Orientation) -> Option<Self> {
        // GNOME has a barrier on the edge between two displays, beside its
        // top bar. It holds a pointer that is right there.
        let along =
            |(first, last): (u16, u16)| (i32::from(first) + i32::from(first > 0), last.into());
        let horizontal = along(mapping.reach.x);
        let vertical = along(mapping.reach.y);
        let reverse = |(first, last)| (last, first);

        // Wayland flips the desktop left to right before turning it counterclockwise
        // for the scanout. A click travels the other way, from scanout to desktop.
        let (mut x, mut y, mut transposed) = match mapping.transform {
            Transform::Normal => (horizontal, vertical, false),
            Transform::_90 => (vertical, reverse(horizontal), true),
            Transform::_180 => (reverse(horizontal), reverse(vertical), false),
            Transform::_270 => (reverse(vertical), horizontal, true),
            Transform::Flipped => (reverse(horizontal), vertical, false),
            Transform::Flipped90 => (vertical, horizontal, true),
            Transform::Flipped180 => (horizontal, reverse(vertical), false),
            Transform::Flipped270 => (reverse(vertical), reverse(horizontal), true),
            _ => return None,
        };
        // A panel with its left edge up is mounted a quarter turn clockwise.
        let mount = match orientation.panel {
            NORMAL => ROTATE_0,
            BOTTOM_UP => ROTATE_180,
            LEFT_UP => ROTATE_270,
            RIGHT_UP => ROTATE_90,
            _ => return None,
        };
        // Trace the axis ranges back through the panel and the primary plane
        // to the framebuffer the viewer sees. DRM reflects before rotating.
        for turn in [mount, orientation.plane & !(REFLECT_X | REFLECT_Y)] {
            (x, y, transposed) = match turn {
                ROTATE_0 => (x, y, transposed),
                ROTATE_90 => (reverse(y), x, !transposed),
                ROTATE_180 => (reverse(x), reverse(y), transposed),
                ROTATE_270 => (y, reverse(x), !transposed),
                _ => return None,
            };
        }
        if orientation.plane & REFLECT_X != 0 {
            x = reverse(x);
        }
        if orientation.plane & REFLECT_Y != 0 {
            y = reverse(y);
        }
        let (width, height) = mapping.size;
        Some(Self {
            x,
            y,
            transposed,
            size: (width as i32, height as i32),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{direct::input::QUARTERS, video::message::Reach};

    /// The viewer's quarter starts at a different position on each axis.
    fn corners(bounds: Bounds) -> [(i32, i32); 4] {
        let click = |x, y| bounds.position(QUARTERS[1], x, y);
        [
            click(16384, 0),
            click(32767, 0),
            click(16384, 16383),
            click(32767, 16383),
        ]
    }

    #[test]
    fn clicks_account_for_the_mounting_of_the_panel() {
        let desktop = [(0, 0), (32767, 0), (0, 32767), (32767, 32767)];
        use Transform::{Flipped, Normal, _270, _90};
        for (session, panel, transform, correction, order) in [
            // KWin reports Normal when turning the tablet cancels the mounting.
            ("KDE", RIGHT_UP, Normal, ROTATE_0, [0, 1, 2, 3]),
            // Mutter reports the quarter turn that cancels the same mounting.
            ("Pantheon", RIGHT_UP, _90, ROTATE_0, [0, 1, 2, 3]),
            ("KDE", RIGHT_UP, _270, ROTATE_270, [2, 0, 3, 1]),
            ("GNOME", BOTTOM_UP, Normal, ROTATE_180, [3, 2, 1, 0]),
            ("GNOME", LEFT_UP, Normal, ROTATE_90, [1, 3, 0, 2]),
            ("ubuntu:GNOME", RIGHT_UP, Normal, ROTATE_270, [2, 0, 3, 1]),
            (
                "GNOME",
                LEFT_UP,
                Flipped,
                ROTATE_90 | REFLECT_X,
                [0, 2, 1, 3],
            ),
        ] {
            let actual = |plane| {
                let mapping = wayland::Mapping {
                    reach: Reach::ALL,
                    size: (1920, 1080),
                    transform,
                };
                let orientation =
                    wayland::TransformSpace::of(session).remaining(Orientation { panel, plane });
                corners(Bounds::on_wayland(mapping, orientation).unwrap())
            };
            // Only a correction drawn in software is in the captured picture.
            assert_eq!(actual(ROTATE_0), order.map(|index| desktop[index]));
            assert_eq!(actual(correction), desktop);
        }
    }

    /// A 4K monitor beside another display, at 100%, 150% and 200%.
    #[test]
    fn clicks_hit_the_corners_of_the_picture_at_every_scale() {
        for (long, short) in [(3840, 2160), (2560, 1440), (1920, 1080)] {
            let landscape = [
                (Transform::Normal, ROTATE_0, [0, 1, 2, 3]),
                (Transform::_180, ROTATE_180, [3, 2, 1, 0]),
                (Transform::Flipped, ROTATE_0 | REFLECT_X, [1, 0, 3, 2]),
                (Transform::Flipped180, ROTATE_0 | REFLECT_Y, [2, 3, 0, 1]),
            ];
            let portrait = [
                (Transform::_90, ROTATE_90, [1, 3, 0, 2]),
                (Transform::_270, ROTATE_270, [2, 0, 3, 1]),
                (Transform::Flipped90, ROTATE_90 | REFLECT_X, [0, 2, 1, 3]),
                (Transform::Flipped270, ROTATE_270 | REFLECT_X, [3, 1, 2, 0]),
            ];
            for (width, height, transforms) in [(long, short, landscape), (short, long, portrait)] {
                let display = Area {
                    x: 1920,
                    y: 0,
                    width,
                    height,
                };
                let desktop = Area {
                    x: 0,
                    width: 1920 + width,
                    ..display
                };
                let (right, bottom) = (desktop.width as i32 - 1, height as i32 - 1);
                let pixels = [(1920, 0), (right, 0), (1920, bottom), (right, bottom)];
                assert_eq!(corners(Bounds::on_the_x_screen(display)), pixels);

                let reach = Reach::new(display, desktop).unwrap();
                for (transform, hardware, order) in transforms {
                    let actual = |plane| {
                        let mapping = wayland::Mapping {
                            reach,
                            size: (width, height),
                            transform,
                        };
                        let orientation = Orientation {
                            panel: NORMAL,
                            plane,
                        };
                        let bounds = Bounds::on_wayland(mapping, orientation).unwrap();
                        corners(bounds).map(|(x, y)| {
                            (x * desktop.width as i32 / 32768, y * height as i32 / 32768)
                        })
                    };
                    // When the compositor drew the turn, the viewer sees it.
                    // When the plane does it, the viewer sees the desktop as is.
                    assert_eq!(
                        actual(ROTATE_0),
                        order.map(|index| pixels[index]),
                        "{transform:?}"
                    );
                    assert_eq!(actual(hardware), pixels, "{transform:?}");
                }
            }
        }
    }
}
