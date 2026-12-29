//! VAAPI on the copies of the X screen that every other driver than NVIDIA's
//! draws. The X server shares the memory of the pixmap, and EGL reads it for the
//! encoder of a scanout.

use super::capture::{
    kms_vaapi_destroy, kms_vaapi_encoder_name, kms_vaapi_set_rate, trampoline, Backend,
    CallbackState, KmsFailure, PacketCallback, Pull,
};
use super::x11::{PixmapEncoder, RawCursor, Wanted};
use crate::video::x11::Buffer;
use std::{
    ffi::{c_void, CStr, CString},
    os::raw::c_char,
    ptr,
};

/// The most planes of a pixmap.
const PLANES: usize = 4;

/// `X11Buffer` in the native pipeline.
#[repr(C)]
struct RawBuffer {
    device: i32,
    width: u32,
    height: u32,
    depth: u32,
    planes: u32,
    dma_bufs: [i32; PLANES],
    strides: [u32; PLANES],
    offsets: [u32; PLANES],
    modifier: u64,
}

impl RawBuffer {
    /// None for a buffer with too many planes.
    fn of(buffer: &Buffer) -> Option<Self> {
        fn four<T: Copy + Default>(values: &[T]) -> Option<[T; PLANES]> {
            let mut all = [T::default(); PLANES];
            all.get_mut(..values.len())?.copy_from_slice(values);
            Some(all)
        }
        let dma_bufs = buffer.dma_bufs();
        Some(Self {
            device: buffer.device(),
            width: buffer.width,
            height: buffer.height,
            depth: buffer.depth.into(),
            planes: dma_bufs.len() as u32,
            dma_bufs: four(&dma_bufs)?,
            strides: four(&buffer.strides)?,
            offsets: four(&buffer.offsets)?,
            modifier: buffer.modifier,
        })
    }
}

extern "C" {
    fn x11_vaapi_new_encoder(
        buffer: *const RawBuffer,
        width: i32,
        height: i32,
        encoder_name: *const c_char,
        framerate: i32,
        kbs: i32,
        gop: i32,
        failure: *mut i32,
    ) -> *mut c_void;
    fn x11_vaapi_next(
        handle: *mut c_void,
        buffer: *const RawBuffer,
        cursor: *const RawCursor,
        pts_us: u64,
        callback: PacketCallback,
        obj: *const c_void,
        force_idr: i32,
    ) -> i32;
}

/// An encoder that reads the memory of the pixmap for each picture. On a GPU
/// without an H.264 encoder, that converts the picture and OpenH264 encodes it.
pub(super) struct Vaapi {
    handle: *mut c_void,
    buffer: RawBuffer,
    /// Keeps the file descriptors open that `buffer` names.
    _shared: Buffer,
}

impl Vaapi {
    /// Opens a stream of `size` of the pixmap with this memory, and converts what
    /// it holds once, to see that the GPU can.
    pub(super) fn open(
        shared: Buffer,
        (width, height): (usize, usize),
        wanted: Wanted,
    ) -> Result<Self, KmsFailure> {
        let buffer = RawBuffer::of(&shared).ok_or(KmsFailure::FormatUnsupported)?;
        let name = Backend::Vaapi.encoder(wanted.codec);
        let name = CString::new(name).expect("encoder name has no NUL");
        let mut failure = 0;
        // SAFETY: the buffer is open during the call, which keeps nothing of it,
        // and the name is a C string.
        let handle = unsafe {
            x11_vaapi_new_encoder(
                &buffer,
                width as i32,
                height as i32,
                name.as_ptr(),
                wanted.framerate,
                wanted.kbps,
                wanted.gop,
                &mut failure,
            )
        };
        if handle.is_null() {
            return Err(KmsFailure::from_code(failure));
        }
        Ok(Self {
            handle,
            buffer,
            _shared: shared,
        })
    }
}

impl PixmapEncoder for Vaapi {
    fn name(&self) -> String {
        // SAFETY: the handle is live until drop, and the name a C string of it.
        let name = unsafe { CStr::from_ptr(kms_vaapi_encoder_name(self.handle)) };
        name.to_string_lossy().into_owned()
    }

    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool {
        // SAFETY: the handle is live until drop.
        unsafe { kms_vaapi_set_rate(self.handle, framerate, kbps) == 0 }
    }

    fn encode(
        &mut self,
        cursor: Option<&RawCursor>,
        captured_us: u64,
        force_idr: bool,
        state: &mut CallbackState,
    ) -> Pull {
        // SAFETY: the handle is live until drop; the buffer, the cursor's pixels,
        // width * height of them, and the callback's state outlive the call.
        Pull::from_code(unsafe {
            x11_vaapi_next(
                self.handle,
                &self.buffer,
                cursor.map_or(ptr::null(), ptr::from_ref),
                captured_us,
                trampoline,
                ptr::from_mut(state) as *const c_void,
                force_idr.into(),
            )
        })
    }
}

impl Drop for Vaapi {
    fn drop(&mut self) {
        // SAFETY: the handle came from x11_vaapi_new_encoder and is used no more.
        unsafe { kms_vaapi_destroy(self.handle) }
    }
}
