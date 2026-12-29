//! Encoding the desktop: in hardware with FFmpeg's AMF, NVENC, QSV and
//! VideoToolbox encoders (`ffmpeg`), or else on the CPU (`software`).

use super::{
    candidates::Candidates,
    ffmpeg::{self, Codec, Packet},
    software::SoftwareCodec,
    Image,
};
use crate::protocol::VideoCodec;
use crate::session::worker::{Wire, WorkerFailure};
use crate::video::{
    annex_b::{extract_parameter_sets, is_annex_b, unit_has_idr, unit_has_parameter_sets},
    QualityTarget,
};
use crate::video::{
    bitrate,
    message::{self, Reach},
    nv12::Nv12Layout,
    openh264,
};
use std::{
    error::Error,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

/// The encoders of this computer, for the one stream that there is at a time.
static CANDIDATES: LazyLock<Mutex<Candidates>> = LazyLock::new(|| {
    let names = [&ffmpeg::NAMES[..], &[openh264::NAME]].concat();
    Mutex::new(Candidates::new(names))
});

/// The KVM registers H.265 once for all viewers, even if an encoder failed
/// during the current stream.
pub fn has_h265(size: (usize, usize), native_fps: u64) -> bool {
    let quality = QualityTarget {
        native_fps,
        ..QualityTarget::default()
    };
    let found = ffmpeg::NAMES.into_iter().find(|name| {
        name.contains("hevc") && VideoEncoder::with(name, VideoCodec::H265, size, quality).is_ok()
    });
    if let Some(name) = found {
        eprintln!("hardware H.265 encoder available: {name}");
    }
    found.is_some()
}

/// Gives the encoders that failed another chance, for a new viewer.
pub fn forget_failures() {
    CANDIDATES.lock().unwrap().forget_failures();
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
    pub name: &'static str,
    pub codec: VideoCodec,
    /// What it was opened with, up to the frame rate that it keeps up with.
    pub quality: QualityTarget,
    pub bitrate: u32,
    pub default_kbps: u32,
    /// The viewer still needs the first keyframe, even after a successful probe.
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
    /// Opens the first encoder that can encode pictures of this size, in hardware or
    /// else, for H.264, on the CPU. The log says why others cannot.
    pub fn open(
        codec: VideoCodec,
        size: (usize, usize),
        quality: QualityTarget,
    ) -> Result<Self, String> {
        let (width, height) = size;
        let candidates = CANDIDATES.lock().unwrap().of(codec, size);
        for name in candidates {
            match Self::with(name, codec, size, quality) {
                Ok(encoder) => return Ok(encoder),
                Err(reason) => {
                    eprintln!("{name} cannot encode {width}x{height}: {reason}");
                    CANDIDATES.lock().unwrap().failed(name);
                }
            }
        }
        let codec = match codec {
            VideoCodec::H264 => "H.264",
            VideoCodec::H265 => "H.265",
        };
        Err(format!("no encoder for {codec} at {width}x{height}"))
    }

    /// Opens this encoder. One in hardware has encoded a blank picture then: it can
    /// open for a size that it does not encode.
    pub(super) fn with(
        name: &'static str,
        codec: VideoCodec,
        size: (usize, usize),
        mut quality: QualityTarget,
    ) -> Result<Self, Box<dyn Error>> {
        let is_software = name == openh264::NAME;
        if is_software {
            quality = quality.limited_to(openh264::MOST_FPS as u64);
        }
        let default_kbps = bitrate::default_kbps(codec, size.0, size.1);
        let bitrate = quality.effective_kbps(default_kbps);
        let fps = quality.effective_fps();
        let inner = if is_software {
            SoftwareCodec::open(size, fps, bitrate).map(Inner::Software)
        } else {
            Codec::open(name, size, fps, bitrate).map(Inner::Hardware)
        };
        let mut encoder = Self {
            inner: inner.ok_or("it does not open")?,
            name,
            codec,
            quality,
            bitrate,
            default_kbps,
            first: true,
            parameter_sets: Vec::new(),
            #[cfg(target_os = "macos")]
            nv12: Vec::new(),
            last_encode: Duration::ZERO,
            #[cfg(windows)]
            _timer: ffmpeg::FineTimer::start(),
        };
        if let Inner::Hardware(codec) = &mut encoder.inner {
            for packet in codec.encode_blank()? {
                encoder.unit(packet)?;
            }
            encoder.request_keyframe();
        }
        Ok(encoder)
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

    pub fn set_fps(&mut self, fps: u64) -> bool {
        let Inner::Hardware(codec) = &mut self.inner else {
            return false;
        };
        if !codec.set_fps(fps) {
            return false;
        }
        self.quality.native_fps = fps;
        true
    }

    /// The NV12 layout the encoder reads, where a picture does not bring its own.
    pub fn nv12_layout(&self) -> Nv12Layout {
        match &self.inner {
            Inner::Hardware(codec) => codec.layout,
            Inner::Software(codec) => codec.layout,
        }
    }

    #[cfg(windows)]
    pub fn texture_pool(&self) -> Option<std::sync::Arc<super::texture::Pool>> {
        match &self.inner {
            Inner::Hardware(codec) => codec.texture_pool(),
            Inner::Software(_) => None,
        }
    }

    /// Whether it takes a pass of the capture without a change too, and decides
    /// itself whether a still screen is worth another picture.
    pub fn takes_idle(&self) -> bool {
        matches!(self.inner, Inner::Software(_))
    }

    /// Encodes a frame, or without one the last one again, which an encoder can
    /// decline.
    /// After an error, the next one to open is another one.
    pub fn encode(
        &mut self,
        picture: Option<&Image>,
        pts_ms: i64,
    ) -> Result<Vec<Packet>, Box<dyn Error>> {
        let started = Instant::now();
        let mut packets = match (&mut self.inner, picture) {
            (Inner::Hardware(codec), Some(picture)) => {
                codec.encode(picture, pts_ms).map_err(|code| {
                    CANDIDATES.lock().unwrap().failed(self.name);
                    format!("{} could not encode: {code}", self.name)
                })?
            }
            (Inner::Hardware(_), None) => Vec::new(),
            (Inner::Software(codec), picture) => {
                #[cfg(windows)]
                let picture = match picture {
                    Some(Image::Memory(bytes)) => Some(bytes.as_slice()),
                    Some(Image::Texture(_)) => return Err("OpenH264 needs pixels in memory".into()),
                    None => None,
                };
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
                    .encode(picture, pts_ms)
                    .map_err(|code| format!("OpenH264 could not encode: {code}"))?
            }
        };
        self.last_encode = started.elapsed();
        if self.first {
            self.wait_for_keyframe(&mut packets);
        }
        Ok(packets)
    }

    /// The encoder consumes a keyframe request even when it drops the
    /// picture. No delta can be decoded until a keyframe gets through.
    fn wait_for_keyframe(&mut self, packets: &mut Vec<Packet>) {
        let first = packets
            .iter()
            .position(|packet| unit_has_idr(self.codec, &packet.data));
        if let Some(index) = first {
            packets.drain(..index);
            self.first = false;
        } else {
            packets.clear();
            self.request_keyframe();
        }
    }

    /// Writes the encoded packets as access units and returns the byte count
    /// and whether one was a keyframe. Every IDR carries its parameter sets so
    /// a decoder can join at any keyframe. Each picture says where the mouse
    /// goes and how long it took since the screen showed it at `shown_us`.
    /// A failure here ends the session, as a wire failure does.
    pub fn write(
        &mut self,
        packets: Vec<Packet>,
        wire: &mut Wire,
        reach: Reach,
        capture_us: u64,
        shown_us: Option<u64>,
    ) -> Result<(usize, bool), WorkerFailure> {
        let (mut bytes, mut keyframe) = (0, false);
        for packet in packets {
            let unit = self.unit(packet).map_err(|reason| wire.fail(reason))?;
            let marked = message::mark(self.codec, &unit.data, reach, shown_us, None, true);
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
        if self.parameter_sets.is_empty() {
            if !has_parameter_sets || !idr {
                return Err("first access unit does not contain parameter sets and an IDR");
            }
            self.parameter_sets = extract_parameter_sets(self.codec, &data);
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

    /// The first hardware encoder of this computer for each codec.
    fn probed() -> Vec<(&'static str, VideoCodec)> {
        let codecs = [VideoCodec::H264, VideoCodec::H265];
        let found = codecs.into_iter().filter_map(|codec| {
            let opened = VideoEncoder::open(codec, (1280, 720), QualityTarget::default());
            Some((opened.ok()?.name, codec))
        });
        let found: Vec<_> = found.collect();
        assert_ne!(found[0].0, openh264::NAME, "no hardware H.264 encoder");
        found
    }

    fn encode(encoder: &mut VideoEncoder, pixels: &[u8], pts_ms: i64) -> Vec<Packet> {
        #[cfg(target_os = "macos")]
        let pixels = &Image::new((1280, 720), Some(pixels)).expect("a frame");
        #[cfg(windows)]
        let pixels = &Image::Memory(pixels.to_vec());
        encoder.encode(Some(pixels), pts_ms).expect("frame encodes")
    }

    #[test]
    fn a_dropped_first_picture_still_needs_a_keyframe() {
        let codec = VideoCodec::H264;
        let mut encoder =
            VideoEncoder::with(openh264::NAME, codec, (320, 240), QualityTarget::default())
                .unwrap();
        let packet = |kind| Packet {
            pts_ms: 0,
            data: vec![0, 0, 1, kind, 1],
        };
        // Only the discarded blank picture carried the parameter sets.
        let blank = Packet {
            pts_ms: 0,
            data: vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3],
        };
        encoder.unit(blank).unwrap();
        encoder.wait_for_keyframe(&mut Vec::new());
        let mut packets = vec![packet(0x41)];
        encoder.wait_for_keyframe(&mut packets);
        assert!(packets.is_empty());
        assert!(encoder.first);

        packets.push(packet(0x65));
        encoder.wait_for_keyframe(&mut packets);
        let unit = encoder.unit(packets.pop().unwrap()).unwrap();
        assert!(unit.idr && unit_has_parameter_sets(codec, &unit.data));
        assert!(!encoder.first);
    }

    /// Without a hardware encoder it is the one on the CPU.
    #[test]
    fn every_computer_encodes_h264() {
        let size = (1920, 1080);
        let encoder = VideoEncoder::open(VideoCodec::H264, size, QualityTarget::default());
        let encoder = encoder.unwrap_or_else(|error| panic!("{error}"));
        let Nv12Layout { width, height, .. } = encoder.nv12_layout();
        assert_eq!((width, height), size);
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
                VideoEncoder::with(name, codec, (1280, 720), quality).expect("encoder opens");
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
                VideoEncoder::with(name, codec, (1280, 720), quality).expect("encoder opens");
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
    fn noise_sizes(
        name: &'static str,
        codec: VideoCodec,
        frames: i64,
        change: Option<i64>,
    ) -> Vec<usize> {
        let quality = QualityTarget {
            kbps: Some(8000),
            max_fps: Some(30),
            ..QualityTarget::default()
        };
        let mut encoder =
            VideoEncoder::with(name, codec, (1280, 720), quality).expect("encoder opens");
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
            let sizes = noise_sizes(name, codec, 120, Some(60));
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
            let kept: usize = noise_sizes(name, codec, 60, None)[30..].iter().sum();
            let changed: usize = noise_sizes(name, codec, 60, Some(0))[30..].iter().sum();
            assert!(
                changed * 2 < kept,
                "{name} kept its bitrate: {changed} bytes in 30 frames after a change to 1000 kbit/s before the first frame, {kept} without it"
            );
        }
    }
}
