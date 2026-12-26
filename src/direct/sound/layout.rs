//! How ScreenCaptureKit lays out the samples of a buffer of sound. Apple
//! documents the rate and the channels, which are those that the stream asks
//! for. Its examples expect floating-point numbers, each channel by itself.

use super::{CHANNELS, RATE};

/// `GuestSoundLayout` in `screen_capture.m`.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Layout {
    pub rate: f64,
    pub channels: u32,
    /// The samples are 32-bit floating-point numbers.
    pub floats: bool,
    /// All samples of a channel come before those of the next one. Otherwise
    /// the channels take turns.
    pub planar: bool,
}

impl Layout {
    /// Appends the samples of a buffer to `samples`, where the channels take
    /// turns. An error for sound that Opus cannot get this way.
    pub fn append(&self, buffer: &[f32], samples: &mut Vec<f32>) -> Result<(), String> {
        let wanted = self.floats && self.rate == f64::from(RATE);
        if !wanted || self.channels as usize != CHANNELS {
            return Err(format!("macOS hands over sound of another kind: {self:?}"));
        }
        if self.planar {
            let (left, right) = buffer.split_at(buffer.len() / CHANNELS);
            samples.extend(left.iter().zip(right).flat_map(|(&l, &r)| [l, r]));
        } else {
            samples.extend(buffer);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLANAR: Layout = Layout {
        rate: 48_000.0,
        channels: 2,
        floats: true,
        planar: true,
    };

    #[test]
    fn the_channels_take_turns() {
        // What is left of the buffer before stays in front.
        let mut samples = vec![0.0, 0.0];
        PLANAR
            .append(&[0.1, 0.2, 0.3, -0.1, -0.2, -0.3], &mut samples)
            .unwrap();
        assert_eq!(samples, [0.0, 0.0, 0.1, -0.1, 0.2, -0.2, 0.3, -0.3]);

        let interleaved = Layout {
            planar: false,
            ..PLANAR
        };
        let mut samples = Vec::new();
        interleaved
            .append(&[0.1, -0.1, 0.2, -0.2], &mut samples)
            .unwrap();
        assert_eq!(samples, [0.1, -0.1, 0.2, -0.2]);
    }

    #[test]
    fn sound_of_another_kind_is_refused() {
        let others = [
            Layout {
                rate: 44_100.0,
                ..PLANAR
            },
            Layout {
                channels: 1,
                ..PLANAR
            },
            Layout {
                floats: false,
                ..PLANAR
            },
        ];
        for other in others {
            let mut samples = Vec::new();
            let error = other.append(&[0.5; 4], &mut samples).unwrap_err();
            assert!(error.contains("another kind"), "{error}");
            assert!(samples.is_empty());
        }
    }
}
