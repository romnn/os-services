//! The streams of ScreenCaptureKit (`screen_capture.m`): the picture of one
//! display, as NV12 frames at the configured size, with the pointer drawn in
//! unless that is turned off, and the sound of the whole Mac.

use crate::video::{clock::now_us, nv12::Nv12Layout};
use std::{
    ffi::{c_char, c_void, CStr},
    io, ptr, slice,
    sync::mpsc,
    time::Duration,
};

extern "C" {
    fn guest_capture_start(
        display_id: u32,
        width: usize,
        height: usize,
        fps: i32,
        pointer: bool,
        refusal: *mut c_void,
        error: *mut c_char,
        error_length: usize,
    ) -> *mut c_void;
    fn guest_capture_draw_pointer(handle: *mut c_void, drawn: bool);
    fn guest_sound_start(
        refusal: *mut c_void,
        error: *mut c_char,
        error_length: usize,
    ) -> *mut c_void;
    fn guest_refusal_create() -> *mut c_void;
    fn guest_refusal_reason(refusal: *mut c_void, reason: *mut c_char, length: usize) -> bool;
    fn guest_capture_next(
        handle: *mut c_void,
        timeout_ms: i32,
        why: *mut i32,
        error: *mut c_char,
        error_length: usize,
    ) -> *mut c_void;
    fn guest_capture_size(frame: *mut c_void, width: *mut usize, height: *mut usize) -> bool;
    fn guest_capture_copy(frame: *mut c_void, dst: *mut u8, width: usize, height: usize) -> bool;
    fn guest_capture_create(width: usize, height: usize, nv12: *const u8) -> *mut c_void;
    fn guest_capture_shown_us(frame: *mut c_void) -> u64;
    fn guest_sound_samples(
        sound: *mut c_void,
        samples: *mut *const f32,
        error: *mut c_char,
        error_length: usize,
    ) -> i64;
    fn guest_capture_release(captured: *mut c_void);
    fn guest_capture_pause(
        handle: *mut c_void,
        context: *mut c_void,
        done: extern "C" fn(*mut c_void, i32),
    );
}

/// The user's refusal to share the screen with one viewer. A stream can report
/// it even after the viewer has moved to another display.
pub struct Refusal(*mut c_void);

// SAFETY: its one property is atomic, and Objective-C counts its references across
// threads.
unsafe impl Send for Refusal {}
unsafe impl Sync for Refusal {}

impl Default for Refusal {
    fn default() -> Self {
        // SAFETY: this takes nothing, and returns a reference to release.
        Self(unsafe { guest_refusal_create() })
    }
}

impl Refusal {
    /// The reason ScreenCaptureKit gave for the refusal, if any.
    pub fn reason(&self) -> Option<String> {
        let mut reason = [0u8; 256];
        // SAFETY: the handle lives until drop, and the reason fits into its buffer.
        let refused =
            unsafe { guest_refusal_reason(self.0, reason.as_mut_ptr().cast(), reason.len()) };
        refused.then(|| message(&reason))
    }
}

impl Drop for Refusal {
    fn drop(&mut self) {
        // SAFETY: this is the reference that `default` got.
        unsafe { guest_capture_release(self.0) };
    }
}

/// Why a wait got nothing.
enum Nothing {
    Idle,
    Blank,
    Stopped(String),
}

/// A running stream, which stops when it is dropped.
struct Stream {
    handle: *mut c_void,
}

// The stream is used from one thread at a time; ScreenCaptureKit delivers
// what it captures on its own queue.
unsafe impl Send for Stream {}

impl Stream {
    fn start(start: impl FnOnce(*mut c_char, usize) -> *mut c_void) -> io::Result<Self> {
        let mut error = [0u8; 256];
        let handle = start(error.as_mut_ptr().cast(), error.len());
        if handle.is_null() {
            return Err(io::Error::other(message(&error)));
        }
        Ok(Self { handle })
    }

    fn begin_stop(&mut self) -> mpsc::Receiver<bool> {
        extern "C" fn done(context: *mut c_void, stopped: i32) {
            // SAFETY: the completion owns the sender passed below and
            // ScreenCaptureKit invokes it exactly once.
            let reply = unsafe { Box::from_raw(context.cast::<mpsc::Sender<bool>>()) };
            let _ = reply.send(stopped != 0);
        }
        let (reply, stopped) = mpsc::channel();
        let handle = std::mem::replace(&mut self.handle, ptr::null_mut());
        unsafe { guest_capture_pause(handle, Box::into_raw(Box::new(reply)).cast(), done) };
        stopped
    }

