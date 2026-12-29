//! NVENC on the copies of the X screen that NVIDIA's driver draws.

use super::capture::{trampoline, Backend, CallbackState, KmsFailure, PacketCallback, Pull};
use super::x11::{PixmapEncoder, RawCursor, Wanted};
use crate::video::x11::{Pixmap, Screen};
use std::{
    ffi::{c_void, CString},
    os::raw::c_char,
    ptr,
};

extern "C" {
    fn x11_nvenc_new_encoder(
        pixmap: u32,
        pixmap_width: i32,
        pixmap_height: i32,
        width: i32,
        height: i32,
        encoder_name: *const c_char,
        framerate: i32,
        kbs: i32,
        gop: i32,
        failure: *mut i32,
    ) -> *mut c_void;
    fn x11_nvenc_set_rate(handle: *mut c_void, framerate: i32, kbs: i32) -> i32;
    fn x11_nvenc_next(
        handle: *mut c_void,
        cursor: *const RawCursor,
        pts_us: u64,
        callback: PacketCallback,
        obj: *const c_void,
        force_idr: i32,
    ) -> i32;
    fn x11_nvenc_destroy(handle: *mut c_void);
}

/// An encoder that has the pixmap as a texture.
pub(super) struct Nvenc {
    handle: *mut c_void,
    name: &'static str,
}

impl Nvenc {
    /// Opens a stream of `size` of the pixmap, which has to outlive the encoder.
    pub(super) fn open(
        screen: &Screen,
        pixmap: &Pixmap,
        (width, height): (usize, usize),
        wanted: Wanted,
    ) -> Result<Self, KmsFailure> {
        let name = Backend::Nvenc.encoder(wanted.codec);
        let c_name = CString::new(name).expect("encoder name has no NUL");
        let area = screen.shown().area;
        let mut failure = 0;
        // SAFETY: the pixmap has the size of the area and outlives the handle, as
        // the caller promises; the name is a C string.
        let handle = unsafe {
            x11_nvenc_new_encoder(
                pixmap.id,
                area.width as i32,
                area.height as i32,
                width as i32,
                height as i32,
                c_name.as_ptr(),
                wanted.framerate,
                wanted.kbps,
                wanted.gop,
                &mut failure,
            )
        };
        if handle.is_null() {
            return Err(KmsFailure::from_code(failure));
        }
        Ok(Self { handle, name })
    }
}

impl PixmapEncoder for Nvenc {
    fn name(&self) -> String {
        self.name.into()
    }

    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool {
        // SAFETY: the handle is live until drop.
        unsafe { x11_nvenc_set_rate(self.handle, framerate, kbps) == 0 }
    }

    fn encode(
        &mut self,
        cursor: Option<&RawCursor>,
        captured_us: u64,
        force_idr: bool,
        state: &mut CallbackState,
    ) -> Pull {
        // SAFETY: the handle is live until drop; the cursor's pixels, width *
        // height of them, and the callback's state outlive the call.
        Pull::from_code(unsafe {
            x11_nvenc_next(
                self.handle,
                cursor.map_or(ptr::null(), ptr::from_ref),
                captured_us,
                trampoline,
                ptr::from_mut(state) as *const c_void,
                force_idr.into(),
            )
        })
    }
}

impl Drop for Nvenc {
    fn drop(&mut self) {
        // SAFETY: the handle came from x11_nvenc_new_encoder and is used no
        // more.
        unsafe { x11_nvenc_destroy(self.handle) }
    }
}
