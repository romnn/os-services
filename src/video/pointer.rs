//! Where the streamed display is within the reach of the KVM's mouse.
//!
//! The KVM's mouse is absolute: it reports a position from 0 to
//! `POINTER_RANGE` on each axis, and an X server spreads that over the whole
//! desktop. A viewer sees one display, so with a second one beside it the
//! pointer goes to another place than the one the user points at. Each access
//! unit therefore says which positions reach the display that it shows, and a
//! viewer that knows the message spreads its pointer over these alone.
//!
//! The message is SEI user data, which decoders skip and which the KVM
//! forwards with the picture. So it always belongs to the picture that the
//! user sees, and nothing on the computer has to be put back later.

use super::display::{Area, CaptureTarget};
use crate::protocol::VideoCodec;
use crate::services::accessibility::on_x11;
use std::error::Error;
use x11rb::{
    connection::Connection,
    protocol::{
        randr::{self, ConnectionExt as _, NotifyMask},
        xproto::{AtomEnum, ConnectionExt as _},
        Event,
    },
    rust_connection::RustConnection,
};

/// The last position of the KVM's mouse on each axis.
const POINTER_RANGE: i64 = 32767;
/// Tells the message from other user data. Its value is random.
const POINTER_REACH: [u8; 16] = [
    0x6b, 0x1e, 0x0f, 0x5d, 0x52, 0xa7, 0x4c, 0x39, 0x9d, 0x84, 0x2f, 0xc6, 0x71, 0xe8, 0x3a, 0x95,
];

/// The first and the last position of the mouse that reach the display, from
/// left to right and from top to bottom.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Reach {
    x: (u16, u16),
    y: (u16, u16),
}

impl Reach {
    /// None for a display that is the whole desktop, which every position
    /// reaches, and for one outside it.
    fn new(area: Area, desktop: (u16, u16)) -> Option<Self> {
        let reach = Self {
            x: along(area.x, area.width, desktop.0)?,
            y: along(area.y, area.height, desktop.1)?,
        };
        let all = (0, POINTER_RANGE as u16);
        (reach != Self { x: all, y: all }).then_some(reach)
    }

    /// The SEI message, a NAL unit with its start code: the UUID, then the
    /// first and last position on x and on y, 16 bits each. The highest bit
    /// of each is set, so that no zero bytes follow each other, which would
    /// need emulation prevention.
    fn message(self, codec: VideoCodec) -> Vec<u8> {
        const USER_DATA_UNREGISTERED: u8 = 5;
        let mut unit = vec![0, 0, 0, 1];
        match codec {
            VideoCodec::H264 => unit.push(0x06),
            // A prefix SEI message of layer 0 and the lowest sub-layer.
            VideoCodec::H265 => unit.extend([0x4e, 0x01]),
        }
        unit.extend([USER_DATA_UNREGISTERED, POINTER_REACH.len() as u8 + 8]);
        unit.extend(POINTER_REACH);
        for position in [self.x.0, self.x.1, self.y.0, self.y.1] {
            unit.extend((position | 0x8000).to_be_bytes());
        }
        // The stop bit of the payload.
        unit.push(0x80);
        unit
    }
}

/// The positions that reach the pixels from `start` on, `length` of them, on
/// an axis of the desktop with `total` pixels. The X server puts position 0 on
/// the first pixel of the desktop and `POINTER_RANGE` on the last.
fn along(start: i32, length: u32, total: u16) -> Option<(u16, u16)> {
    let last_pixel = i64::from(total) - 1;
    let start = i64::from(start);
    let end = start + i64::from(length) - 1;
    if start < 0 || end < start || end > last_pixel {
        return None;
    }
    if last_pixel == 0 {
        return Some((0, POINTER_RANGE as u16));
    }
    // Rounded into the display: the edge must not reach the next one.
    let first = (start * POINTER_RANGE + last_pixel - 1) / last_pixel;
    let last = end * POINTER_RANGE / last_pixel;
    Some((first as u16, last as u16))
}

/// The place of a display on the X screen, and its changes.
pub struct Place {
    connection: RustConnection,
    root: u32,
    target: CaptureTarget,
    reach: Option<Reach>,
}

impl Place {
    /// None outside an X11 session, and when the X server cannot be asked.
    pub fn open(target: &CaptureTarget) -> Option<Self> {
        if !on_x11() {
            return None;
        }
        Self::follow(target)
            .inspect_err(|error| eprintln!("the place of the display is unknown: {error}"))
            .ok()
    }

    fn follow(target: &CaptureTarget) -> Result<Self, Box<dyn Error>> {
        let (connection, screen) = x11rb::connect(None)?;
        let root = connection.setup().roots[screen].root;
        connection.randr_query_version(1, 5)?.reply()?;
        // The server is asked for the changes before the place is read, so
        // that it tells every change that comes after the read.
        let changes = NotifyMask::SCREEN_CHANGE | NotifyMask::CRTC_CHANGE;
        connection.randr_select_input(root, changes)?;
        let mut place = Self {
            connection,
            root,
            target: target.clone(),
            reach: None,
        };
        place.read()?;
        Ok(place)
    }