    /// What the stream captured next, waiting up to `timeout` for it.
    fn next(&mut self, timeout: Duration) -> Result<Captured, Nothing> {
        let mut error = [0u8; 256];
        let mut why = 0;
        let buffer = unsafe {
            guest_capture_next(
                self.handle,
                timeout.as_millis() as i32,
                &mut why,
                error.as_mut_ptr().cast(),
                error.len(),
            )
        };
        if !buffer.is_null() {
            return Ok(Captured { buffer });
        }
        // The numbers of screen_capture.m
        Err(match why {
            0 => Nothing::Idle,
            1 => Nothing::Blank,
            _ => Nothing::Stopped(message(&error)),
        })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Ordinary teardown (fault or display change) keeps its bounded
        // wait. An explicit pause took the handle and waits on the link.
        if !self.handle.is_null() {
            let _ = self.begin_stop().recv_timeout(Duration::from_secs(10));
        }
    }
}

/// A retained buffer that ScreenCaptureKit no longer writes.
struct Captured {
    buffer: *mut c_void,
}

impl Drop for Captured {
    fn drop(&mut self) {
        unsafe { guest_capture_release(self.buffer) };
    }
}

/// A stream of one display.
pub struct ScreenCapture {
    stream: Stream,
    size: (usize, usize),
    started_us: u64,
}

impl ScreenCapture {
    /// `pointer` says whether the frames have the pointer drawn in.
    pub fn start(
        display_id: u32,
        width: usize,
        height: usize,
        fps: u64,
        pointer: bool,
        refusal: Option<&Refusal>,
    ) -> io::Result<Self> {
        let started_us = now_us();
        let fps = fps as i32;
        let refusal = refusal.map_or(ptr::null_mut(), |refusal| refusal.0);
        // SAFETY: the error buffer lives through the call. The native stream
        // retains the refusal, if any, for its callbacks.
        let stream = Stream::start(|error, length| unsafe {
            guest_capture_start(
                display_id, width, height, fps, pointer, refusal, error, length,
            )
        })?;
        Ok(Self {
            stream,
            size: (width, height),
            started_us,
        })
    }

    /// Draws the pointer into the frames from now on, or leaves it out.
    /// The stream goes on meanwhile.
    pub fn draw_pointer(&self, drawn: bool) {
        // SAFETY: the handle is live until `self` is stopped or dropped.
        unsafe { guest_capture_draw_pointer(self.stream.handle, drawn) };
    }

    /// Consume the handle once. The stop may complete in a later USB session.
    pub fn stop(mut self) -> mpsc::Receiver<bool> {
        self.stream.begin_stop()
    }

    /// The newest frame, waiting up to `timeout` for one. An error when it is not
    /// NV12, which another try would not change.
    pub fn next(&mut self, timeout: Duration) -> io::Result<Next> {
        Ok(match self.stream.next(timeout) {
            Ok(captured) => {
                let (mut width, mut height) = (0, 0);
                // SAFETY: as below.
                if !unsafe { guest_capture_size(captured.buffer, &mut width, &mut height) } {
                    return Err(io::Error::other("the captured frame is not NV12"));
                }
                if (width, height) != self.size {
                    return Ok(Next::Resized);
                }
                // SAFETY: this only reads the frame, which `captured` keeps.
                let shown_us = unsafe { guest_capture_shown_us(captured.buffer) };
                // The first one can be of a screen that has stood still for long,
                // and counts from the start.
                let shown_us = (shown_us > 0).then_some(shown_us.max(self.started_us));
                Next::Frame(Frame { captured, shown_us })
            }
            Err(Nothing::Idle) => Next::Idle,
            Err(Nothing::Blank) => Next::Blank,
            Err(Nothing::Stopped(reason)) => Next::Stopped(reason),
        })
    }
}

/// What a wait for the next frame got.
pub enum Next {
    Frame(Frame),
    /// No new frame arrived: the display still shows the last one.
    Idle,
    /// No new frame arrived, and the display no longer shows the last one.
    Blank,
    /// The frame has another size than the stream was started with.
    Resized,
    /// The stream ended, with the reason ScreenCaptureKit gave, for example
    /// when the display went away.
    Stopped(String),
}

/// A captured frame: a sample buffer, which keeps its pixels from being written to
/// again for as long as it lives.
pub struct Frame {
    captured: Captured,
    /// When the display showed it, on the clock of `video::clock`, if
    /// ScreenCaptureKit says so.
    pub shown_us: Option<u64>,
}

// SAFETY: a frame is only read once the stream handed it over, and CoreFoundation
// counts its references across threads.
unsafe impl Send for Frame {}
unsafe impl Sync for Frame {}

impl Frame {
    /// One that no stream captured, to try an encoder with: black, or the picture in
    /// `nv12`, whose rows have no gaps. None for a size that NV12 cannot have, and
    /// when macOS has no buffer for it.
    pub fn new(size: (usize, usize), nv12: Option<&[u8]>) -> Option<Self> {
        let (width, height) = size;
        if [width, height]
            .iter()
            .any(|&side| side == 0 || side % 2 != 0)
        {
            return None;
        }
        let pixels = nv12.map_or(ptr::null(), |nv12| {
            assert_eq!(nv12.len(), Nv12Layout::packed(size).buffer_len());
            nv12.as_ptr()
        });
        // SAFETY: there is a picture of this size at `pixels`, or it is null.
        let buffer = unsafe { guest_capture_create(width, height, pixels) };
        (!buffer.is_null()).then(|| Self {
            captured: Captured { buffer },
            shown_us: None,
        })
    }

