//! Which positions of the KVM's mouse reach the display that is shown.
//!
//! The KVM's mouse is absolute: it reports a position from 0 to 32767 on each
//! axis, and the desktop spreads that over all of its displays. A viewer sees
//! one of them, so its pointer goes to another place than the one the user
//! points at. Each access unit therefore names the positions that reach the
//! display it shows, and a viewer that knows the message spreads its pointer
//! over these alone. PROTOCOL.md describes the message.

use super::annex_b::before_picture;
use super::display::{Area, CaptureTarget};
use super::{wayland, x11};
use crate::protocol::VideoCodec;
use crate::services::accessibility::on_x11;
use std::error::Error;

/// How many positions the KVM's mouse has on each axis.
const POSITIONS: i64 = 1 << 15;
/// Tells the message from other user data. Its value is random.
const UUID: [u8; 16] = [
    0x6b, 0x1e, 0x0f, 0x5d, 0x52, 0xa7, 0x4c, 0x39, 0x9d, 0x84, 0x2f, 0xc6, 0x71, 0xe8, 0x3a, 0x95,
];

/// Every position there is.
const ALL: (u16, u16) = (0, (POSITIONS - 1) as u16);

/// A display in its desktop.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reach {
    pub display: Area,
    /// The first and the last position that reach the display, from left to
    /// right and from top to bottom.
    pub x: (u16, u16),
    pub y: (u16, u16),
}

impl Reach {
    /// None for a display that is not inside the desktop.
    pub fn new(display: Area, desktop: Area) -> Option<Self> {
        let along = |start: i32, length: u32, origin: i32, total: u32| {
            let start = i64::from(start) - i64::from(origin);
            let (end, total) = (start + i64::from(length), i64::from(total));
            if start < 0 || end <= start || end > total {
                return None;
            }
            // A desktop puts position p at p * total / POSITIONS. The edge
            // between two displays counts as neither: GNOME has a barrier on
            // it beside its top bar, and holds a pointer that is right there.
            let first = match start {
                0 => 0,
                _ => start * POSITIONS / total + 1,
            };
            let last = (end * POSITIONS - 1) / total;
            Some((first as u16, last as u16))
        };
        Some(Self {
            display,
            x: along(display.x, display.width, desktop.x, desktop.width)?,
            y: along(display.y, display.height, desktop.y, desktop.height)?,
        })
    }

    /// `unit` with the message in front of its picture. None for one that
    /// has no picture, and for a display that every position reaches.
    pub fn mark(self, codec: VideoCodec, unit: &[u8]) -> Option<Vec<u8>> {
        const USER_DATA_UNREGISTERED: u8 = 5;
        if (self.x, self.y) == (ALL, ALL) {
            return None;
        }
        // The encoder's own units before the picture stay the first ones: a
        // delimiter and a buffering period have to be.
        let (head, picture) = unit.split_at(before_picture(codec, unit)?);
        let start = &[0, 0, 0, 1];
        let header: &[u8] = match codec {
            VideoCodec::H264 => &[0x06],
            // A prefix SEI message of layer 0 and the lowest sub-layer.
            VideoCodec::H265 => &[0x4e, 0x01],
        };
        // The highest bit of each position is set, so that no two zero bytes
        // follow each other, which would need emulation prevention.
        let positions = [self.x.0, self.x.1, self.y.0, self.y.1];
        let positions = positions.map(|position| (position | 0x8000).to_be_bytes());
        let positions = positions.as_flattened();
        let payload = &[USER_DATA_UNREGISTERED, (UUID.len() + positions.len()) as u8];
        // Its stop bit ends the message.
        let stop = &[0x80];
        let parts = [
            head, start, header, payload, &UUID, positions, stop, picture,
        ];
        Some(parts.concat())
    }
}

/// Follows the place of a display whose capture does not know it.
pub enum Place {
    Wayland(wayland::Place),
    X11(Box<x11::Place>),
}

