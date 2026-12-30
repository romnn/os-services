//! H.264 on the CPU, for a computer without a hardware encoder that opens. It
//! has the calls of `ffmpeg::Codec`, around OpenH264.

use super::ffmpeg::Packet;
use crate::video::{nv12::Nv12Layout, openh264::OpenH264};
use std::time::Instant;
use yuv::YuvPlanarImage;

/// An open encoder for NV12 frames of one size.
pub struct SoftwareCodec {
    encoder: OpenH264,
    /// The NV12 layout that `encode` reads.
    pub layout: Nv12Layout,
    /// The last frame, and its colors, which OpenH264 takes in two planes.
    last: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    keyframe: bool,
}

impl SoftwareCodec {
    pub fn open((width, height): (usize, usize), fps: u64, kbps: u32) -> Option<Self> {
        let encoder = OpenH264::new((width, height), fps as i32, kbps as i32)?;
        let layout = Nv12Layout::packed((width, height));
        let samples = (layout.buffer_len() - layout.uv_offset) / 2;
        Some(Self {
            encoder,
            layout,
            last: Vec::new(),
            u: vec![0; samples],
            v: vec![0; samples],
            keyframe: false,
        })
    }

    /// Encodes one frame, or the last one again. That can give no packet, and
    /// does so before the first frame. An error is OpenH264's.
    pub fn encode(&mut self, nv12: Option<&[u8]>, pts_ms: i64) -> Result<Vec<Packet>, i32> {
        let layout = self.layout;
        // An idle desktop sends the same frame again too.
        let new = nv12.filter(|&nv12| nv12 != self.last);
        if let Some(nv12) = new {
            self.last.clear();
            self.last.extend_from_slice(nv12);
            let colors = nv12[layout.uv_offset..].chunks_exact(2);
            for ((color, u), v) in colors.zip(&mut self.u).zip(&mut self.v) {
                (*u, *v) = (color[0], color[1]);
            }
        }
        if self.last.is_empty() {
            return Ok(Vec::new());
        }
        let picture = YuvPlanarImage {
            y_plane: &self.last[..layout.uv_offset],
            y_stride: layout.y_stride as u32,
            u_plane: &self.u,
            u_stride: layout.uv_stride as u32 / 2,
            v_plane: &self.v,
            v_stride: layout.uv_stride as u32 / 2,
            width: layout.width as u32,
            height: layout.height as u32,
        };
        let keyframe = std::mem::take(&mut self.keyframe);
        let encoded = self
            .encoder
            .encode(&picture, new.is_none(), keyframe, Instant::now())?;
        let packet = encoded.map(|encoded| Packet {
            pts_ms,
            data: encoded.data.to_vec(),
        });
        Ok(packet.into_iter().collect())
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        self.encoder.set_kbps(kbps as i32, Instant::now());
    }

    pub fn set_rate(&mut self, fps: u64, kbps: u32) {
        self.encoder.framerate = (fps as i32).min(crate::video::openh264::MOST_FPS);
        self.encoder.set_kbps(kbps as i32, Instant::now());
    }

    /// Makes the next frame an IDR.
    pub fn request_keyframe(&mut self) {
        self.keyframe = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{protocol::VideoCodec, video::annex_b::unit_has_idr};
    use yuv::{YuvChromaSubsampling, YuvPlanarImageMut};

    const SIZE: (usize, usize) = (320, 240);

    fn is_keyframe(packet: &Packet) -> bool {
        unit_has_idr(VideoCodec::H264, &packet.data)
    }

    #[test]
    fn the_first_picture_is_that_of_the_same_planes() {
        let mut software = SoftwareCodec::open(SIZE, 60, 2_000).unwrap();
        let layout = software.layout;
        let mut nv12 = vec![0; layout.buffer_len()];
        let mut planes = YuvPlanarImageMut::alloc(320, 240, YuvChromaSubsampling::Yuv420);
        for y in 0..240 {
            for x in 0..320 {
                let brightness = (x * y % 200) as u8;
                nv12[y * layout.y_stride + x] = brightness;
                planes.y_plane.borrow_mut()[y * 320 + x] = brightness;
            }
        }
        for y in 0..120 {
            for x in 0..160 {
                let (blue, red) = ((x + 40) as u8, (y + 90) as u8);
                let at = layout.uv_offset + y * layout.uv_stride + x * 2;
                nv12[at..at + 2].copy_from_slice(&[blue, red]);
                planes.u_plane.borrow_mut()[y * 160 + x] = blue;
                planes.v_plane.borrow_mut()[y * 160 + x] = red;
            }
        }
        let mut openh264 = OpenH264::new(SIZE, 60, 2_000).unwrap();
        assert!(software.encode(None, 0).unwrap().is_empty());
        // From the second picture on, OpenH264 divides the work by the time that
        // each part took, so no two streams are the same.
        let packets = software.encode(Some(&nv12), 17).unwrap();
        assert_eq!(packets[0].pts_ms, 17);
        let expected = openh264.encode(&planes.to_fixed(), false, false, Instant::now());
        let expected = expected.unwrap().unwrap();
        assert!(packets[0].data == expected.data && is_keyframe(&packets[0]));
        assert!(software.encode(None, 0).unwrap().is_empty());
        software.request_keyframe();
        let repeat = software.encode(None, 34).unwrap();
        assert_eq!(repeat[0].pts_ms, 34);
        assert!(is_keyframe(&repeat[0]));
        // The pointer moved.
        nv12[0] ^= 1;
        assert!(!is_keyframe(&software.encode(Some(&nv12), 51).unwrap()[0]));
    }
}