    /// The message for the next access unit of `codec`; None when every
    /// position reaches the display, or its place is unknown.
    pub fn message(&mut self, codec: VideoCodec) -> Option<Vec<u8>> {
        if let Err(error) = self.take_changes() {
            eprintln!("the place of the display is unknown: {error}");
            self.reach = None;
        }
        self.reach.map(|reach| reach.message(codec))
    }

    fn take_changes(&mut self) -> Result<(), Box<dyn Error>> {
        let mut changed = false;
        while let Some(event) = self.connection.poll_for_event()? {
            changed |= matches!(
                event,
                Event::RandrNotify(_) | Event::RandrScreenChangeNotify(_)
            );
        }
        if changed {
            self.read()?;
        }
        Ok(())
    }

    fn read(&mut self) -> Result<(), Box<dyn Error>> {
        let desktop = self.connection.get_geometry(self.root)?.reply()?;
        let area = self.area()?;
        let reach = area.and_then(|area| Reach::new(area, (desktop.width, desktop.height)));
        if reach != self.reach {
            eprintln!("the KVM's mouse reaches the display at {reach:?}");
            self.reach = reach;
        }
        Ok(())
    }

    /// The part of the X screen that the display shows; None while it is off.
    fn area(&self) -> Result<Option<Area>, Box<dyn Error>> {
        let connection = &self.connection;
        let resources = connection
            .randr_get_screen_resources_current(self.root)?
            .reply()?;
        for &output in &resources.outputs {
            let info = connection
                .randr_get_output_info(output, resources.config_timestamp)?
                .reply()?;
            if info.crtc == x11rb::NONE || !self.is_target(output, &info.name)? {
                continue;
            }
            let crtc = connection
                .randr_get_crtc_info(info.crtc, resources.config_timestamp)?
                .reply()?;
            return Ok(Some(Area {
                x: crtc.x.into(),
                y: crtc.y.into(),
                width: crtc.width.into(),
                height: crtc.height.into(),
            }));
        }
        Ok(None)
    }

    fn is_target(&self, output: randr::Output, name: &[u8]) -> Result<bool, Box<dyn Error>> {
        match &self.target {
            CaptureTarget::X11 { output } => Ok(name == output.as_bytes()),
            CaptureTarget::Drm { connector, .. } => {
                let property = self.connection.intern_atom(false, b"CONNECTOR_ID")?;
                let property = property.reply()?.atom;
                let id = self
                    .connection
                    .randr_get_output_property(output, property, AtomEnum::ANY, 0, 1, false, false)?
                    .reply()?;
                let id = <[u8; 4]>::try_from(id.data.as_slice()).map(u32::from_ne_bytes);
                Ok(id.ok() == Some(*connector))
            }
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

    /// The pixel that the X server gives a position.
    fn pixel(position: u16, total: u16) -> i64 {
        let last_pixel = i64::from(total) - 1;
        (i64::from(position) * last_pixel + POINTER_RANGE / 2) / POINTER_RANGE
    }

    #[test]
    fn the_edges_of_a_display_are_its_first_and_last_pixel() {
        let desktop = (3840, 1080);
        let left = Reach::new(area(0, 0, 1920, 1080), desktop).unwrap();
        assert_eq!(pixel(left.x.0, desktop.0), 0);
        assert_eq!(pixel(left.x.1, desktop.0), 1919);
        assert_eq!(left.y, (0, 32767));
        let right = Reach::new(area(1920, 0, 1920, 1080), desktop).unwrap();
        assert_eq!(pixel(right.x.0, desktop.0), 1920);
        assert_eq!(pixel(right.x.1, desktop.0), 3839);
    }

    #[test]
    fn a_display_that_is_the_whole_desktop_needs_no_message() {
        assert_eq!(Reach::new(area(0, 0, 3840, 2160), (3840, 2160)), None);
        // The place and the desktop were read around a change.
        assert_eq!(Reach::new(area(1920, 0, 1920, 1080), (1920, 1080)), None);
    }

    #[test]
    fn the_message_is_sei_user_data_without_a_start_code_inside() {
        let reach = Reach {
            x: (0, 16379),
            y: (0, 32767),
        };
        let body = [
            &[0x05, 24][..],
            &POINTER_REACH,
            &[0x80, 0x00, 0xbf, 0xfb, 0x80, 0x00, 0xff, 0xff, 0x80],
        ]
        .concat();
        let h264 = reach.message(VideoCodec::H264);
        assert_eq!(h264, [&[0, 0, 0, 1, 0x06][..], &body].concat());
        let h265 = reach.message(VideoCodec::H265);
        assert_eq!(h265, [&[0, 0, 0, 1, 0x4e, 0x01][..], &body].concat());
        assert!(!body.windows(2).any(|bytes| bytes == [0, 0]));
    }
}
