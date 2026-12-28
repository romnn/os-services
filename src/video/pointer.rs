//! Which positions of the KVM's mouse reach the display that is shown.
//!
//! The KVM's mouse is absolute: it reports a position from 0 to 32767 on each
//! axis, and the desktop spreads that over all of its displays. A viewer sees
//! one of them, so its pointer goes to another place than the one the user
//! points at. Each access unit therefore names the positions that reach the
//! display it shows (`video::message`), and a viewer that knows the message
//! spreads its pointer over these alone.

use super::{display::Area, message::Reach};

/// How many positions the KVM's mouse has on each axis.
const POSITIONS: i64 = 1 << 15;
impl Reach {
    /// None for a display that is not inside the desktop.
    pub fn new(display: Area, desktop: Area) -> Option<Self> {
        let along = |start: i32, length: u32, origin: i32, total: u32| {
            let start = i64::from(start) - i64::from(origin);
            let (end, total) = (start + i64::from(length), i64::from(total));
            if start < 0 || end <= start || end > total {
                return None;
            }
            // The first position that reaches a pixel. A desktop gives
            // position p the pixel p * total / POSITIONS, rounded down.
            let first = |pixel: i64| (pixel * POSITIONS + total - 1) / total;
            Some((first(start) as u16, (first(end) - 1) as u16))
        };
        Some(Self {
            x: along(display.x, display.width, desktop.x, desktop.width)?,
            y: along(display.y, display.height, desktop.y, desktop.height)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: i32, y: i32, width: u32, height: u32) -> Area {
        Area {
            x,
            y,
            width,
            height,
        }
    }

    /// Two displays of 1920x1080 side by side. In a virtual machine with
    /// these, Xorg put position 8192 on pixel 960, 16379 on 1919 and 16388 on
    /// 1920.
    #[test]
    fn two_equal_displays_share_the_positions() {
        let desktop = area(0, 0, 3840, 1080);
        let left = Reach::new(area(0, 0, 1920, 1080), desktop).unwrap();
        assert_eq!((left.x, left.y), ((0, 16383), (0, 32767)));
        let right = Reach::new(area(1920, 0, 1920, 1080), desktop).unwrap();
        assert_eq!((right.x, right.y), ((16384, 32767), (0, 32767)));
    }

    #[test]
    fn the_desktop_can_start_anywhere() {
        // A display above the first one, which is at 0,0.
        let desktop = area(0, -1440, 2560, 2520);
        let below = Reach::new(area(320, 0, 1920, 1080), desktop).unwrap();
        assert_eq!((below.x, below.y), ((4096, 28671), (18725, 32767)));
    }

    #[test]
    fn every_position_reaches_a_display_that_is_the_whole_desktop() {
        let whole = area(0, 0, 3840, 2160);
        assert_eq!(Reach::new(whole, whole), Some(Reach::ALL));
    }

    #[test]
    fn a_display_outside_the_desktop_has_no_reach() {
        // The display and the desktop were read around a change.
        let desktop = area(0, 0, 1920, 1080);
        assert_eq!(Reach::new(area(1920, 0, 1920, 1080), desktop), None);
        assert_eq!(Reach::new(area(0, 0, 0, 0), desktop), None);
    }
}
