//! The displays of Linux: the DRM connectors, enumerated through the native
//! KMS capture bridge, or those of NVIDIA's X server, which leaves every
//! connector without a picture.

use super::edid_monitor_name;
use crate::video::x11;
use std::{
    ffi::{CStr, CString},
    io,
    os::raw::c_char,
};

/// `drmtap_display` in the native bridge.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawDisplay {
    crtc: u32,
    connector: u32,
    name: [c_char; 32],
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    refresh_hz: u32,
    active: i32,
}

extern "C" {
    fn kms_list_displays(device: *const c_char, out: *mut RawDisplay, count: i32) -> i32;
}

/// Where capture finds the picture of a display.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CaptureTarget {
    /// The scanout of a DRM connector; connector 0 is the first of the card.
    Drm { device: String, connector: u32 },
    /// The part of the X screen that the output with this RandR name shows.
    X11 { output: String },
}

/// A rectangle of the desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

pub struct Display {
    name: String,
    /// The size of the picture; zero while the display shows none.
    size: (u32, u32),
    /// What it shows of the desktop. A fractional scale makes it larger than
    /// the picture.
    area: Area,
    primary: bool,
    /// The monitor's name in its EDID.
    monitor: Option<String>,
    target: CaptureTarget,
}

impl Display {
    pub fn all() -> io::Result<Vec<Self>> {
        let mut displays = Self::connectors()?;
        if !displays.iter().any(Self::is_online) {
            // An X server that does not answer has no displays to offer; the
            // probe logs why.
            if let Ok(Some(outputs)) = x11::outputs() {
                displays = outputs.into_iter().map(Self::from_x11).collect();
            }
        }
        displays.sort_by_key(Self::name);
        Ok(displays)
    }

    fn from_x11(output: x11::Output) -> Self {
        Self {
            name: format!("x11-{}", output.name),
            size: output.size,
            area: output.area,
            primary: output.primary,
            monitor: edid_monitor_name(&output.edid),
            target: CaptureTarget::X11 {
                output: output.name,
            },
        }
    }

    fn from_connector(card: &str, output: &str, raw: RawDisplay) -> Self {
        let name = format!("{card}-{output}");
        let size = if raw.active == 0 {
            (0, 0)
        } else {
            (raw.width, raw.height)
        };
        let edid = std::fs::read(format!("/sys/class/drm/{name}/edid")).unwrap_or_default();
        Self {
            size,
            area: Area {
                x: raw.x as i32,
                y: raw.y as i32,
                width: size.0,
                height: size.1,
            },
            primary: (raw.x, raw.y) == (0, 0),
            monitor: edid_monitor_name(&edid),
            target: CaptureTarget::Drm {
                device: format!("/dev/dri/{card}"),
                connector: raw.connector,
            },
            name,
        }
    }

    fn connectors() -> io::Result<Vec<Self>> {
        let mut displays = Vec::new();
        for entry in std::fs::read_dir("/sys/class/drm")? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if !name
                .strip_prefix("card")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
            {
                continue;
            }
            let device = CString::new(format!("/dev/dri/{name}")).unwrap();
            let mut outputs = [RawDisplay::default(); 64];
            let count = unsafe {
                kms_list_displays(device.as_ptr(), outputs.as_mut_ptr(), outputs.len() as i32)
            };
            for raw in outputs.into_iter().take(count.max(0) as usize) {
                // The bridge terminates every name; skip one that is not.
                let bytes = raw.name.map(|c| c as u8);
                let Ok(output) = CStr::from_bytes_until_nul(&bytes) else {
                    continue;
                };
                displays.push(Self::from_connector(&name, &output.to_string_lossy(), raw));
            }
        }
        Ok(displays)
    }

    pub fn name(&self) -> String {
        self.name.clone()
    }
    pub fn width(&self) -> usize {
        self.size.0 as usize
    }
    pub fn height(&self) -> usize {
        self.size.1 as usize
    }
    pub fn origin(&self) -> (i32, i32) {
        (self.area.x, self.area.y)
    }
    pub fn area(&self) -> Area {
        self.area
    }
    pub fn is_online(&self) -> bool {
        self.size.0 != 0 && self.size.1 != 0
    }
    pub fn is_primary(&self) -> bool {
        self.primary
    }
    pub fn monitor(&self) -> Option<&str> {
        self.monitor.as_deref()
    }
    pub fn target(&self) -> &CaptureTarget {
        &self.target
    }
    /// The DRM connector id; None for an output of the X server.
    pub fn connector(&self) -> Option<u32> {
        match &self.target {
            CaptureTarget::Drm { connector, .. } => Some(*connector),
            CaptureTarget::X11 { .. } => None,
        }
    }
}
