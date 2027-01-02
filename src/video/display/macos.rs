//! macOS displays, named by their CGDirectDisplayID and sized in pixels.

use super::BUILT_IN;
use core_foundation::{
    base::{CFType, TCFType},
    dictionary::{CFDictionary, CFDictionaryRef},
    string::CFString,
    uuid::{CFUUIDCreateString, CFUUIDRef, CFUUID},
};
use core_graphics::display::{CGDirectDisplayID, CGDisplay};
use std::{ffi::c_void, io, mem, ptr, sync::OnceLock};

extern "C" {
    fn CGGetOnlineDisplayList(
        max_displays: u32,
        displays: *mut CGDirectDisplayID,
        count: *mut u32,
    ) -> i32;
    fn CGDisplayIsOnline(display: CGDirectDisplayID) -> u32;
    fn CGDisplayCreateUUIDFromDisplayID(display: CGDirectDisplayID) -> CFUUIDRef;
}

/// What macOS knows the monitor by from one connection to the next, unlike its number.
fn uuid(id: CGDirectDisplayID) -> Option<String> {
    // SAFETY: a call that returns an object gives it to the caller, or null.
    unsafe {
        let uuid = CGDisplayCreateUUIDFromDisplayID(id);
        if uuid.is_null() {
            return None;
        }
        let uuid = CFUUID::wrap_under_create_rule(uuid);
        let text = CFUUIDCreateString(ptr::null(), uuid.as_concrete_TypeRef());
        (!text.is_null()).then(|| CFString::wrap_under_create_rule(text).to_string())
    }
}

/// The monitor name that macOS shows for the display, which is the name in
/// its EDID. CoreGraphics does not give it, and NSScreen lists only one
/// display of a set of mirrors, so it comes from CoreDisplay's description
/// of the display. That call is not in the macOS SDK, so it is looked up
/// when the program runs. On a system without it, no display has a name.
pub fn monitor_name(id: CGDirectDisplayID) -> Option<String> {
    type CreateInfo = unsafe extern "C" fn(CGDirectDisplayID) -> CFDictionaryRef;
    static CREATE_INFO: OnceLock<Option<CreateInfo>> = OnceLock::new();
    let create_info = (*CREATE_INFO.get_or_init(|| unsafe {
        let framework = libc::dlopen(
            c"/System/Library/Frameworks/CoreDisplay.framework/CoreDisplay".as_ptr(),
            libc::RTLD_LAZY,
        );
        if framework.is_null() {
            return None;
        }
        let symbol = libc::dlsym(
            framework,
            c"CoreDisplay_DisplayCreateInfoDictionary".as_ptr(),
        );
        (!symbol.is_null()).then(|| mem::transmute::<*mut c_void, CreateInfo>(symbol))
    }))?;
    let info = unsafe { create_info(id) };
    if info.is_null() {
        return None;
    }
    let info: CFDictionary<CFString, CFType> =
        unsafe { CFDictionary::wrap_under_create_rule(info) };
    // The description has the name one time for each language. A name
    // from an EDID is the same text in all of them.
    let names = info
        .find(CFString::from_static_string("DisplayProductName"))?
        .downcast::<CFDictionary>()?;
    let (_, names) = names.get_keys_and_values();
    let name = unsafe { CFType::wrap_under_get_rule(*names.first()?) };
    Some(name.downcast::<CFString>()?.to_string())
}

pub struct Display(CGDirectDisplayID);

impl From<CGDirectDisplayID> for Display {
    fn from(id: CGDirectDisplayID) -> Self {
        Self(id)
    }
}

impl Display {
    pub fn all() -> io::Result<Vec<Self>> {
        let mut ids = [0; 32];
        let mut count = 0;
        let error =
            unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
        if error != 0 {
            return Err(io::Error::other(format!(
                "CGGetOnlineDisplayList failed: {error}"
            )));
        }
        Ok(ids[..count as usize].iter().map(|&id| Self(id)).collect())
    }

    pub fn id(&self) -> CGDirectDisplayID {
        self.0
    }

    pub fn name(&self) -> String {
        self.0.to_string()
    }

    /// The width in the desktop in pixels, which is twice that in points on a
    /// Retina mode, and the height of the mode while the display is rotated.
    pub fn width(&self) -> usize {
        self.pixels(CGDisplay::new(self.0).bounds().size.width)
    }

    pub fn height(&self) -> usize {
        self.pixels(CGDisplay::new(self.0).bounds().size.height)
    }

    fn pixels(&self, points: f64) -> usize {
        let mode = CGDisplay::new(self.0).display_mode();
        let scale = mode.map_or(1.0, |mode| mode.pixel_width() as f64 / mode.width() as f64);
        (points * scale).round() as usize
    }

    pub fn refresh_hz(&self) -> u32 {
        let mode = CGDisplay::new(self.0).display_mode();
        mode.map_or(0, |mode| mode.refresh_rate().round() as u32)
    }

    pub fn origin(&self) -> (i32, i32) {
        let origin = CGDisplay::new(self.0).bounds().origin;
        (origin.x as i32, origin.y as i32)
    }

    pub fn is_online(&self) -> bool {
        unsafe { CGDisplayIsOnline(self.0) != 0 }
    }

    pub fn is_primary(&self) -> bool {
        CGDisplay::new(self.0).is_main()
    }

    /// Whether it shows the picture of another display.
    pub fn is_mirror(&self) -> bool {
        CGDisplay::new(self.0).mirrors_display() != 0
    }

    pub fn monitor_id(&self) -> Option<String> {
        uuid(self.0)
    }

    pub fn title(&self) -> String {
        if CGDisplay::new(self.0).is_builtin() {
            return BUILT_IN.into();
        }
        monitor_name(self.0)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "Display".into())
    }
}
