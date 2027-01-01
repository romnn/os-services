//! Capture and encoding on the CPU, for a display whose GPU has no encoder
//! that takes its picture. Most virtual machines have such a one.
//!
//! A picture costs a good part of the processor here, so what does not change
//! is not encoded.

use super::capture::{KmsFailure, Pull, RawCursorFilter};
use super::pace::{Pace, REST_AFTER, REST_PERIOD};
use super::refresh::{Crtc, DisplayWatch};
use super::target::{AccessUnit, Capture, CursorFilter, CursorImage};
use crate::video::{
    clock::now_us,
    display::Area,
    message::Reach,
    openh264::{self, OpenH264, MOST_FPS},
    scene::Scene,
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
    fn kms_memory_crtc(handle: *mut c_void, display: *mut Crtc) -> i32;
    fn kms_memory_changed(handle: *mut c_void) -> i32;
    fn kms_memory_read(handle: *mut c_void, pixels: *mut *const u8, filter: RawCursorFilter)
        -> i32;
    fn kms_memory_snapshot(handle: *mut c_void, out: *mut u8, len: usize, pointer: i32) -> i32;
    fn kms_memory_close(handle: *mut c_void);
}

/// What a display shows, read into memory.
pub(super) trait Pixels {
    fn size(&self) -> (usize, usize);
    fn scales(&self) -> bool {
        true
    }
    fn watch_display(&self) -> DisplayWatch;
    /// `Capture::area`.
    fn area(&self) -> Option<Area> {
        None
    }
    /// `AccessUnit::reach` of the last read.
    fn reach(&self) -> Option<Reach> {
        None
    }
    /// Whether the last picture read included the pointer, even if hidden.
    fn pointer(&self) -> bool {
        true
    }
    /// Asks the source to include or omit the pointer in later reads.
    fn draw_pointer(&mut self, _drawn: bool) {}
    fn filter_cursor(&mut self, _filter: CursorFilter) {}
    /// Waits until the display changes, from `start` on and until `deadline`
    /// at the latest, and tells whether it did. An error is the pull to report.
    fn change_between(&mut self, start: Instant, deadline: Instant) -> Result<bool, Pull>;
    /// Reads what the display shows now. `Pull::Encoded` comes with a picture
    /// that is not the last one, or has another reach, in XRGB8888 rows without a
    /// gap, and `Pull::Idle` when nothing changed.
    fn read(&mut self) -> (Pull, &[u8]);
    /// When the first change was seen that the last read took in, on the clock of
    /// `video::clock`.
    /// None when none was seen since the last call.
    /// The read alone tells whether the picture differs.
    fn take_change(&mut self) -> Option<u64>;
    /// `Capture::snapshot`.
    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>>;
}

/// The scanout of a DRM connector.
pub(super) struct Scanout {
    handle: *mut c_void,
    width: usize,
    height: usize,
    /// Whether the kernel can tell of a change.
    watched: bool,
    /// When the kernel first told of a change since the last `take_change`.
    noticed_us: Option<u64>,
    cursor: Option<CursorFilter>,
    pointer: bool,
}

impl Scanout {
    pub(super) fn open(device: &str, connector: u32) -> Result<Self, KmsFailure> {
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
            noticed_us: None,
            cursor: None,
            pointer: true,
        })
    }

    /// Whether the kernel tells of a change since the last call.
    fn changed(&mut self) -> bool {
        // SAFETY: the handle is live until drop.
        let changed = unsafe { kms_memory_changed(self.handle) != 0 };
        if changed {
            self.noticed_us.get_or_insert_with(now_us);
        }
        changed
    }
}

impl Pixels for Scanout {
    fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn scales(&self) -> bool {
        false
    }

    fn watch_display(&self) -> DisplayWatch {
        // SAFETY: the handle is live until drop.
        unsafe { DisplayWatch::watch(self.handle, kms_memory_crtc) }
    }

    fn pointer(&self) -> bool {
        self.pointer
    }

    fn filter_cursor(&mut self, filter: CursorFilter) {
        self.cursor = Some(filter);
    }

