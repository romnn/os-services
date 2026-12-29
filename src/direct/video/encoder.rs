//! The encoders of Windows and macOS (`video::ram`), for the pictures of a viewer.

use super::{Failure, Picture, FPS};
use crate::protocol::VideoCodec;
use crate::video::{
    clock::now_us,
    ram::{Image, VideoEncoder},
    QualityTarget,
};
use std::time::Duration;

/// How often a still screen is sent again, which makes it sharper.
pub const REPEAT: Duration = Duration::from_millis(250);
/// How long the encoder has for a picture before it gets the same one again, for
/// a viewer that needs a keyframe.
pub const FRAME: Duration = Duration::from_micros(1_000_000 / FPS as u64);

/// An open encoder for pictures of one size.
pub struct Encoder {
    encoder: VideoEncoder,
    /// The time of the last picture, whether the encoder dropped that or not; 0
    /// before the first.
    last_us: u64,
}

impl Encoder {
    pub fn open(
        codec: VideoCodec,
        size: (usize, usize),
        fps: u64,
        kbps: i32,
    ) -> Result<Self, Failure> {
        let quality = QualityTarget {
            max_fps: Some(fps),
            ..QualityTarget::default()
        };
        let mut encoder = VideoEncoder::open(codec, size, quality).map_err(Failure::NoEncoder)?;
        // `quality` would allow no more than four times the default for a KVM.
        encoder.set_bitrate(kbps as u32);
        Ok(Self {
            encoder,
            last_us: 0,
        })
    }

    pub fn name(&self) -> String {
        self.encoder.name.to_owned()
    }

    #[cfg(windows)]
    pub fn texture_pool(&self) -> Option<std::sync::Arc<crate::video::ram::texture::Pool>> {
        self.encoder.texture_pool()
    }

    /// How `encode` reads a picture.
    #[cfg(windows)]
    pub fn layout(&self) -> crate::video::nv12::Nv12Layout {
        self.encoder.nv12_layout()
    }

    pub fn set_rate(&mut self, kbps: i32) {
        self.encoder.set_bitrate(kbps as u32);
    }

    /// How long until a screen that stays still is encoded again. A viewer that
    /// needs a keyframe sees nothing until it comes.
    pub fn due_in(&self, keyframe: bool) -> Duration {
        let often = keyframe || self.keeps_picture();
        let pause = if often { FRAME } else { REPEAT };
        pause.saturating_sub(Duration::from_micros(now_us().saturating_sub(self.last_us)))
    }

    /// Whether `encode` works without a picture of a screen that stayed still.
    pub fn keeps_picture(&self) -> bool {
        self.last_us > 0 && self.encoder.takes_idle()
    }

    /// Encodes one picture of the screen as it is now, or the last one again, and
    /// appends it to `pictures` unless the encoder drops it.
    pub fn encode(
        &mut self,
        picture: Option<&Image>,
        shown_us: Option<u64>,
        keyframe: bool,
        pictures: &mut Vec<Picture>,
    ) -> Result<(), Failure> {
        if keyframe {
            self.encoder.request_keyframe();
        }
        self.last_us = now_us();
        let pts_ms = self.last_us as i64 / 1_000;
        let encoded = self.encoder.encode(picture, pts_ms);
        // The next capture gets another encoder.
        let encoded = encoded.map_err(|error| Failure::Changed(error.to_string()));
        for packet in encoded? {
            let unit = self.encoder.unit(packet).map_err(failed)?;
            pictures.push(Picture {
                data: unit.data,
                keyframe: unit.idr,
                captured_us: self.last_us,
                shown_us,
            });
        }
        Ok(())
    }
}

/// A failure of the capture or its encoder that comes back.
pub fn failed(error: impl ToString) -> Failure {
    Failure::Fatal(error.to_string())
}
