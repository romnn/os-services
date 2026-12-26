//! Captures what the Mac plays, through ScreenCaptureKit. It needs the same
//! permission as the picture. The stream is one of its own, so the sound goes
//! on while the capture of the picture is opened again.

use crate::{direct::permissions, macos::screen_capture::SoundCapture};
use std::{error::Error, time::Duration};

/// The longest that a read waits for sound.
const PATIENCE: Duration = Duration::from_millis(500);

/// Whether this macOS lets a program capture the sound.
pub fn is_available() -> bool {
    SoundCapture::is_available()
}

/// A stream of what all programs play, whatever the output.
pub struct Capture(SoundCapture);

impl Capture {
    pub fn open() -> Result<Self, Box<dyn Error>> {
        permissions::screen()?;
        Ok(Self(SoundCapture::start()?))
    }

    /// What plays the sound.
    pub fn output(&self) -> &'static str {
        "the Mac"
    }

    /// Waits for the next buffer of sound, and appends it to `samples`. False
    /// when none came for a while.
    pub fn read(&mut self, samples: &mut Vec<f32>) -> Result<bool, Box<dyn Error>> {
        Ok(self.0.next(PATIENCE, samples)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Command, time::Instant};

    /// Says how much sound comes at a time, and whether any does while the Mac
    /// is silent: Apple documents neither.
    #[test]
    #[ignore = "plays a sound on this Mac, and needs the permission to record its screen"]
    fn hears_what_another_program_plays() {
        let mut capture = Capture::open().unwrap();
        let mut samples = Vec::new();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(1) {
            let before = samples.len();
            let came = capture.read(&mut samples).unwrap();
            let frames = (samples.len() - before) / 2;
            eprintln!("{:?}: {came}, {frames} frames", start.elapsed());
        }
        samples.clear();
        let mut player = Command::new("afplay")
            .arg("/System/Library/Sounds/Submarine.aiff")
            .spawn()
            .unwrap();
        let played = loop {
            capture.read(&mut samples).unwrap();
            if let Some(played) = player.try_wait().unwrap() {
                break played;
            }
        };
        assert!(played.success(), "this Mac cannot play a sound");
        let loudest = samples.iter().fold(0.0_f32, |most, &s| most.max(s.abs()));
        assert!(loudest > 0.0, "{} silent samples", samples.len());
    }
}
