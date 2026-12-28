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
        error: *mut c_char,
        error_length: usize,
    ) -> *mut c_void;
    fn guest_capture_draw_pointer(handle: *mut c_void, drawn: bool);
    fn guest_sound_start(error: *mut c_char, error_length: usize) -> *mut c_void;
    fn guest_capture_next(
        handle: *mut c_void,
        timeout_ms: i32,
        stopped: *mut i32,
        error: *mut c_char,
        error_length: usize,
    ) -> *mut c_void;
    fn guest_capture_copy(
        frame: *mut c_void,
        dst: *mut u8,
        dst_length: usize,
        width: usize,
        height: usize,
        y_stride: usize,
        uv_offset: usize,
        uv_stride: usize,
    ) -> i32;
    fn guest_capture_has_size(frame: *mut c_void, width: usize, height: usize) -> bool;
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

    /// What the stream captured next, waiting up to `timeout` for it. An error
    /// with the reason of ScreenCaptureKit when the stream ended, for example
    /// because the display went away.
    fn next(&mut self, timeout: Duration) -> Result<Option<Captured>, String> {
        let mut error = [0u8; 256];
        let mut stopped = 0;
        let buffer = unsafe {
            guest_capture_next(
                self.handle,
                timeout.as_millis() as i32,
                &mut stopped,
                error.as_mut_ptr().cast(),
                error.len(),
            )
        };
        match (buffer.is_null(), stopped) {
            (false, _) => Ok(Some(Captured { buffer })),
            (true, 0) => Ok(None),
            (true, _) => Err(message(&error)),
        }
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
    ) -> io::Result<Self> {
        let started_us = now_us();
        let fps = fps as i32;
        let stream = Stream::start(|error, error_length| unsafe {
            guest_capture_start(display_id, width, height, fps, pointer, error, error_length)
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

    /// The newest frame, waiting up to `timeout` for one.
    pub fn next(&mut self, timeout: Duration) -> Next {
        match self.stream.next(timeout) {
            Ok(Some(captured)) => {
                let (width, height) = self.size;
                // SAFETY: as below.
                if !unsafe { guest_capture_has_size(captured.buffer, width, height) } {
                    return Next::Resized;
                }
                // SAFETY: this only reads the frame, which `captured` keeps.
                let shown_us = unsafe { guest_capture_shown_us(captured.buffer) };
                // The first one can be of a screen that has stood still for long,
                // and counts from the start.
                let shown_us = (shown_us > 0).then_some(shown_us.max(self.started_us));
                Next::Frame(Frame { captured, shown_us })
            }
            Ok(None) => Next::Idle,
            Err(reason) => Next::Stopped(reason),
        }
    }
}

/// What a wait for the next frame got.
pub enum Next {
    Frame(Frame),
    /// No new frame arrived.
    Idle,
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
    /// `nv12`, whose rows have no gaps. None when macOS has no buffer for it.
    pub fn new((width, height): (usize, usize), nv12: Option<&[u8]>) -> Option<Self> {
        let pixels = nv12.map_or(ptr::null(), |nv12| {
            assert_eq!(nv12.len(), width * height * 3 / 2);
            nv12.as_ptr()
        });
        // SAFETY: there is a picture of this size at `pixels`, or it is null.
        let buffer = unsafe { guest_capture_create(width, height, pixels) };
        (!buffer.is_null()).then_some(Self {
            captured: Captured { buffer },
            shown_us: None,
        })
    }

    /// The `CMSampleBuffer`, for as long as `self` lives.
    pub fn as_ptr(&self) -> *const c_void {
        self.captured.buffer
    }

    /// Writes the frame into `nv12` with `layout`.
    pub fn copy_into(&self, nv12: &mut Vec<u8>, layout: &Nv12Layout) -> io::Result<()> {
        nv12.resize(layout.buffer_len(), 0);
        let copied = unsafe {
            guest_capture_copy(
                self.captured.buffer,
                nv12.as_mut_ptr(),
                nv12.len(),
                layout.width,
                layout.height,
                layout.y_stride,
                layout.uv_offset,
                layout.uv_stride,
            )
        };
        if copied != 0 {
            return Err(io::Error::other(format!(
                "the captured frame is not {}x{} NV12",
                layout.width, layout.height
            )));
        }
        Ok(())
    }
}

/// A stream of what all programs on the Mac play. Their sound goes on to the
/// speakers.
pub struct SoundCapture(Stream);

impl SoundCapture {
    /// Whether this macOS has the sound for a stream.
    pub fn is_available() -> bool {
        // `@available` in Objective-C needs a library of clang that Rust does
        // not link.
        objc2::available!(macos = 13.0)
    }

    /// Only where the sound is available.
    pub fn start() -> io::Result<Self> {
        Stream::start(|error, error_length| unsafe { guest_sound_start(error, error_length) })
            .map(Self)
    }

    /// Waits up to `timeout` for the next buffer of sound, and appends it to
    /// `samples`, left and right in turn. False when none came. An error when
    /// the stream ended or the sound has another format.
    pub fn next(&mut self, timeout: Duration, samples: &mut Vec<f32>) -> Result<bool, String> {
        let Some(sound) = self.0.next(timeout)? else {
            return Ok(false);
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

fn message(error: &[u8]) -> String {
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
        let layout = Nv12Layout::packed((322, 242));
        let nv12: Vec<u8> = (0..=250).cycle().take(layout.buffer_len()).collect();
        let frame = Frame::new((322, 242), Some(&nv12)).unwrap();
        let mut copy = Vec::new();
        frame.copy_into(&mut copy, &layout).unwrap();
        assert!(copy == nv12);
    }

    #[test]
    fn left_and_right_take_turns() {
        // What is left of the buffer before stays in front.
        let mut samples = vec![0.5, -0.5];
        interleave(&[0.1, 0.2, 0.3, -0.1, -0.2, -0.3], &mut samples);
        assert_eq!(samples, [0.5, -0.5, 0.1, -0.1, 0.2, -0.2, 0.3, -0.3]);
    }
}
