//! The capture under NVIDIA's X server: copies of the X screen
//! (`video::x11`), encoded with NVENC on the GPU that drew them.

use super::capture::{trampoline, Backend, CallbackState, KmsFailure, PacketCallback, Pull};
use super::target::{AccessUnit, Capture};
use crate::protocol::VideoCodec;
use crate::video::{display::Area, fit_advertised, x11::Screen};
use std::{
    ffi::{c_void, CString},
    os::raw::c_char,
    ptr, thread,
    time::{Duration, Instant},
};

/// `X11Cursor` in the native pipeline: a cursor to draw on a copy.
#[repr(C)]
struct RawCursor {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    pixels: *const u32,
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
    fn x11_nvenc_set_rate(handle: *mut c_void, framerate: i32, kbs: i32) -> i32;
    fn x11_nvenc_next(
        handle: *mut c_void,
        cursor: *const RawCursor,
        pts_us: u64,
        callback: PacketCallback,
        obj: *const c_void,
        force_idr: i32,
    ) -> i32;
    fn x11_nvenc_snapshot(handle: *mut c_void, cursor: *const RawCursor, out: *mut u8) -> i32;
    fn x11_nvenc_destroy(handle: *mut c_void);
}

/// An open capture of one output of the X screen, and its encoder.
pub struct X11Encoder {
    screen: Screen,
    /// The size of the stream.
    size: (usize, usize),
    handle: *mut c_void,
    encoder: &'static str,
    /// The time from one copy to the next.
    period: Duration,
    next_copy: Instant,
}

impl X11Encoder {
    /// Opens the output with this RandR name.
    pub fn new(
        output: &str,
        codec: VideoCodec,
        framerate: i32,
        kbps: i32,
        gop: i32,
    ) -> Result<Self, KmsFailure> {
        let screen = Screen::open(output)
            .map_err(|error| {
                eprintln!("X11 capture of {output} would not open: {error}");
                KmsFailure::PipelineFailed
            })?
            .ok_or(KmsFailure::NoScanout)?;
        let encoder = Backend::Nvenc.encoder(codec);
        let name = CString::new(encoder).expect("encoder name has no NUL");
        let shown = screen.shown();
        let (width, height) = shown.size;
        let size = fit_advertised((width as usize, height as usize));
        let framerate = shown_fps(framerate, shown.refresh_hz);
        let mut failure = 0;
        // SAFETY: the pixmap has the size of the area and lives as long as
        // `screen`, which outlives the handle; the name is a C string.
        let handle = unsafe {
            x11_nvenc_new_encoder(
                screen.pixmap(),
                shown.area.width as i32,
                shown.area.height as i32,
                size.0 as i32,
                size.1 as i32,
                name.as_ptr(),
                framerate,
                kbps,
                gop,
                &mut failure,
            )
        };
        if handle.is_null() {
            return Err(KmsFailure::from_code(failure));
        }
        Ok(Self {
            screen,
            size,
            handle,
            encoder,
            period: Duration::from_secs(1) / framerate as u32,
            next_copy: Instant::now(),
        })
    }

    /// Waits until the next copy is due, or the screen changes: a change just
    /// after a copy would wait for nearly a whole period. A copy comes early
    /// by a period at most, which keeps the rate. A late one does not make the
    /// next ones follow faster.
    fn wait(&mut self) -> Result<(), Pull> {
        let left = self.next_copy.saturating_duration_since(Instant::now());
        thread::sleep(left.saturating_sub(self.period));
        self.screen.wait_until(self.next_copy).map_err(|error| {
            eprintln!("the X screen could not be watched: {error}");
            Pull::GrabFailed
        })?;
        self.next_copy = (self.next_copy + self.period).max(Instant::now());
        Ok(())
    }

    /// Copies the screen, and gives the cursor to draw on the copy: none
    /// unless `pointer` is true.
    fn copy(&mut self, pointer: bool) -> Result<Option<RawCursor>, Pull> {
        match self.screen.copy() {
            Ok(true) => {}
            Ok(false) => return Err(Pull::ScanoutChanged),
            Err(error) => {
                eprintln!("the X screen could not be copied: {error}");
                return Err(Pull::GrabFailed);
            }
        }
        let cursor = self.screen.cursor().filter(|_| pointer);
        Ok(cursor.map(|cursor| RawCursor {
            x: cursor.x,
            y: cursor.y,
            width: cursor.width,
            height: cursor.height,
            pixels: cursor.pixels.as_ptr(),
        }))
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
    fn size(&self) -> (usize, usize) {
        self.size
    }

    fn encoder_name(&self) -> String {
        self.encoder.into()
    }

    fn area(&self) -> Option<Area> {
        Some(self.screen.shown().area)
    }

    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool {
        let framerate = shown_fps(framerate, self.screen.shown().refresh_hz);
        // SAFETY: the handle is live until drop.
        unsafe { x11_nvenc_set_rate(self.handle, framerate, kbps) == 0 }
    }

    fn next(&mut self, force_idr: bool, callback: &mut dyn FnMut(AccessUnit<'_>)) -> Pull {
        if let Err(pull) = self.wait() {
            return pull;
        }
        let captured_us = now_us();
        let cursor = match self.copy(true) {
            Ok(cursor) => cursor,
            Err(pull) => return pull,
        };
        let reach = self.screen.reach();
        let mut state = CallbackState { callback, reach };
        // SAFETY: the handle is live until drop; the cursor's pixels, width *
        // height of them, and the callback's state outlive the call.
        let code = unsafe {
            x11_nvenc_next(
                self.handle,
                cursor.as_ref().map_or(ptr::null(), ptr::from_ref),
                captured_us,
                trampoline,
                &mut state as *mut CallbackState as *const c_void,
                force_idr.into(),
            )
        };
        Pull::from_code(code)
    }

    fn snapshot_size(&self) -> (usize, usize) {
        self.size
    }

    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>> {
        let cursor = self.copy(pointer).ok()?;
        let mut pixels = vec![0; self.size.0 * self.size.1 * 4];
        // SAFETY: the handle is live until drop; the cursor's pixels, width *
        // height of them, outlive the call, and `pixels` holds 4 bytes for
        // each pixel of the stream.
        let code = unsafe {
            x11_nvenc_snapshot(
                self.handle,
                cursor.as_ref().map_or(ptr::null(), ptr::from_ref),
                pixels.as_mut_ptr(),
            )
        };
        (code == 0).then_some(pixels)
    }
}

impl Drop for X11Encoder {
    fn drop(&mut self) {
        // SAFETY: the handle came from x11_nvenc_new_encoder and is used no
        // more.
        unsafe { x11_nvenc_destroy(self.handle) }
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
