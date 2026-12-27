//! H.264 on the CPU, for a computer without a hardware encoder that opens. It
//! has the calls of `ffmpeg::Codec`, around OpenH264.

use super::ffmpeg::Packet;
use crate::video::{nv12::Nv12Layout, openh264::OpenH264};
use std::time::Duration;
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
    /// `Encoded::refine_after` of the last frame.
    pub refine_after: Option<Duration>,
}

impl SoftwareCodec {
    pub fn open((width, height): (usize, usize), fps: u64, kbps: u32) -> Option<Self> {
        let encoder = OpenH264::new((width, height), fps as i32, kbps as i32)?;
        let layout = Nv12Layout {
            width,
            height,
            y_stride: width,
            uv_offset: width * height,
            uv_stride: width,
        };
        let samples = (layout.buffer_len() - layout.uv_offset) / 2;
        Some(Self {
            encoder,
            layout,
            last: Vec::new(),
            u: vec![0; samples],
            v: vec![0; samples],
            keyframe: false,
            refine_after: None,
        })
    }

    /// Encodes one frame. None when OpenH264 fails; the log says why.
    pub fn encode(&mut self, nv12: &[u8]) -> Option<Packet> {
        let layout = self.layout;
        let (brightness, colors) = nv12.split_at(layout.uv_offset);
        let still = self.last == nv12;
        if !still {
            self.last.clear();
            self.last.extend_from_slice(nv12);
            for ((color, u), v) in colors.chunks_exact(2).zip(&mut self.u).zip(&mut self.v) {
                (*u, *v) = (color[0], color[1]);
            }
        }
        let picture = YuvPlanarImage {
            y_plane: brightness,
            y_stride: layout.y_stride as u32,
            u_plane: &self.u,
            u_stride: layout.uv_stride as u32 / 2,
            v_plane: &self.v,
            v_stride: layout.uv_stride as u32 / 2,
            width: layout.width as u32,
            height: layout.height as u32,
        };
        let keyframe = std::mem::take(&mut self.keyframe);
        let encoded = self.encoder.encode(&picture, still, keyframe)?;
        self.refine_after = encoded.refine_after;
        Some(Packet {
            data: encoded.data.to_vec(),
            key: encoded.keyframe,
        })
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        self.encoder.kbps = kbps as i32;
    }

    /// Makes the next frame an IDR.
    pub fn request_keyframe(&mut self) {
        self.keyframe = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yuv::{YuvChromaSubsampling, YuvPlanarImageMut};

    const SIZE: (usize, usize) = (320, 240);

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
        // From the second picture on, OpenH264 divides the work by the time that
        // each part took, so no two streams are the same.
        let packet = software.encode(&nv12).unwrap();
        let expected = openh264.encode(&planes.to_fixed(), false, false).unwrap();
        assert!(packet.data == expected.data && packet.key);
        assert!(!software.encode(&nv12).unwrap().key);
        software.request_keyframe();
        assert!(software.encode(&nv12).unwrap().key);
        assert!(!software.encode(&nv12).unwrap().key);
    }
}