    fn change_between(&mut self, start: Instant, deadline: Instant) -> Result<bool, Pull> {
        let rest = start.saturating_duration_since(Instant::now());
        if !rest.is_zero() {
            thread::sleep(rest);
            // Discard the changes until now, so that a second draw of the same
            // refresh does not delay the read of the next one.
            self.changed();
        }
        loop {
            if self.changed() {
                return Ok(true);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            thread::sleep(if self.watched {
                left.min(LOOK_PERIOD)
            } else {
                left
            });
        }
    }

    fn read(&mut self) -> (Pull, &[u8]) {
        let mut pixels = ptr::null();
        let mut pointer = true;
        let mut cursor = self.cursor.as_mut();
        let filters = cursor.is_some();
        let mut decide = |_, _, image: Option<CursorImage<'_>>| {
            pointer = !cursor.as_deref_mut().is_some_and(|filter| filter(image));
            !pointer
        };
        let code = RawCursorFilter::with(filters.then_some(&mut decide), |filter| {
            // SAFETY: the handle is live until drop and the filter lasts for this pull.
            unsafe { kms_memory_read(self.handle, &mut pixels, filter) }
        });
        let changed = self.pointer != pointer;
        self.pointer = pointer;
        let pull = match Pull::from_code(code) {
            Pull::Idle if changed => Pull::Encoded,
            pull => pull,
        };
        if pull != Pull::Encoded {
            return (pull, &[]);
        }
        // SAFETY: the picture has this size, and stays as it is until the next
        // read, which needs `self` again.
        let picture = unsafe { slice::from_raw_parts(pixels, self.width * self.height * 4) };
        (pull, picture)
    }

    fn take_change(&mut self) -> Option<u64> {
        self.noticed_us.take()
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

/// An open capture that reads `picture`, and its encoder.
pub(super) struct SoftwareEncoder<P> {
    pub(super) picture: P,
    /// The last picture, as the encoder takes it.
    planes: YuvPlanarImageMut<'static, u8>,
    encoder: OpenH264,
    pace: Pace,
    /// When a read last found that the screen changed.
    changed: Instant,
    /// `Scene::changed_us` of the last picture.
    changed_us: Option<u64>,
}

impl<P: Pixels> SoftwareEncoder<P> {
    /// Opens an H.264 encoder.
    pub(super) fn new(picture: P, framerate: i32, kbps: i32) -> Result<Self, KmsFailure> {
        let framerate = framerate.min(MOST_FPS);
        let (width, height) = even(picture.size());
        let encoder =
            OpenH264::new((width, height), framerate, kbps).ok_or(KmsFailure::PipelineFailed)?;
        let subsampling = YuvChromaSubsampling::Yuv420;
        Ok(Self {
            planes: YuvPlanarImageMut::alloc(width as u32, height as u32, subsampling),
            encoder,
            picture,
            pace: Pace::new(framerate),
            changed: Instant::now(),
            changed_us: None,
        })
    }
}

/// The size of the stream: a pixel of color covers two on each axis, so the
/// last row or column of an odd size is left out.
fn even((width, height): (usize, usize)) -> (usize, usize) {
    (width & !1, height & !1)
}

impl<P: Pixels> Capture for SoftwareEncoder<P> {
    fn size(&self) -> (usize, usize) {
        even(self.picture.size())
    }

    fn scales(&self) -> bool {
        self.picture.scales()
    }

    fn area(&self) -> Option<Area> {
        self.picture.area()
    }

    fn watch_display(&self) -> DisplayWatch {
        self.picture.watch_display()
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

    fn draw_pointer(&mut self, drawn: bool) {
        self.picture.draw_pointer(drawn);
    }

    fn filter_cursor(&mut self, filter: CursorFilter) {
        self.picture.filter_cursor(filter);
    }

    fn next(
        &mut self,
        force_idr: bool,
        longest_wait: Duration,
        callback: &mut dyn FnMut(AccessUnit<'_>),
    ) -> Pull {
        let wait = |from, until| self.picture.change_between(from, until);
        let told = match self
            .pace
            .wait(force_idr, longest_wait, Some(self.changed), wait)
        {
            Ok(told) => told,
            Err(pull) => return pull,
        };
        let started = Instant::now();
        let captured_us = now_us();
        let (width, _) = self.picture.size();
        let stride = width as u32 * 4;
        let (pull, pixels) = self.picture.read();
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
        let seen_us = self.picture.take_change();
        if changed {
            self.changed_us = seen_us.or(Some(captured_us));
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
            reach: self.picture.reach(),
            scene: Scene {
                changed_us: self.changed_us,
                pointer: self.picture.pointer(),
            },
        });
        Pull::Encoded
    }

    fn snapshot_size(&self) -> (usize, usize) {
        self.picture.size()
    }

    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>> {
        self.picture.snapshot(pointer)
    }
}
