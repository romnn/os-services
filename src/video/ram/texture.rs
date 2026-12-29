//! NV12 textures from the encoder's D3D11 frame pool.

use super::ffmpeg::RawEncoder;
use crate::video::{display::Com, nv12::Nv12Layout};
use std::{ffi::c_void, io, ptr, sync::Arc};
use winapi::um::d3d11::{ID3D11Device, ID3D11Texture2D};

extern "C" {
    fn ipkvm_encoder_pool(encoder: *mut RawEncoder, device: *mut *mut ID3D11Device) -> *mut c_void;
    fn ipkvm_lock_device(pool: *mut c_void);
    fn ipkvm_unlock_device(pool: *mut c_void);
    fn ipkvm_texture(pool: *mut c_void, texture: *mut *mut ID3D11Texture2D) -> *mut c_void;
    fn ipkvm_read_texture(frame: *const c_void, pixels: *mut u8, size: usize) -> i32;
    fn av_buffer_unref(buffer: *mut *mut c_void);
    fn av_frame_free(frame: *mut *mut c_void);
}

/// A reference to the pool that survives the encoder when capture ends last.
pub struct Pool {
    frames: *mut c_void,
    device: *mut ID3D11Device,
}

// SAFETY: FFmpeg's pool is thread-safe. Capture takes its own device
// reference and uses the same context lock as uploads and snapshots.
unsafe impl Send for Pool {}
// SAFETY: The pool is immutable after opening and hands out exclusive frames.
unsafe impl Sync for Pool {}

impl Pool {
    pub(super) fn new(encoder: *mut RawEncoder) -> Option<Arc<Self>> {
        let mut device = ptr::null_mut();
        // SAFETY: The open encoder lends its device for the lifetime of the pool.
        let frames = unsafe { ipkvm_encoder_pool(encoder, &mut device) };
        (!frames.is_null()).then(|| Arc::new(Self { frames, device }))
    }

    /// DXGI and FFmpeg transfers share the immediate context. The lock
    /// stays on the calling thread, including on an early return.
    pub(super) fn with_lock<T>(pool: Option<&Self>, capture: impl FnOnce() -> T) -> T {
        struct Lock<'a>(&'a Pool);

        impl Drop for Lock<'_> {
            fn drop(&mut self) {
                // SAFETY: The guard holds the pool that supplied this lock.
                unsafe { ipkvm_unlock_device(self.0.frames) };
            }
        }

        let Some(pool) = pool else {
            return capture();
        };
        // SAFETY: The pool keeps the device and its lock alive.
        unsafe { ipkvm_lock_device(pool.frames) };
        let _lock = Lock(pool);
        capture()
    }

    pub(super) fn device(&self) -> Com<ID3D11Device> {
        // SAFETY: The pool owns the device and Com takes this extra reference.
        unsafe { (*self.device).AddRef() };
        Com::new(self.device).unwrap()
    }

    pub(super) fn take(&self) -> io::Result<Texture> {
        let mut texture = ptr::null_mut();
        // SAFETY: The pool lives through the call and each frame retains it.
        let frame = unsafe { ipkvm_texture(self.frames, &mut texture) };
        if frame.is_null() {
            return Err(io::Error::other("no D3D11 frame available"));
        }
        Ok(Texture { frame, texture })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: The reference returned by ipkvm_encoder_pool belongs to us.
        unsafe { av_buffer_unref(&mut self.frames) };
    }
}

/// One AVFrame owns the texture until the last repeat or snapshot lets it go.
pub struct Texture {
    frame: *mut c_void,
    texture: *mut ID3D11Texture2D,
}

// SAFETY: An owned frame can be released on either thread through FFmpeg.
unsafe impl Send for Texture {}
// SAFETY: Only exclusive access permits drawing. Encoding clones the frame
// header and snapshots only read the texture.
unsafe impl Sync for Texture {}

impl Texture {
    pub(super) fn output(&mut self) -> *mut ID3D11Texture2D {
        self.texture
    }

    pub(super) fn frame(&self) -> *const c_void {
        self.frame
    }

    pub(super) fn snapshot(&self, layout: Nv12Layout) -> Option<Vec<u8>> {
        let mut bytes = vec![0; layout.buffer_len()];
        // SAFETY: The transfer checks the destination size and only borrows
        // the packed rows until it completes.
        let result = unsafe { ipkvm_read_texture(self.frame, bytes.as_mut_ptr(), bytes.len()) };
        (result >= 0).then_some(bytes)
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        // SAFETY: This is the unique AVFrame returned by ipkvm_texture.
        unsafe { av_frame_free(&mut self.frame) };
    }
}