impl Place {
    /// None for an output of the X screen, whose copies come with their
    /// reach, and where no desktop tells the place.
    pub fn follow(display: &str, target: &CaptureTarget) -> Option<Self> {
        match target {
            CaptureTarget::X11 { .. } => None,
            CaptureTarget::Drm { connector, .. } if on_x11() => {
                x11::Place::follow(*connector).map(|place| Self::X11(Box::new(place)))
            }
            CaptureTarget::Drm { .. } => wayland::Place::follow(display).map(Self::Wayland),
        }
    }

    /// Waits until the desktop has told the place, so that there is a reach if
    /// the display has any.
    pub fn wait(&mut self) -> Result<(), Box<dyn Error>> {
        match self {
            Self::Wayland(place) => Ok(place.wait()?),
            // This one asked before there was a place to follow.
            Self::X11(_) => Ok(()),
        }
    }

    /// None while the place is not known.
    pub fn reach(&mut self) -> Option<Reach> {
        match self {
            Self::Wayland(place) => place.reach(),
            Self::X11(place) => place.reach(),
        }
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
    /// 1920. Position 16384 is their edge.
    #[test]
    fn two_equal_displays_share_the_positions() {
        let desktop = area(0, 0, 3840, 1080);
        let left = Reach::new(area(0, 0, 1920, 1080), desktop).unwrap();
        assert_eq!((left.x, left.y), ((0, 16383), (0, 32767)));
        let right = Reach::new(area(1920, 0, 1920, 1080), desktop).unwrap();
        assert_eq!((right.x, right.y), ((16385, 32767), (0, 32767)));
    }

    #[test]
    fn the_desktop_can_start_anywhere() {
        // A display above the first one, which is at 0,0.
        let desktop = area(0, -1440, 2560, 2520);
        let below = Reach::new(area(320, 0, 1920, 1080), desktop).unwrap();
        assert_eq!((below.x, below.y), ((4097, 28671), (18725, 32767)));
    }

    #[test]
    fn a_display_that_is_the_whole_desktop_needs_no_message() {
        let whole = area(0, 0, 3840, 2160);
        let reach = Reach::new(whole, whole).unwrap();
        assert_eq!((reach.x, reach.y), (ALL, ALL));
        let slice = [0, 0, 1, 0x65, 0x88];
        assert_eq!(reach.mark(VideoCodec::H264, &slice), None);
    }

    #[test]
    fn a_display_outside_the_desktop_has_no_reach() {
        // The display and the desktop were read around a change.
        let desktop = area(0, 0, 1920, 1080);
        assert_eq!(Reach::new(area(1920, 0, 1920, 1080), desktop), None);
        assert_eq!(Reach::new(area(0, 0, 0, 0), desktop), None);
    }

    #[test]
    fn the_message_comes_right_before_the_picture() {
        let reach = Reach::new(area(0, 0, 1920, 1080), area(0, 0, 3840, 1080)).unwrap();
        let positions = [0x80, 0x00, 0xbf, 0xff, 0x80, 0x00, 0xff, 0xff, 0x80];
        // A delimiter, a buffering period and a slice of H.264.
        let head = [0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x06, 0x00, 0x01, 0x80];
        let slice = [0, 0, 1, 0x65, 0x88];
        let marked = reach.mark(VideoCodec::H264, &[&head[..], &slice].concat());
        let message = [&[0, 0, 0, 1, 0x06, 5, 24][..], &UUID, &positions].concat();
        assert_eq!(marked, Some([&head[..], &message, &slice].concat()));

        let slice = [0, 0, 0, 1, 0x26, 0x01, 0xaf];
        let marked = reach.mark(VideoCodec::H265, &slice);
        let message = [&[0, 0, 0, 1, 0x4e, 0x01, 5, 24][..], &UUID, &positions].concat();
        assert_eq!(marked, Some([&message[..], &slice].concat()));

        // Parameter sets alone.
        assert_eq!(reach.mark(VideoCodec::H264, &[0, 0, 1, 0x67, 0x42]), None);
    }
}
