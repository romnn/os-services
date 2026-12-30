//! The encoders of Windows and macOS (`video::ram`), for the pictures of a viewer.

use super::{frame_interval, Failure, Picture};
use crate::protocol::VideoCodec;
use crate::video::{
    clock::now_us,
    ram::{Image, VideoEncoder},
    QualityTarget,
};
use std::{collections::VecDeque, time::Duration};

/// How often a still screen is sent again, which makes it sharper.
pub const REPEAT: Duration = Duration::from_millis(250);

/// An open encoder for pictures of one size.
pub struct Encoder {
    encoder: VideoEncoder,
    frame: Duration,
    /// The time of the last picture, whether the encoder dropped that or not; 0
    /// before the first.
    last_us: u64,
    /// When the pointer changed hands, until those pictures come back.
    pointers: VecDeque<(i64, bool)>,
}

impl Encoder {
    pub fn open(
        codec: VideoCodec,
        size: (usize, usize),
        fps: u64,
        kbps: i32,
        #[cfg(target_os = "macos")] videotoolbox_fast: bool,
    ) -> Result<Self, Failure> {
        let quality = QualityTarget {
            max_fps: Some(fps),
            #[cfg(target_os = "macos")]
            videotoolbox_fast,
            native_fps: fps,
            ..QualityTarget::default()
        };
        let mut encoder = VideoEncoder::open(codec, size, quality).map_err(Failure::NoEncoder)?;
        // `quality` would allow no more than four times the default for a KVM.
        encoder.set_bitrate(kbps as u32);
        let frame = frame_interval(encoder.quality.effective_fps() as u32);
        Ok(Self {
            encoder,
            frame,
            last_us: 0,
            pointers: VecDeque::from([(0, true)]),
        })
    }

    #[cfg(windows)]
    pub fn fps(&self) -> u64 {
        self.encoder.quality.effective_fps()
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

    pub fn set_rate(&mut self, fps: u64, kbps: i32) -> bool {
        if self.encoder.set_rate(fps, kbps as u32) {
            self.frame = frame_interval(self.encoder.quality.effective_fps() as u32);
            true
        } else {
            false
        }
    }

    /// How long until a screen that stays still is encoded again. A viewer that
    /// needs a keyframe sees nothing until it comes.
    pub fn due_in(&self, keyframe: bool) -> Duration {
        let often = keyframe || self.keeps_picture();
        let pause = if often { self.frame } else { REPEAT };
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
        picture: Option<(&Image, bool)>,
        shown_us: Option<u64>,
        keyframe: bool,
        pictures: &mut Vec<Picture>,
    ) -> Result<(), Failure> {
        if keyframe {
            self.encoder.request_keyframe();
        }
        // A repeat keeps the setting of the last pixels. Give each new
        // submission a distinct timestamp, as FFmpeg does.
        self.last_us = now_us().max(self.last_us + 1_000);
        let pts_ms = self.last_us as i64 / 1_000;
        let pixels = picture.map(|(pixels, pointer)| {
            if self.pointers.back().unwrap().1 != pointer {
                self.pointers.push_back((pts_ms, pointer));
            }
            pixels
        });
        let encoded = self.encoder.encode(pixels, pts_ms);
        // The next capture gets another encoder.
        let encoded = encoded.map_err(|error| Failure::Changed(error.to_string()));
        for packet in encoded? {
            let pointer = pointer_at(&mut self.pointers, packet.pts_ms);
            // A delayed packet has its own RTP timestamp. The time the
            // screen showed the current picture says nothing about it.
            let (captured_us, shown_us) = if packet.pts_ms == pts_ms {
                (self.last_us, shown_us)
            } else {
                (packet.pts_ms as u64 * 1_000, None)
            };
            let unit = self.encoder.unit(packet).map_err(failed)?;
            pictures.push(Picture {
                data: unit.data,
                keyframe: unit.idr,
                captured_us,
                shown_us,
                pointer,
            });
        }
        Ok(())
    }
}

/// Without B frames packets come in order, even when the encoder holds
/// one back or drops the first picture after a change.
fn pointer_at(changes: &mut VecDeque<(i64, bool)>, pts_ms: i64) -> bool {
    while changes.get(1).is_some_and(|&(at, _)| at <= pts_ms) {
        changes.pop_front();
    }
    changes[0].1
}

/// A failure of the capture or its encoder that comes back.
pub fn failed(error: impl ToString) -> Failure {
    Failure::Fatal(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_packet_keeps_its_pointer_even_across_a_dropped_frame() {
        let mut changes = VecDeque::from([(0, true), (2, false), (4, true)]);
        assert!(pointer_at(&mut changes, 1));
        assert!(!pointer_at(&mut changes, 3));
        assert!(pointer_at(&mut changes, 4));
    }
}
