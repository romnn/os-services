//! Capture and encoding on the CPU, for a display whose GPU has no encoder
//! that takes its scanout. Most virtual machines have such a one.
//!
//! A picture costs a good part of the processor here, so what does not change
//! is not encoded.

use super::capture::{KmsFailure, Pull};
use super::pace::Pace;
use super::target::{AccessUnit, Capture};
use crate::video::{
    clock::now_us,
    openh264::{self, OpenH264, MOST_FPS},
    schedule::Slot,
};
use std::{
    ffi::{c_void, CString},
    os::raw::c_char,
    ptr, slice, thread,
    time::{Duration, Instant},
};
use yuv::{
    bgra_to_yuv420, YuvChromaSubsampling, YuvConversionMode, YuvPlanarImageMut, YuvRange,
    YuvStandardMatrix,
};

/// How long a screen has not changed when it is read less often, and the time
/// from one read to the next then.
const REST_AFTER: Duration = Duration::from_secs(1);
const REST_PERIOD: Duration = Duration::from_millis(50);
/// The time from one look for a change to the next.
const LOOK_PERIOD: Duration = Duration::from_millis(1);

extern "C" {
    fn kms_memory_open(
        device: *const c_char,
        connector_id: u32,
        width: *mut i32,
        height: *mut i32,
        watched: *mut i32,
        failure: *mut i32,
    ) -> *mut c_void;
    fn kms_memory_changed(handle: *mut c_void) -> i32;
    fn kms_memory_read(handle: *mut c_void, pixels: *mut *const u8) -> i32;
    fn kms_memory_snapshot(handle: *mut c_void, out: *mut u8, len: usize, pointer: i32) -> i32;
    fn kms_memory_close(handle: *mut c_void);
}

/// The scanout of a DRM connector, read into memory.
struct Scanout {
    handle: *mut c_void,
    width: usize,
    height: usize,
    /// Whether the kernel can tell of a change.
    watched: bool,
}

impl Scanout {
    fn open(device: &str, connector: u32) -> Result<Self, KmsFailure> {
        let device = CString::new(device).expect("device path has no NUL");
        let (mut width, mut height, mut watched, mut failure) = (0, 0, 0, 0);
        // SAFETY: the device is a C string, and the rest are places to write
        // to.
        let handle = unsafe {
            kms_memory_open(
                device.as_ptr(),
                connector,
                &mut width,
                &mut height,
                &mut watched,
                &mut failure,
            )
        };
        if handle.is_null() {
            return Err(KmsFailure::from_code(failure));
        }
        Ok(Self {
            handle,
            width: width as usize,
            height: height as usize,
            watched: watched != 0,
        })
    }

    /// Waits until the display changes, from `start` on and until `deadline`
    /// at the latest, and tells whether it did.
    fn change_between(&mut self, start: Instant, deadline: Instant) -> bool {
        let rest = start.saturating_duration_since(Instant::now());
        if !rest.is_zero() {
            thread::sleep(rest);
            // Discard the changes until now, so that a second draw of the same
            // refresh does not delay the read of the next one.
            self.changed();
        }
        loop {
            if self.changed() {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            thread::sleep(if self.watched {
                left.min(LOOK_PERIOD)
            } else {
                left
            });
        }
    }

    /// Whether the kernel tells of a change since the last call.
    fn changed(&mut self) -> bool {
        // SAFETY: the handle is live until drop.
        unsafe { kms_memory_changed(self.handle) != 0 }
    }

    /// Reads what the display shows now. `Pull::Encoded` comes with a picture
    /// that is not the last one, in XRGB8888 rows without a gap, and
    /// `Pull::Idle` when nothing changed.
    fn read(&mut self) -> (Pull, &[u8]) {
        let mut pixels = ptr::null();
        // SAFETY: the handle is live until drop.
        let pull = Pull::from_code(unsafe { kms_memory_read(self.handle, &mut pixels) });
        if pull != Pull::Encoded {
            return (pull, &[]);
        }
        // SAFETY: the picture has this size, and stays as it is until the next
        // read, which needs `self` again.
        let picture = unsafe { slice::from_raw_parts(pixels, self.width * self.height * 4) };
        (pull, picture)
    }

    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>> {
        let mut out = vec![0; self.width * self.height * 4];
        // SAFETY: the handle is live until drop, and writes no more than the
        // length of `out`.
        let code = unsafe {
            kms_memory_snapshot(self.handle, out.as_mut_ptr(), out.len(), pointer.into())
        };
        (code == 0).then_some(out)
    }
}

impl Drop for Scanout {
    fn drop(&mut self) {
        // SAFETY: the handle came from kms_memory_open and is used no more.
        unsafe { kms_memory_close(self.handle) }
    }
}

/// An open capture of a scanout, and its encoder.
pub struct SoftwareEncoder {
    scanout: Scanout,
    /// The last picture, as the encoder takes it.
    planes: YuvPlanarImageMut<'static, u8>,
    encoder: OpenH264,
    pace: Pace,
    /// When the screen last changed.
    changed: Instant,
}

impl SoftwareEncoder {
    /// Opens the display behind `connector` of `device`, for H.264.
    pub fn new(
        device: &str,
        connector: u32,
        framerate: i32,
        kbps: i32,
    ) -> Result<Self, KmsFailure> {
        let framerate = framerate.min(MOST_FPS);
        let scanout = Scanout::open(device, connector)?;
        let (width, height) = even(scanout.width, scanout.height);
        let encoder =
            OpenH264::new((width, height), framerate, kbps).ok_or(KmsFailure::PipelineFailed)?;
        let subsampling = YuvChromaSubsampling::Yuv420;
        Ok(Self {
            planes: YuvPlanarImageMut::alloc(width as u32, height as u32, subsampling),
            encoder,
            scanout,
            pace: Pace::new(framerate),
            changed: Instant::now(),
        })
    }
}

/// The size of the stream: a pixel of color covers two on each axis, so the
/// last row or column of an odd size is left out.
fn even(width: usize, height: usize) -> (usize, usize) {
    (width & !1, height & !1)
}

impl Capture for SoftwareEncoder {
    fn size(&self) -> (usize, usize) {
        even(self.scanout.width, self.scanout.height)
    }

