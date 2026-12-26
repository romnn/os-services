//! The streams of ScreenCaptureKit (`screen_capture.m`): the picture of one
//! display, as NV12 frames at the configured size with the pointer drawn in,
//! and the sound of the whole Mac.

use crate::{direct::sound::layout::Layout, video::nv12::Nv12Layout};
use std::{
    ffi::{c_char, c_void, CStr},
    io,
    sync::mpsc,
    time::Duration,
};

extern "C" {
    fn guest_capture_start(
        display_id: u32,
        width: usize,
        height: usize,
        fps: i32,
        error: *mut c_char,
        error_length: usize,
    ) -> *mut c_void;
    fn guest_sound_available() -> bool;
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
    fn guest_sound_length(sound: *mut c_void) -> usize;
    fn guest_sound_copy(
        sound: *mut c_void,
        layout: *mut Layout,
        samples: *mut f32,
        length: usize,
    ) -> i32;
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
    /// Takes the stream that `start` returns, or the reason that it writes for
    /// having none.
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
        let handle = std::mem::replace(&mut self.handle, std::ptr::null_mut());
        unsafe { guest_capture_pause(handle, Box::into_raw(Box::new(reply)).cast(), done) };
        stopped
    }

    /// What the stream captured next, waiting up to `timeout` for it. The
    /// reason that ScreenCaptureKit gave when the stream ended, for example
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

// The retain count of a buffer is thread-safe, and the buffer is only read.
unsafe impl Send for Captured {}

impl Drop for Captured {
    fn drop(&mut self) {
        unsafe { guest_capture_release(self.buffer) };
    }
}

/// A stream of one display.
pub struct ScreenCapture(Stream);

impl ScreenCapture {
    pub fn start(display_id: u32, width: usize, height: usize, fps: u64) -> io::Result<Self> {
        Stream::start(|error, error_length| unsafe {
            guest_capture_start(display_id, width, height, fps as i32, error, error_length)
        })
        .map(Self)
    }

    /// Consume the handle once. The stop may complete in a later USB session.
    pub fn stop(mut self) -> mpsc::Receiver<bool> {
        self.0.begin_stop()
    }

