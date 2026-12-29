//! The encoders of Windows and macOS (`video::ram`), for the pictures of a viewer.

use super::{Failure, Picture, FPS};
use crate::protocol::VideoCodec;
use crate::video::{
    clock::now_us,
    ram::{self, Image, VideoEncoder},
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
    name: String,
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
        let missing = |error: &dyn ToString| Failure::NoEncoder(error.to_string());
        let codecs = ram::probe().map_err(|error| missing(&error))?;
        let name = match codec {
            VideoCodec::H264 => Some(codecs.h264.clone()),
            VideoCodec::H265 => codecs.h265.clone(),
        };
        let name = name.ok_or_else(|| missing(&"this computer has no H.265 encoder"))?;
        let quality = QualityTarget {
            max_fps: Some(fps),
            ..QualityTarget::default()
        };
        let opened = codecs.open(codec, size, quality);
        let mut encoder = opened.map_err(|error| missing(&error))?;
        // `quality` would allow no more than four times the default for a KVM.
        encoder.set_bitrate(kbps as u32);
        Ok(Self {
            encoder,
            name,
            last_us: 0,
        })
    }

    pub fn name(&self) -> String {
        self.name.clone()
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
        self.has_picture() && self.encoder.takes_idle()
    }

    /// Whether this encoder has received its first picture.
    pub fn has_picture(&self) -> bool {
        self.last_us > 0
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
        for packet in encoded.map_err(failed)? {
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