    fn encoder_name(&self) -> String {
        openh264::NAME.into()
    }

    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool {
        let framerate = framerate.min(MOST_FPS);
        let now = Instant::now();
        self.encoder.framerate = framerate;
        self.encoder.set_kbps(kbps, now);
        self.pace.set_framerate(framerate, now);
        true
    }

    fn set_slot(&mut self, slot: Slot) {
        self.pace.set_slot(slot);
    }

    fn next(
        &mut self,
        force_idr: bool,
        _: Duration,
        callback: &mut dyn FnMut(AccessUnit<'_>),
    ) -> Pull {
        let Some((from, until)) = self.pace.window() else {
            return Pull::Idle;
        };
        let told = if force_idr {
            // A viewer that asks for a keyframe sees nothing until it comes.
            // It shows all changes until now, so they start no other read.
            self.scanout.changed();
            self.pace.restart(Instant::now());
            false
        } else {
            let told = self.scanout.change_between(from, until);
            let now = Instant::now();
            // A slot at rest can end before the next read is due.
            if !told && now < self.pace.due && now >= self.changed + REST_AFTER {
                return Pull::Idle;
            }
            self.pace.copied(now, told);
            told
        };
        let started = Instant::now();
        let captured_us = now_us();
        let stride = self.scanout.width as u32 * 4;
        let (pull, pixels) = self.scanout.read();
        let changed = pull == Pull::Encoded;
        if !changed && pull != Pull::Idle {
            return pull;
        }
        let now = Instant::now();
        if changed {
            self.changed = now;
        }
        if !told && now >= self.changed + REST_AFTER {
            self.pace.rest_until(started + REST_PERIOD);
        }
        if changed {
            let (range, matrix) = (YuvRange::Limited, YuvStandardMatrix::Bt601);
            let mode = YuvConversionMode::Balanced;
            let planes = &mut self.planes;
            if let Err(error) = bgra_to_yuv420(planes, pixels, stride, range, matrix, mode) {
                eprintln!("the picture could not be converted: {error}");
                return Pull::Failed(-2);
            }
        }
        let planes = self.planes.to_fixed();
        let picture = match self.encoder.encode(&planes, !changed, force_idr, now) {
            Ok(Some(picture)) => picture,
            Ok(None) => return Pull::Idle,
            Err(code) => {
                eprintln!("OpenH264 could not encode: {code}");
                return Pull::Failed(-3);
            }
        };
        callback(AccessUnit {
            data: picture.data,
            keyframe: picture.keyframe,
            captured_us,
            reach: None,
        });
        Pull::Encoded
    }

    fn snapshot_size(&self) -> (usize, usize) {
        (self.scanout.width, self.scanout.height)
    }

    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>> {
        self.scanout.snapshot(pointer)
    }
}
