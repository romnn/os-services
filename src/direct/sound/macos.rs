//! Captures what the Mac plays. From macOS 15 on, a tap of Core Audio does that, and
//! keeps the sound from the speakers meanwhile. It needs a permission of its own.
//! Without that, and from macOS 13 on, ScreenCaptureKit does it with the permission
//! for the picture, and the speakers go on playing. Its stream is one of its own, so
//! the sound goes on while the capture of the picture is opened again.

use crate::{
    direct::permissions,
    macos::{
        screen_capture::{Refusal, SoundCapture},
        sound_tap::SoundTap,
    },
};
use std::{error::Error, time::Duration};

/// The longest that a read waits for sound.
const PATIENCE: Duration = Duration::from_millis(100);

/// Whether this macOS lets a program capture the sound.
pub fn is_available() -> bool {
    SoundCapture::is_available()
}

/// What all programs play.
pub enum Capture {
    /// The speakers are silent.
    Tap(SoundTap),
    /// They go on playing.
    Stream(SoundCapture),
}

impl Capture {
    /// With `silent`, the speakers are silent from here on, or this is an error and
    /// they play.
    pub fn open(
        silent: bool,
        wanted: &dyn Fn() -> bool,
        refusal: &Refusal,
    ) -> Result<Self, Box<dyn Error>> {
        for_the_user()?;
        if !silent {
            permissions::screen()?;
            return Ok(Self::Stream(SoundCapture::start(refusal)?));
        }
        if !SoundTap::is_available() {
            return Err("only macOS from 15 on can silence them".into());
        }
        if !SoundTap::is_permitted() {
            return Err("macOS does not let this program record the sound".into());
        }
        if !wanted() {
            return Err("the viewer released the sound".into());
        }
        let tap = SoundTap::start()?;
        for_the_user()?;
        Ok(Self::Tap(tap))
    }

    /// What plays the sound.
    pub fn output(&self) -> &'static str {
        match self {
            Self::Tap(_) => "the Mac, whose speakers are silent",
            Self::Stream(_) => "the Mac",
        }
    }

    /// Waits for the next buffer of sound, and appends it to `samples`. False
    /// on a timeout or when the tap skipped old sound.
    pub fn read(&mut self, samples: &mut Vec<f32>) -> Result<bool, Box<dyn Error>> {
        let came = match self {
            Self::Tap(tap) => tap.next(PATIENCE, samples)?,
            Self::Stream(stream) => stream.next(PATIENCE, samples)?,
        };
        // A switch during a read discards this buffer and the queued ones
        // with the capture, whichever way we recorded them.
        for_the_user()?;
        Ok(came)
    }
}

/// An error while another user is at the screen, whose sound it would be.
fn for_the_user() -> Result<(), &'static str> {
    if SoundTap::is_the_users() {
        Ok(())
    } else {
        Err("another user is at the screen")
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
        let mut capture = Capture::open(false, &|| true, &Refusal::default()).unwrap();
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
