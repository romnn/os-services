//! Capture and encoding on the CPU, for a display whose GPU has no encoder
//! that takes its scanout. Most virtual machines have such a one.
//!
//! A picture costs a good part of the processor here, so what does not change
//! is not encoded.

use super::capture::{KmsFailure, Pull};
use super::openh264::OpenH264;
use super::target::{AccessUnit, Capture};
use super::x11_nvenc::now_us;
use crate::protocol::VideoCodec;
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

/// OpenH264 reckons with no more pictures a second, so more of them would take
/// more than the bitrate.
const MOST_FPS: i32 = 60;
/// How often a still screen is sent again. This is how long a viewer waits at
/// most that lost the last picture, or that asks for a keyframe.
const REPEAT: Duration = Duration::from_millis(250);
/// How long a screen has not changed when it is read less often.
const REST_AFTER: Duration = Duration::from_secs(1);
/// The time between two reads is then this many times that of a read, so that
/// looking at a large screen takes no more of a core than at a small one. But
/// the first change after a pause must not wait longer than the longest rest.
const REST: u32 = 9;
const LONGEST_REST: Duration = Duration::from_millis(50);

extern "C" {
    fn kms_memory_open(
        device: *const c_char,
        connector_id: u32,
        width: *mut i32,
        height: *mut i32,
        failure: *mut i32,
    ) -> *mut c_void;
    fn kms_memory_read(handle: *mut c_void, pixels: *mut *const u8) -> i32;
    fn kms_memory_snapshot(handle: *mut c_void, out: *mut u8, len: usize, pointer: i32) -> i32;
    fn kms_memory_close(handle: *mut c_void);
}

/// The scanout of a DRM connector, read into memory.
struct Scanout {
    handle: *mut c_void,
    width: usize,
    height: usize,
}

impl Scanout {
    fn open(device: &str, connector: u32) -> Result<Self, KmsFailure> {
        let device = CString::new(device).expect("device path has no NUL");
        let (mut width, mut height, mut failure) = (0, 0, 0);
        // SAFETY: the device is a C string, and the rest are places to write
        // to.
        let handle = unsafe {
            kms_memory_open(
                device.as_ptr(),
                connector,
                &mut width,
                &mut height,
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
        })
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
    /// The time from one read to the next.
    period: Duration,
    next_read: Instant,
    stillness: Stillness,
}

/// How long the screen has been still, and what is left to do for it.
struct Stillness {
    /// Whether the last picture showed nothing new, and as finely as the
    /// encoder can.
    settled: bool,
    /// When a picture was last encoded.
    encoded: Instant,
    /// When the screen last changed.
    changed: Instant,
}

impl Stillness {
    fn new(now: Instant) -> Self {
        Self {
            settled: false,
            encoded: now,
            changed: now,
        }
    }

    /// Whether a picture is worth encoding, after a read that ended at `now`.
    fn wants_picture(&mut self, changed: bool, now: Instant) -> bool {
        if changed {
            self.changed = now;
        }
        changed || !self.settled || now.duration_since(self.encoded) >= REPEAT
    }

    fn encoded(&mut self, changed: bool, finest: bool, now: Instant) {
        self.settled = finest && !changed;
        self.encoded = now;
    }

    /// How long to leave the screen alone after a read that took this long.
    fn rest(&self, read: Duration, now: Instant) -> Duration {
        if now.duration_since(self.changed) < REST_AFTER {
            return Duration::ZERO;
        }
        (read * REST).min(LONGEST_REST)
    }
}

impl SoftwareEncoder {
    /// Opens the display behind `connector` of `device`. H.264 is all that
    /// the CPU encodes.
    pub fn new(
        device: &str,
        connector: u32,
        codec: VideoCodec,
        framerate: i32,
        kbps: i32,
    ) -> Result<Self, KmsFailure> {
        if codec != VideoCodec::H264 {
            return Err(KmsFailure::EncoderUnavailable);
        }
        let framerate = framerate.min(MOST_FPS);
        let scanout = Scanout::open(device, connector)?;
        let (width, height) = even(scanout.width, scanout.height);
        let encoder = OpenH264::new((width, height), framerate, kbps)
            .ok_or(KmsFailure::EncoderUnavailable)?;
        let subsampling = YuvChromaSubsampling::Yuv420;
        Ok(Self {
            planes: YuvPlanarImageMut::alloc(width as u32, height as u32, subsampling),
            encoder,
            scanout,
            period: period(framerate),
            next_read: Instant::now(),
            stillness: Stillness::new(Instant::now()),
        })
    }