    /// The `CMSampleBuffer`, for as long as `self` lives.
    pub fn as_ptr(&self) -> *const c_void {
        self.captured.buffer
    }

    /// Writes the frame into `nv12`, in the packed layout of its size.
    pub fn copy_into(&self, nv12: &mut Vec<u8>, size: (usize, usize)) -> io::Result<()> {
        let (width, height) = size;
        nv12.resize(Nv12Layout::packed(size).buffer_len(), 0);
        // SAFETY: `nv12` has room for a frame of this size, and others are refused.
        if !unsafe { guest_capture_copy(self.captured.buffer, nv12.as_mut_ptr(), width, height) } {
            return Err(io::Error::other(format!(
                "the captured frame cannot be read as {width}x{height}"
            )));
        }
        Ok(())
    }
}

/// A stream of what all programs on the Mac play. Their sound goes on to the
/// speakers, unlike with a `SoundTap`.
pub struct SoundCapture(Stream);

impl Drop for SoundCapture {
    fn drop(&mut self) {
        // The tap can already be running. ScreenCaptureKit owns the stream
        // until it stops, so the sound thread can read the tap right away.
        drop(self.0.begin_stop());
    }
}

impl SoundCapture {
    /// Whether this macOS has the sound for a stream.
    pub fn is_available() -> bool {
        // `@available` in Objective-C needs a library of clang that Rust does
        // not link.
        objc2::available!(macos = 13.0)
    }

    /// Only where the sound is available.
    pub fn start(refusal: &Refusal) -> io::Result<Self> {
        // SAFETY: the buffer lives through the call and the stream retains the refusal.
        Stream::start(|error, length| unsafe { guest_sound_start(refusal.0, error, length) })
            .map(Self)
    }

    /// Waits up to `timeout` for the next buffer of sound, and appends it to
    /// `samples`, left and right in turn. False when none came. An error when
    /// the stream ended or the sound has another format.
    pub fn next(&mut self, timeout: Duration, samples: &mut Vec<f32>) -> Result<bool, String> {
        let sound = match self.0.next(timeout) {
            Ok(sound) => sound,
            Err(Nothing::Stopped(reason)) => return Err(reason),
            Err(Nothing::Idle | Nothing::Blank) => return Ok(false),
        };
        let mut error = [0u8; 256];
        let mut captured = ptr::dangling();
        let frames = unsafe {
            guest_sound_samples(
                sound.buffer,
                &mut captured,
                error.as_mut_ptr().cast(),
                error.len(),
            )
        };
        let frames = usize::try_from(frames).map_err(|_| message(&error))?;
        // SAFETY: there are this many samples of both channels, aligned, for as
        // long as `sound` is there.
        interleave(
            unsafe { slice::from_raw_parts(captured, 2 * frames) },
            samples,
        );
        Ok(true)
    }
}

/// Appends sound that has all of the left channel before all of the right one.
fn interleave(captured: &[f32], samples: &mut Vec<f32>) {
    let (left, right) = captured.split_at(captured.len() / 2);
    samples.extend(
        left.iter()
            .zip(right)
            .flat_map(|(&left, &right)| [left, right]),
    );
}

pub fn message(error: &[u8]) -> String {
    CStr::from_bytes_until_nul(error)
        .map(|text| text.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// macOS makes the rows of a frame longer than these.
    #[test]
    fn a_picture_comes_back_from_its_frame() {
        let size = (322, 242);
        let length = Nv12Layout::packed(size).buffer_len();
        let nv12: Vec<u8> = (0..=250).cycle().take(length).collect();
        let frame = Frame::new(size, Some(&nv12)).unwrap();
        let mut copy = Vec::new();
        frame.copy_into(&mut copy, size).unwrap();
        assert!(copy == nv12);
        assert!(frame.copy_into(&mut copy, (320, 242)).is_err());
    }

    #[test]
    fn no_frame_has_a_size_that_is_odd_or_zero() {
        for size in [(0, 242), (322, 0), (321, 242), (322, 241)] {
            assert!(Frame::new(size, None).is_none(), "{size:?}");
        }
    }

    #[test]
    fn left_and_right_take_turns() {
        // What is left of the buffer before stays in front.
        let mut samples = vec![0.5, -0.5];
        interleave(&[0.1, 0.2, 0.3, -0.1, -0.2, -0.3], &mut samples);
        assert_eq!(samples, [0.5, -0.5, 0.1, -0.1, 0.2, -0.2, 0.3, -0.3]);
    }
}
