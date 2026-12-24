//! The displays of Linux: DRM connectors, enumerated through the native KMS
//! capture bridge, or the displays of NVIDIA's X server, which shows nothing
//! on them.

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

pub struct Display(Kind);

enum Kind {
    Drm {
        card: String,
        output: String,
        raw: RawDisplay,
    },
    X11(x11::Output),
}

impl Display {
    pub fn all() -> io::Result<Vec<Self>> {
        let mut displays = match x11::outputs() {
            Ok(Some(outputs)) => outputs
                .into_iter()
                .map(|output| Self(Kind::X11(output)))
                .collect(),
            Ok(None) => Self::connectors()?,
            Err(error) => return Err(io::Error::other(format!("the X server: {error}"))),
        };
        displays.sort_by_key(Self::name);
        Ok(displays)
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
                displays.push(Self(Kind::Drm {
                    card: name.clone(),
                    output: output.to_string_lossy().into_owned(),
                    raw,
                }));
            }
        }
        Ok(displays)
    }

    pub fn name(&self) -> String {
        match &self.0 {
            Kind::Drm { card, output, .. } => format!("{card}-{output}"),
            Kind::X11(output) => format!("x11-{}", output.name),
        }
    }
    pub fn width(&self) -> usize {
        match &self.0 {
            Kind::Drm { raw, .. } => raw.width as usize,
            Kind::X11(output) => output.size.0 as usize,
        }
    }
    pub fn height(&self) -> usize {
        match &self.0 {
            Kind::Drm { raw, .. } => raw.height as usize,
            Kind::X11(output) => output.size.1 as usize,
        }
    }
    pub fn origin(&self) -> (i32, i32) {
        match &self.0 {
            Kind::Drm { raw, .. } => (raw.x as i32, raw.y as i32),
            Kind::X11(output) => (output.origin.0.into(), output.origin.1.into()),
        }
    }
    pub fn is_online(&self) -> bool {
        match &self.0 {
            Kind::Drm { raw, .. } => raw.active != 0 && raw.width != 0 && raw.height != 0,
            // X lists the displays that show a picture.
            Kind::X11(_) => true,
        }
    }
    pub fn is_primary(&self) -> bool {
        self.origin() == (0, 0)
    }
    /// The DRM card; None for a display of the X server.
    pub fn device(&self) -> Option<String> {
        match &self.0 {
            Kind::Drm { card, .. } => Some(format!("/dev/dri/{card}")),
            Kind::X11(_) => None,
        }
    }
    /// The DRM connector id; None for a display of the X server.
    pub fn connector(&self) -> Option<u32> {
        match &self.0 {
            Kind::Drm { raw, .. } => Some(raw.connector),
            Kind::X11(_) => None,
        }
    }
    /// The name RandR gives a display of the X server; None for a connector.
    pub fn x11_output(&self) -> Option<&str> {
        match &self.0 {
            Kind::Drm { .. } => None,
            Kind::X11(output) => Some(&output.name),
        }
    }
    /// The EDID of the monitor; empty when it is not known.
    pub fn edid(&self) -> Vec<u8> {
        match &self.0 {
            Kind::Drm { .. } => {
                std::fs::read(format!("/sys/class/drm/{}/edid", self.name())).unwrap_or_default()
            }
            Kind::X11(output) => output.edid.clone(),
        }
    }
}
