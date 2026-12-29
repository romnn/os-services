//! Encoding of RAM frames: in hardware with FFmpeg's AMF, NVENC, QSV and
//! VideoToolbox encoders (`ffmpeg`), or else on the CPU (`software`).

use super::{
    ffmpeg::{self, Codec, Packet},
    software::SoftwareCodec,
    Image,
};
use crate::protocol::VideoCodec;
use crate::session::worker::{Wire, WorkerFailure};
use crate::video::{
    annex_b::{extract_parameter_sets, is_annex_b, unit_has_idr, unit_has_parameter_sets},
    CaptureFailure, QualityTarget,
};
use crate::video::{
    bitrate,
    message::{self, Reach},
    nv12::Nv12Layout,
    openh264,
};
use std::{
    error::Error,
    sync::Mutex,
    time::{Duration, Instant},
};

/// The names of the encoders for this machine: FFmpeg's hardware encoders, or
/// `openh264::NAME`. H.265 is optional and offered to the KVM only when
/// present.
#[derive(Clone)]
pub struct EncoderCodecs {
    pub h264: String,
    pub h265: Option<String>,
}

/// The hardware encoders of this computer.
enum Hardware {
    /// No probe has found one. The CPU encodes, and each probe looks again.
    NeverFound,
    /// The ones the last probe found. A later stream starts with them and
    /// skips the probe, which takes seconds (2.2 s with AMF).
    Found(EncoderCodecs),
    /// One that was found failed to open or to encode, as while its driver is
    /// updated. The next probe looks again and does not take the CPU, on which
    /// the stream would stay.
    Failed,
}

static HARDWARE: Mutex<Hardware> = Mutex::new(Hardware::NeverFound);

/// Finds the hardware encoders, or takes the CPU where there never was one.
pub fn probe() -> Result<EncoderCodecs, CaptureFailure> {
    if let Hardware::Found(found) = &*HARDWARE.lock().unwrap() {
        return Ok(found.clone());
    }
    let Some(h264) = ffmpeg::first_encoder("h264") else {
        return match *HARDWARE.lock().unwrap() {
            Hardware::NeverFound => Ok(EncoderCodecs {
                h264: openh264::NAME.into(),
                h265: None,
            }),
            _ => Err(CaptureFailure::EncoderUnavailable),
        };
    };
    let h265 = ffmpeg::first_encoder("hevc");
    if let Some(h265) = &h265 {
        eprintln!("hardware H.265 encoder available: {h265}");
    }
    let found = EncoderCodecs { h264, h265 };
    *HARDWARE.lock().unwrap() = Hardware::Found(found.clone());
    Ok(found)
}

fn hardware_failed() {
    *HARDWARE.lock().unwrap() = Hardware::Failed;
}

impl EncoderCodecs {
    /// The frame rate that the encoders keep up with, of a display that shows
    /// `shown_fps`.
    pub fn native_fps(&self, shown_fps: u64) -> u64 {
        if self.h264 == openh264::NAME {
            shown_fps.min(openh264::MOST_FPS as u64)
        } else {
            shown_fps
        }
    }

    /// The codec this machine encodes for a requested one.
    pub fn resolve(&self, requested: VideoCodec) -> VideoCodec {
        match requested {
            VideoCodec::H265 if self.h265.is_none() => {
                eprintln!("H.265 requested but no hardware encoder; using H.264");
                VideoCodec::H264
            }
            other => other,
        }
    }

    pub fn open(
        &self,
        codec: VideoCodec,
        (width, height): (usize, usize),
        quality: QualityTarget,
    ) -> Result<VideoEncoder, Box<dyn Error>> {
        VideoEncoder::new(self.name(codec), codec, width, height, quality)
    }

    pub fn name(&self, codec: VideoCodec) -> &str {
        match codec {
            VideoCodec::H265 => self.h265.as_ref().expect("resolve returned H.265"),
            VideoCodec::H264 => &self.h264,
        }
    }
}