    /// The newest frame, waiting up to `timeout` for one.
    pub fn next(&mut self, timeout: Duration) -> Next {
        match self.0.next(timeout) {
            Ok(Some(frame)) => Next::Frame(Frame(frame)),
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
    /// The stream ended, with the reason ScreenCaptureKit gave, for example
    /// when the display went away.
    Stopped(String),
}

/// A captured frame, which is a pixel buffer.
pub struct Frame(Captured);

impl Frame {
    /// Writes the frame into `nv12` with `layout`.
    pub fn copy_into(&self, nv12: &mut Vec<u8>, layout: &Nv12Layout) -> io::Result<()> {
        nv12.resize(layout.buffer_len(), 0);
        let copied = unsafe {
            guest_capture_copy(
                self.0.buffer,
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
        unsafe { guest_sound_available() }
    }

    pub fn start() -> io::Result<Self> {
        Stream::start(|error, error_length| unsafe { guest_sound_start(error, error_length) })
            .map(Self)
    }

    /// Waits up to `timeout` for the next buffer of sound, and appends it to
    /// `samples`. False when none came. An error when the stream ended, or
    /// when its sound is not as `samples` takes it.
    pub fn next(&mut self, timeout: Duration, samples: &mut Vec<f32>) -> Result<bool, String> {
        let Some(sound) = self.0.next(timeout)? else {
            return Ok(false);
        };
        read_sound(&sound, samples)?;
        Ok(true)
    }
}

/// Appends the samples of a sample buffer to `samples`.
fn read_sound(sound: &Captured, samples: &mut Vec<f32>) -> Result<(), String> {
    let mut layout = Layout::default();
    let length = unsafe { guest_sound_length(sound.buffer) };
    let mut captured = vec![0.0; length / size_of::<f32>()];
    if captured.is_empty() {
        return Ok(());
    }
    let copied = unsafe {
        guest_sound_copy(
            sound.buffer,
            &mut layout,
            captured.as_mut_ptr(),
            size_of_val(captured.as_slice()),
        )
    };
    if copied != 0 {
        return Err("the captured sound cannot be read".into());
    }
    layout.append(&captured, samples)
}

fn message(error: &[u8]) -> String {
    CStr::from_bytes_until_nul(error)
        .map(|text| text.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_audio_types::{
        kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsPacked,
        kAudioFormatFlagIsSignedInteger, kAudioFormatLinearPCM, AudioFormatFlags,
        AudioStreamBasicDescription,
    };
    use objc2_core_media::{
        kCMBlockBufferAssureMemoryNowFlag, kCMTimeZero, CMAudioFormatDescriptionCreate,
        CMAudioSampleBufferCreateReadyWithPacketDescriptions, CMBlockBuffer,
    };
    use std::ptr::{null, null_mut, NonNull};

    /// A copy of the samples in the memory of Core Media, which the test leaks.
    fn block(samples: &[f32]) -> &'static CMBlockBuffer {
        let length = size_of_val(samples);
        let mut block = null_mut();
        // SAFETY: the pointers are to values that outlive the calls, and the
        // length is that of the samples and of the new block.
        unsafe {
            let created = CMBlockBuffer::create_with_memory_block(
                None,
                null_mut(),
                length,
                None,
                null(),
                0,
                length,
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut block),
            );
            assert_eq!(created, 0);
            let samples = NonNull::from(samples).cast();
            let copied = CMBlockBuffer::replace_data_bytes(samples, &*block, 0, length);
            assert_eq!(copied, 0);
            &*block
        }
    }

    /// A sample buffer of stereo sound at 48 kHz, in which the samples of 32
    /// bits lie like this.
    fn sample_buffer(samples: &[f32], flags: AudioFormatFlags) -> Captured {
        let planar = flags & kAudioFormatFlagIsNonInterleaved != 0;
        let frame_bytes = if planar { 4 } else { 8 };
        let mut format = AudioStreamBasicDescription {
            mSampleRate: 48_000.0,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: flags,
            mBytesPerPacket: frame_bytes,
            mFramesPerPacket: 1,
            mBytesPerFrame: frame_bytes,
            mChannelsPerFrame: 2,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let mut description = null();
        let mut buffer = null_mut();
        // SAFETY: the pointers are to values that outlive the calls, and the
        // block holds as many frames as this says. The new buffer keeps the
        // description, which the test leaks, and is the one that `Captured`
        // releases.
        unsafe {
            let created = CMAudioFormatDescriptionCreate(
                None,
                NonNull::from(&mut format),
                0,
                null(),
                0,
                null(),
                None,
                NonNull::from(&mut description),
            );
            assert_eq!(created, 0);
            let created = CMAudioSampleBufferCreateReadyWithPacketDescriptions(
                None,
                block(samples),
                &*description,
                samples.len() as isize / 2,
                kCMTimeZero,
                null(),
                NonNull::from(&mut buffer),
            );
            assert_eq!(created, 0);
        }
        let buffer = buffer.cast();
        Captured { buffer }
    }

    #[test]
    fn sound_is_read_as_core_media_lays_it_out() {
        const FLOATS: AudioFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked;
        let expected = [0.1, -0.1, 0.2, -0.2, 0.3, -0.3];

        let mut samples = Vec::new();
        let planar = sample_buffer(
            &[0.1, 0.2, 0.3, -0.1, -0.2, -0.3],
            FLOATS | kAudioFormatFlagIsNonInterleaved,
        );
        read_sound(&planar, &mut samples).unwrap();
        assert_eq!(samples, expected);

        samples.clear();
        read_sound(&sample_buffer(&expected, FLOATS), &mut samples).unwrap();
        assert_eq!(samples, expected);

        let integers = kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked;
        assert!(read_sound(&sample_buffer(&expected, integers), &mut samples).is_err());
    }
}