    /// Sleeps until the next read is due. A late one does not make the next
    /// ones follow faster.
    fn wait(&mut self) {
        thread::sleep(self.next_read.saturating_duration_since(Instant::now()));
        self.next_read = (self.next_read + self.period).max(Instant::now());
    }
}

fn period(framerate: i32) -> Duration {
    Duration::from_secs(1) / framerate.max(1) as u32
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
        "openh264".into()
    }

    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool {
        let framerate = framerate.min(MOST_FPS);
        self.period = period(framerate);
        self.encoder.set_rate(framerate, kbps)
    }

    fn next(&mut self, force_idr: bool, callback: &mut dyn FnMut(AccessUnit<'_>)) -> Pull {
        self.wait();
        let (started, captured_us) = (Instant::now(), now_us());
        let stride = self.scanout.width as u32 * 4;
        let (pull, pixels) = self.scanout.read();
        let changed = pull == Pull::Encoded;
        if !changed && pull != Pull::Idle {
            return pull;
        }
        let now = Instant::now();
        let wanted = self.stillness.wants_picture(changed, now);
        let rest = self.stillness.rest(now - started, now);
        self.next_read = self.next_read.max(now + rest);
        if !wanted && !force_idr {
            return Pull::Idle;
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
        let Some(picture) = self.encoder.encode(&self.planes, force_idr) else {
            return Pull::Failed(-3);
        };
        self.stillness
            .encoded(changed, picture.finest, Instant::now());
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

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_millis(16);

    #[test]
    fn a_still_screen_is_encoded_until_it_is_fine_and_then_seldom() {
        let start = Instant::now();
        let mut stillness = Stillness::new(start);
        assert!(stillness.wants_picture(true, start));
        // Even when this picture is as fine as can be, one more follows: it
        // tells a viewer that lost the first.
        stillness.encoded(true, true, start);
        assert!(stillness.wants_picture(false, start + FRAME));
        stillness.encoded(false, false, start + FRAME);
        assert!(stillness.wants_picture(false, start + 2 * FRAME));
        let last = start + 2 * FRAME;
        stillness.encoded(false, true, last);
        assert!(!stillness.wants_picture(false, last + FRAME));
        assert!(stillness.wants_picture(false, last + REPEAT));
        assert!(stillness.wants_picture(true, last + FRAME));
    }

    #[test]
    fn only_a_screen_that_is_still_for_a_while_is_left_alone() {
        let start = Instant::now();
        let mut stillness = Stillness::new(start);
        let read = Duration::from_millis(2);
        assert_eq!(stillness.rest(read, start + FRAME), Duration::ZERO);
        let later = start + REST_AFTER;
        assert_eq!(stillness.rest(read, later), read * REST);
        assert_eq!(stillness.rest(LONGEST_REST, later), LONGEST_REST);
        stillness.wants_picture(true, later);
        assert_eq!(stillness.rest(read, later), Duration::ZERO);
    }

    /// The direct mode asks for H.265 first, and goes on to H.264 only when
    /// it is the encoder that is missing.
    #[test]
    fn h265_has_no_encoder_whatever_the_display() {
        let opened = SoftwareEncoder::new("/nonexistent", 0, VideoCodec::H265, 60, 1_000);
        assert_eq!(opened.err(), Some(KmsFailure::EncoderUnavailable));
    }
}