enum Inner {
    Hardware(Codec),
    Software(SoftwareCodec),
}

/// What a viewer decodes at once: a picture.
pub struct AccessUnit {
    pub data: Vec<u8>,
    pub idr: bool,
    pub has_parameter_sets: bool,
}

pub struct VideoEncoder {
    inner: Inner,
    codec: VideoCodec,
    pub bitrate: u32,
    pub default_kbps: u32,
    first: bool,
    parameter_sets: Vec<u8>,
    /// The picture that the CPU encodes, which it reads from memory.
    #[cfg(target_os = "macos")]
    nv12: Vec<u8>,
    pub last_encode: Duration,
    #[cfg(windows)]
    _timer: ffmpeg::FineTimer,
}

impl VideoEncoder {
    fn new(
        name: &str,
        codec: VideoCodec,
        width: usize,
        height: usize,
        quality: QualityTarget,
    ) -> Result<Self, Box<dyn Error>> {
        let default_kbps = bitrate::default_kbps(codec, width, height);
        let bitrate = quality.effective_kbps(default_kbps);
        let fps = quality.effective_fps();
        let size = (width, height);
        let inner = if name == openh264::NAME {
            SoftwareCodec::open(size, fps, bitrate).map(Inner::Software)
        } else {
            let opened = Codec::open(name, size, fps, bitrate);
            if opened.is_none() {
                hardware_failed();
            }
            opened.map(Inner::Hardware)
        };
        Ok(Self {
            inner: inner.ok_or_else(|| format!("{name} did not open for {width}x{height}"))?,
            codec,
            bitrate,
            default_kbps,
            first: true,
            parameter_sets: Vec::new(),
            #[cfg(target_os = "macos")]
            nv12: Vec::new(),
            last_encode: Duration::ZERO,
            #[cfg(windows)]
            _timer: ffmpeg::FineTimer::start(),
        })
    }

    /// Makes the next frame an IDR. The encoder schedules no IDR: the KVM
    /// asks for a keyframe when a viewer connects and when frames are lost
    /// (PROTOCOL.md), as on the KMS path, and a scheduled IDR of a detailed
    /// desktop (about 500 KB at 1080p) holds the next frames on a KVM's USB
    /// link longer than a viewer waits before it counts a freeze.
    pub fn request_keyframe(&mut self) {
        match &mut self.inner {
            Inner::Hardware(codec) => codec.request_keyframe(),
            Inner::Software(codec) => codec.request_keyframe(),
        }
    }

    /// Changes the bitrate of the running encoder.
    pub fn set_bitrate(&mut self, kbps: u32) {
        match &mut self.inner {
            Inner::Hardware(codec) => codec.set_bitrate(kbps),
            Inner::Software(codec) => codec.set_bitrate(kbps),
        }
        self.bitrate = kbps;
    }

    /// The NV12 layout the encoder reads, where a picture does not bring its own.
    pub fn nv12_layout(&self) -> Nv12Layout {
        match &self.inner {
            Inner::Hardware(codec) => codec.layout,
            Inner::Software(codec) => codec.layout,
        }
    }

    /// Whether it takes a pass of the capture without a change too, and decides
    /// itself whether a still screen is worth another picture.
    pub fn takes_idle(&self) -> bool {
        matches!(self.inner, Inner::Software(_))
    }

    /// Encodes a frame, or without one the last one again, which an encoder can
    /// decline.
    pub fn encode(
        &mut self,
        picture: Option<&Image>,
        pts_ms: i64,
    ) -> Result<Vec<Packet>, Box<dyn Error>> {
        let started = Instant::now();
        let packets = match (&mut self.inner, picture) {
            (Inner::Hardware(codec), Some(picture)) => {
                codec.encode(picture, pts_ms).map_err(|code| {
                    hardware_failed();
                    format!("hardware video encode failed: {code}")
                })?
            }
            (Inner::Hardware(_), None) => Vec::new(),
            (Inner::Software(codec), picture) => {
                #[cfg(target_os = "macos")]
                let picture = match picture {
                    Some(frame) => {
                        let Nv12Layout { width, height, .. } = codec.layout;
                        frame.copy_into(&mut self.nv12, (width, height))?;
                        Some(&self.nv12[..])
                    }
                    None => None,
                };
                codec
                    .encode(picture)
                    .map_err(|code| format!("OpenH264 could not encode: {code}"))?
            }
        };
        self.last_encode = started.elapsed();
        Ok(packets)
    }

