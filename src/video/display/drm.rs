//! DRM displays, enumerated through the native KMS capture bridge.

use crate::video::kms::KmsFailure;
use std::{
    collections::BTreeSet,
    ffi::{CStr, CString},
    os::raw::c_char,
};

/// `drmtap_display` in the native bridge.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawDisplay {
    crtc: u32,
    connector: u32,
    name: [u8; 32],
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    refresh_hz: u32,
    active: i32,
}

extern "C" {
    /// How many displays the card has, or the negative code of a `KmsFailure`.
    fn kms_list_displays(device: *const c_char, out: *mut RawDisplay, count: i32) -> i32;
}

pub struct Display {
    card: String,
    output: String,
    raw: RawDisplay,
}

/// The cards that can have a display. One without a connector, such as a GPU
/// whose driver only renders, cannot be asked for any.
fn cards() -> Vec<String> {
    let entries = std::fs::read_dir("/sys/class/drm").into_iter().flatten();
    let names = entries.flatten().map(|entry| entry.file_name());
    // A connector is called after its card, as in card0-HDMI-A-1.
    let cards = names.filter_map(|name| Some(name.to_str()?.split_once('-')?.0.to_owned()));
    cards.collect::<BTreeSet<_>>().into_iter().collect()
}

impl Display {
    /// The displays of all cards, and why those of a card are missing. It opens only
    /// those cards that `may_open` allows.
    pub fn all(mut may_open: impl FnMut(&str) -> bool) -> (Vec<Self>, Option<KmsFailure>) {
        let mut displays = Vec::new();
        let cards = cards();
        let mut failure = cards.is_empty().then_some(KmsFailure::DeviceUnavailable);
        for name in cards {
            let device = format!("/dev/dri/{name}");
            if !may_open(&device) {
                continue;
            }
            let device = CString::new(device).unwrap();
            let mut outputs = [RawDisplay::default(); 64];
            let count = unsafe {
                kms_list_displays(device.as_ptr(), outputs.as_mut_ptr(), outputs.len() as i32)
            };
            if count < 0 {
                failure = Some(KmsFailure::from_code(-count));
            }
            for raw in outputs.into_iter().take(count.max(0) as usize) {
                // The bridge terminates every name; skip one that is not.
                let Ok(output) = CStr::from_bytes_until_nul(&raw.name) else {
                    continue;
                };
                displays.push(Self {
                    card: name.clone(),
                    output: output.to_string_lossy().into_owned(),
                    raw,
                });
            }
        }
        displays.sort_by_key(Self::name);
        (displays, failure)
    }

    pub fn name(&self) -> String {
        format!("{}-{}", self.card, self.output)
    }
    pub fn width(&self) -> usize {
        self.raw.width as usize
    }
    pub fn height(&self) -> usize {
        self.raw.height as usize
    }
    pub fn refresh_hz(&self) -> u32 {
        self.raw.refresh_hz
    }
    pub fn origin(&self) -> (i32, i32) {
        (self.raw.x as i32, self.raw.y as i32)
    }
    pub fn is_online(&self) -> bool {
        self.raw.active != 0 && self.raw.width != 0 && self.raw.height != 0
    }
    pub fn is_primary(&self) -> bool {
        self.origin() == (0, 0)
    }
    pub fn device(&self) -> String {
        format!("/dev/dri/{}", self.card)
    }
    pub fn connector(&self) -> u32 {
        self.raw.connector
    }
}
