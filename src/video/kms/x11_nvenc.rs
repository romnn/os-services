//! The capture under NVIDIA's X server: copies of the X screen
//! (`video::x11`), encoded with NVENC on the GPU that drew them.

use super::capture::{
    trampoline, Backend, CallbackState, Capture, KmsFailure, PacketCallback, Pull, Rate,
};
use crate::protocol::VideoCodec;
use crate::video::x11::{Cursor, Screen};
use std::{
    ffi::{c_void, CString},
    os::raw::c_char,
    ptr, thread,
    time::{Duration, Instant},
};

/// `drmtap_cursor_info` in the native code.
#[repr(C)]
struct RawCursor {
    x: i32,
    y: i32,
    hot_x: i32,
    hot_y: i32,
    width: u32,
    height: u32,
    pixels: *const u32,
    visible: i32,
    private: *mut c_void,
}

impl RawCursor {
    /// Borrows the pixels of `cursor`. No cursor is an invisible one.
    fn new(cursor: Option<Cursor>) -> Self {
        let mut raw = Self {
            x: 0,
            y: 0,
            hot_x: 0,
            hot_y: 0,
            width: 0,
            height: 0,
            pixels: ptr::null(),
            visible: 0,
            private: ptr::null_mut(),
        };
        if let Some(cursor) = cursor {
            (raw.x, raw.y) = (cursor.x, cursor.y);
            (raw.width, raw.height) = (cursor.width, cursor.height);
            raw.pixels = cursor.pixels.as_ptr();
            raw.visible = 1;
        }
        raw
    }
}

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
    fn x11_nvenc_encode(
        handle: *mut c_void,
        cursor: *const RawCursor,
        pts_us: u64,
        callback: PacketCallback,
        obj: *const c_void,
        force_idr: i32,
    ) -> i32;
    fn x11_nvenc_snapshot(
        handle: *mut c_void,
        cursor: *const RawCursor,
        out: *mut u8,
        len: usize,
    ) -> i32;
    fn kms_nvenc_set_rate(handle: *mut c_void, framerate: i32, kbs: i32) -> i32;
    fn kms_nvenc_destroy(handle: *mut c_void);
}

/// An open capture of one display of the X screen, and its encoder.
pub struct X11Encoder {
    screen: Screen,
    handle: *mut c_void,
    encoder: &'static str,
    /// The time from one copy to the next.
    period: Duration,
    next_copy: Instant,
}

// The handle is used only from the worker thread that owns the pipeline.
unsafe impl Send for X11Encoder {}

impl X11Encoder {
    /// Opens the display with this RandR name.
    pub fn new(output: &str, codec: VideoCodec, rate: Rate, gop: i32) -> Result<Self, KmsFailure> {
        let screen = Screen::open(output)
            .map_err(|error| {
                eprintln!("X11 capture of {output} would not open: {error}");
                KmsFailure::PipelineFailed
            })?
            .ok_or(KmsFailure::NoScanout)?;
        let encoder = Backend::Nvenc.encoder(codec);
        let name = CString::new(encoder).expect("encoder name has no NUL");
        let (width, height) = screen.output().size;
        let (area_width, area_height) = screen.output().area;
        let framerate = shown_fps(rate.fps, screen.output().refresh_hz);
        let mut failure = 0;
        // SAFETY: the pixmap has the size of the area and lives as long as
        // `screen`, which outlives the handle; the name is a C string.
        let handle = unsafe {
            x11_nvenc_new_encoder(
                screen.pixmap(),
                area_width.into(),
                area_height.into(),
                width as i32,
                height as i32,
                name.as_ptr(),
                framerate,
                rate.kbps,
                gop,
                &mut failure,
            )
        };
        if handle.is_null() {
            return Err(KmsFailure::from_code(failure));
        }
        Ok(Self {
            screen,
            handle,
            encoder,
            period: Duration::from_secs(1) / framerate as u32,
            next_copy: Instant::now(),
        })
    }

    /// Sleeps until the next copy is due. A late copy does not make the next
    /// ones follow faster.
    fn wait(&mut self) {
        thread::sleep(self.next_copy.saturating_duration_since(Instant::now()));
        self.next_copy = (self.next_copy + self.period).max(Instant::now());
    }
}

/// The frame rate of a stream: a display shows no more pictures than its
/// refresh rate, and copies between two of them would be the same.
fn shown_fps(wanted: i32, refresh_hz: u32) -> i32 {
    match refresh_hz {
        0 => wanted,
        refresh_hz => wanted.min(refresh_hz as i32),
    }
}

/// The time of the capture on the clock of the native captures, which is
/// CLOCK_MONOTONIC.
fn now_us() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1_000
}

impl Capture for X11Encoder {
    fn size(&self) -> (u32, u32) {
        self.screen.output().size
    }

    fn encoder_name(&self) -> String {
        self.encoder.into()
    }

    fn set_rate(&mut self, rate: Rate) -> bool {
        let framerate = shown_fps(rate.fps, self.screen.output().refresh_hz);
        // SAFETY: the handle is live until drop.
        unsafe { kms_nvenc_set_rate(self.handle, framerate, rate.kbps) == 0 }
    }

    fn next(&mut self, force_idr: bool, callback: &mut dyn FnMut(&[u8], bool, u64)) -> Pull {
        self.wait();
        match self.screen.copy() {
            Ok(true) => {}
            Ok(false) => return Pull::ScanoutChanged,
            Err(error) => {
                eprintln!("the X screen could not be copied: {error}");
                return Pull::GrabFailed;
            }
        }
        let cursor = RawCursor::new(self.screen.cursor());
        let mut state = CallbackState { callback };
        // SAFETY: the handle is live until drop, and the cursor's pixels and
        // the callback's state outlive the call.
        let code = unsafe {
            x11_nvenc_encode(
                self.handle,
                &cursor,
                now_us(),
                trampoline,
                &mut state as *mut CallbackState as *const c_void,
                force_idr.into(),
            )
        };
        Pull::from_code(code)
    }

    fn snapshot_size(&self) -> (usize, usize) {
        let (width, height) = self.size();
        (width as usize, height as usize)
    }

    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>> {
        match self.screen.copy() {
            Ok(true) => {}
            // The next pull finds the change.
            Ok(false) => return None,
            Err(error) => {
                eprintln!("the X screen could not be copied: {error}");
                return None;
            }
        }
        let (width, height) = self.snapshot_size();
        let mut pixels = vec![0; width * height * 4];
        let cursor = RawCursor::new(self.screen.cursor().filter(|_| pointer));
        // SAFETY: the handle is live until drop, the cursor's pixels outlive
        // the call, and `pixels` has the length given.
        let code =
            unsafe { x11_nvenc_snapshot(self.handle, &cursor, pixels.as_mut_ptr(), pixels.len()) };
        (code == 0).then_some(pixels)
    }
}

impl Drop for X11Encoder {
    fn drop(&mut self) {
        // SAFETY: the handle came from x11_nvenc_new_encoder and is used no
        // more.
        unsafe { kms_nvenc_destroy(self.handle) }
    }
}

#[cfg(test)]
mod tests {
    use super::shown_fps;

    #[test]
    fn a_stream_has_no_more_frames_than_its_display() {
        assert_eq!(shown_fps(120, 60), 60);
        assert_eq!(shown_fps(30, 60), 30);
        // A mode that names no refresh rate limits nothing.
        assert_eq!(shown_fps(120, 0), 120);
    }
}