    /// Writes the encoded packets as access units; returns the bytes written
    /// and whether one was a keyframe. Every IDR carries its parameter sets
    /// so a decoder can join at any keyframe, and every picture says how long
    /// it took since the screen showed it at `shown_us`. A failure here ends the
    /// session, as a wire failure does.
    pub fn write(
        &mut self,
        packets: Vec<Packet>,
        wire: &mut Wire,
        capture_us: u64,
        shown_us: Option<u64>,
    ) -> Result<(usize, bool), WorkerFailure> {
        let (mut bytes, mut keyframe) = (0, false);
        for packet in packets {
            let unit = self.unit(packet).map_err(|reason| wire.fail(reason))?;
            let marked = message::mark(self.codec, &unit.data, Reach::ALL, shown_us);
            let data = marked.unwrap_or(unit.data);
            wire.write_access_unit(&data, capture_us, unit.idr, unit.has_parameter_sets)?;
            bytes += data.len();
            keyframe |= unit.idr;
        }
        Ok((bytes, keyframe))
    }

    /// The unit to send for a packet: the first one must be an IDR with parameter
    /// sets, which are kept and prepended to every later IDR that lacks them.
    pub fn unit(&mut self, packet: Packet) -> Result<AccessUnit, &'static str> {
        let mut data = packet.data;
        if !is_annex_b(&data) {
            return Err("the encoder wrote a packet without start codes");
        }
        let idr = unit_has_idr(self.codec, &data);
        let has_parameter_sets = unit_has_parameter_sets(self.codec, &data);
        if self.first {
            if !has_parameter_sets || !idr {
                return Err("first access unit does not contain parameter sets and an IDR");
            }
            self.parameter_sets = extract_parameter_sets(self.codec, &data);
            self.first = false;
        } else if idr && !has_parameter_sets {
            data = [&self.parameter_sets[..], &data].concat();
        }
        Ok(AccessUnit {
            data,
            idr,
            has_parameter_sets: has_parameter_sets || idr,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The encoders the probe finds on this computer, with their codecs.
    fn probed() -> Vec<(String, VideoCodec)> {
        let codecs = probe().expect("a hardware H.264 encoder");
        assert_ne!(codecs.h264, openh264::NAME, "no hardware H.264 encoder");
        let mut found = vec![(codecs.h264, VideoCodec::H264)];
        found.extend(codecs.h265.map(|name| (name, VideoCodec::H265)));
        found
    }

    fn encode(encoder: &mut VideoEncoder, pixels: &[u8], pts_ms: i64) -> Vec<Packet> {
        #[cfg(target_os = "macos")]
        let pixels = &Image::new((1280, 720), Some(pixels)).expect("a frame");
        encoder.encode(Some(pixels), pts_ms).expect("frame encodes")
    }

    #[test]
    #[ignore = "requires a hardware H.264 encoder"]
    fn encoders_deliver_each_frame() {
        for (name, codec) in probed() {
            let quality = QualityTarget {
                kbps: Some(4000),
                max_fps: Some(60),
                ..QualityTarget::default()
            };
            let mut encoder =
                VideoEncoder::new(&name, codec, 1280, 720, quality).expect("encoder opens");
            let mut pixels = vec![128; encoder.nv12_layout().buffer_len()];
            // A repeat and the next frame can come within a millisecond.
            for pts in [0, 17, 17, 34, 51, 2000, 2017] {
                pixels[..1280].fill((pts % 200 + 16) as u8);
                let packets = encode(&mut encoder, &pixels, pts);
                // One packet for each frame, from the first on, so the
                // encoder holds no frame back.
                assert_eq!(packets.len(), 1, "{name} withheld frame {pts}");
                assert!(!packets[0].data.is_empty());
                // No later input releases this frame; the encoder must stay
                // usable after an idle desktop resumes.
                if pts == 51 {
                    std::thread::sleep(Duration::from_millis(100));
                    encoder.set_bitrate(3000);
                    encoder.request_keyframe();
                }
            }
        }
    }

    #[test]
    #[ignore = "requires a hardware H.264 encoder"]
    fn encoders_send_an_idr_only_on_request() {
        for (name, codec) in probed() {
            let quality = QualityTarget {
                kbps: Some(4000),
                max_fps: Some(30),
                ..QualityTarget::default()
            };
            let mut encoder =
                VideoEncoder::new(&name, codec, 1280, 720, quality).expect("encoder opens");
            let mut pixels = vec![128; encoder.nv12_layout().buffer_len()];
            // A new bitrate applies to the running session, without an IDR.
            let idrs: Vec<i64> = (0..200)
                .filter(|&frame| {
                    if frame == 60 {
                        encoder.request_keyframe();
                    }
                    if frame == 120 {
                        encoder.set_bitrate(2000);
                    }
                    pixels[..1280].fill((frame % 200 + 16) as u8);
                    let packets = encode(&mut encoder, &pixels, frame * 33);
                    packets
                        .into_iter()
                        .any(|packet| unit_has_idr(codec, &packet.data))
                })
                .collect();
            assert_eq!(idrs, [0, 60], "{name} sent IDRs at other frames");
        }
    }

    /// The encoded size of each of `frames` frames of noise from an encoder
    /// opened at 8000 kbit/s, which changes to 1000 kbit/s before frame
    /// `change`. Each frame needs more bits than either bitrate allows, so
    /// the sizes follow the bitrate. The noise spans 32 levels: full-range
    /// noise needs more than 1000 kbit/s on hevc_qsv even at its coarsest
    /// quantizer.
    fn noise_sizes(name: &str, codec: VideoCodec, frames: i64, change: Option<i64>) -> Vec<usize> {
        let quality = QualityTarget {
            kbps: Some(8000),
            max_fps: Some(30),
            ..QualityTarget::default()
        };
        let mut encoder =
            VideoEncoder::new(name, codec, 1280, 720, quality).expect("encoder opens");
        let mut pixels = vec![128; encoder.nv12_layout().buffer_len()];
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        (0..frames)
            .map(|frame| {
                if change == Some(frame) {
                    encoder.set_bitrate(1000);
                }
                for byte in &mut pixels[..1280 * 720] {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    *byte = 112 + (state as u8 & 31);
                }
                let packets = encode(&mut encoder, &pixels, frame * 33);
                packets.iter().map(|packet| packet.data.len()).sum()
            })
            .collect()
    }

    #[test]
    #[ignore = "requires a hardware H.264 encoder"]
    fn encoders_apply_a_new_bitrate() {
        for (name, codec) in probed() {
            let sizes = noise_sizes(&name, codec, 120, Some(60));
            let before: usize = sizes[30..60].iter().sum();
            let after: usize = sizes[90..120].iter().sum();
            assert!(
                after * 2 < before,
                "{name} kept its bitrate: {before} bytes in 30 frames at 8000 kbit/s, {after} at 1000 kbit/s"
            );
        }
    }

    #[test]
    #[ignore = "requires a hardware H.264 encoder"]
    fn encoders_apply_a_bitrate_set_before_the_first_frame() {
        for (name, codec) in probed() {
            let kept: usize = noise_sizes(&name, codec, 60, None)[30..].iter().sum();
            let changed: usize = noise_sizes(&name, codec, 60, Some(0))[30..].iter().sum();
            assert!(
                changed * 2 < kept,
                "{name} kept its bitrate: {changed} bytes in 30 frames after a change to 1000 kbit/s before the first frame, {kept} without it"
            );
        }
    }
}
