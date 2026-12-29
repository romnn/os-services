//! The tap of Core Audio (`sound_tap.m`), which hears what all other programs on the
//! Mac play and keeps it from the speakers. macOS lets the speakers play again once
//! nobody reads the tap, also when this process was killed.

use super::screen_capture::message;
use std::{
    ffi::{c_char, c_void},
    io,
    time::Duration,
};

extern "C" {
    fn guest_sound_permitted() -> bool;
    fn guest_sound_ask(answered: extern "C" fn(bool));
    fn guest_is_at_the_screen() -> bool;
    fn guest_sound_tap_start(error: *mut c_char, error_length: usize) -> *mut c_void;
    fn guest_sound_tap_next(
        handle: *mut c_void,
        timeout_ms: i32,
        samples: *mut f32,
        most: usize,
        error: *mut c_char,
        error_length: usize,
    ) -> i64;
    fn guest_sound_tap_stop(handle: *mut c_void) -> i32;
}

/// The most samples that a read takes, of both channels. Core Audio hands over 480 of
/// each at a time.
const MOST: usize = 2 * 4_096;

/// A running tap, which ends when it is dropped.
pub struct SoundTap(*mut c_void);

impl SoundTap {
    /// Whether this macOS has the tap. It is there from 14.2 on, but until 15 it
    /// takes the sound only at the rate of the output.
    pub fn is_available() -> bool {
        objc2::available!(macos = 15.0)
    }

    /// Whether macOS lets this program record the sound. Without that, a tap has
    /// nothing but silence.
    pub fn is_permitted() -> bool {
        // SAFETY: this takes nothing, and any thread can call it.
        unsafe { guest_sound_permitted() }
    }

    /// Makes macOS ask the user for that, unless it knows the answer, or this program
    /// was not started as the app. Nothing waits for it: `answered` gets it, maybe on
    /// another thread, now or never.
    pub fn ask(answered: extern "C" fn(bool)) {
        // SAFETY: the function is there as long as the process.
        unsafe { guest_sound_ask(answered) };
    }

    /// Whether the user of this service is at the screen. With another one there, the
    /// sound is of that one.
    pub fn is_the_users() -> bool {
        // SAFETY: this takes nothing, and any thread can call it.
        unsafe { guest_is_at_the_screen() }
    }

    /// Only where the tap is available and permitted. The speakers are silent from
    /// here on.
    pub fn start() -> io::Result<Self> {
        let mut error = [0u8; 256];
        // SAFETY: the tap is available, and there are as many bytes for the error.
        let handle = unsafe { guest_sound_tap_start(error.as_mut_ptr().cast(), error.len()) };
        if handle.is_null() {
            return Err(io::Error::other(message(&error)));
        }
        Ok(Self(handle))
    }

    /// Waits up to `timeout` for the next buffer of sound, and appends it to
    /// `samples`, left and right in turn. False on timeout or overrun, so
    /// the next buffer starts a new packet.
    pub fn next(&mut self, timeout: Duration, samples: &mut Vec<f32>) -> Result<bool, String> {
        let mut error = [0u8; 256];
        let mut sound = [0.0; MOST];
        // SAFETY: the tap runs until the drop, and there is as much room for the
        // samples and for the error.
        let count = unsafe {
            guest_sound_tap_next(
                self.0,
                timeout.as_millis() as i32,
                sound.as_mut_ptr(),
                sound.len(),
                error.as_mut_ptr().cast(),
                error.len(),
            )
        };
        let count = usize::try_from(count).map_err(|_| message(&error))?;
        samples.extend(&sound[..count]);
        Ok(count > 0)
    }
}

impl Drop for SoundTap {
    fn drop(&mut self) {
        // SAFETY: it runs until here, and nobody has it after this.
        let status = unsafe { guest_sound_tap_stop(self.0) };
        if status != 0 {
            eprintln!("direct: Core Audio gives error {status} while stopping the tap");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" {
        fn guest_sound_tap_for_test() -> *mut c_void;
        fn guest_sound_tap_feed(handle: *mut c_void, sample: f32);
    }

    #[test]
    fn a_stalled_reader_resumes_with_the_newest_sound() -> Result<(), String> {
        if !SoundTap::is_available() {
            return Ok(());
        }
        // SAFETY: the test owns this tap and feeds it on this thread alone.
        let mut tap = SoundTap(unsafe { guest_sound_tap_for_test() });
        let feed = |tap: &mut SoundTap, value| {
            // SAFETY: the tap stays alive and copies the frame before returning.
            unsafe { guest_sound_tap_feed(tap.0, value) };
        };
        let mut samples = Vec::new();
        for value in 1..=30 {
            feed(&mut tap, value as f32);
        }

        // One gap resets the encoder before it gets any new samples.
        assert!(!tap.next(Duration::ZERO, &mut samples)?);
        assert!(samples.is_empty());
        assert!(tap.next(Duration::ZERO, &mut samples)?);
        assert_eq!(samples, [30.0, -30.0]);
        assert!(!tap.next(Duration::ZERO, &mut samples)?);

        // A full queue without an overrun still plays in order.
        for value in 31..=38 {
            feed(&mut tap, value as f32);
        }
        for value in 31..=38 {
            samples.clear();
            assert!(tap.next(Duration::ZERO, &mut samples)?);
            assert_eq!(samples, [value as f32, -(value as f32)]);
        }
        assert!(!tap.next(Duration::ZERO, &mut samples)?);
        Ok(())
    }
}
