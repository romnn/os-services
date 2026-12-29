//! Captures what the Mac plays, through ScreenCaptureKit, from macOS 13 on. It
//! needs the same permission as the picture. The stream is one of its own, so
//! the sound goes on while the capture of the picture is opened again.

use crate::{
    direct::permissions,
    macos::screen_capture::{Refusal, SoundCapture},
};
use std::{error::Error, time::Duration};

/// The longest that a read waits for sound.
const PATIENCE: Duration = Duration::from_millis(500);

/// Whether this macOS lets a program capture the sound.
pub fn is_available() -> bool {
    SoundCapture::is_available()
}

/// A stream of what all programs play.
pub struct Capture(SoundCapture);

impl Capture {
    pub fn open(refusal: &Refusal) -> Result<Self, Box<dyn Error>> {
        permissions::screen()?;
        Ok(Self(SoundCapture::start(refusal)?))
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

    /// Captures for this long, says what came, and returns the loudest sample.
    fn listen(capture: &mut Capture, to: &str, time: Duration) -> f32 {
        let (mut samples, mut frames, mut gaps) = (Vec::new(), Vec::new(), Vec::new());
        let start = Instant::now();
        let mut last = start;
        while start.elapsed() < time {
            let before = samples.len();
            if capture.read(&mut samples).unwrap() {
                frames.push((samples.len() - before) / 2);
                gaps.push(last.elapsed());
                last = Instant::now();
            }
        }
        let loudest = samples.iter().fold(0.0_f32, |most, &s| most.max(s.abs()));
        eprintln!(
            "{to}: {} buffers in {time:?}, loudest sample {loudest}",
            frames.len()
        );
        eprintln!(
            "  frames in each: {:?} to {:?}",
            frames.iter().min(),
            frames.iter().max()
        );
        eprintln!(
            "  time between them: {:?} to {:?}",
            gaps.iter().min(),
            gaps.iter().max()
        );
        loudest
    }

    #[test]
    #[ignore = "plays a sound on this Mac, and needs the permission to record its screen"]
    fn hears_what_another_program_plays() {
        let mut capture = Capture::open(&Refusal::default()).unwrap();
        listen(&mut capture, "silence", Duration::from_secs(2));
        let mut player = Command::new("afplay")
            .arg("/System/Library/Sounds/Submarine.aiff")
            .spawn()
            .unwrap();
        let loudest = listen(&mut capture, "afplay", Duration::from_secs(4));
        eprintln!("afplay ended: {:?}", player.try_wait().unwrap());
        // Fails when it has ended already.
        let _ = player.kill();
        player.wait().unwrap();
        assert!(loudest > 0.0);
    }
}
