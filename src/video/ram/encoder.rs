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
    message::{Marker, Reach},
    nv12::Nv12Layout,
    openh264,
    scene::{Scene, Scenes},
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

/// Whether FFmpeg enables VideoToolbox's low-latency rate control for `name`.
/// On Intel Macs only H.264 has it; letting Intel HEVC fail over to H.264
/// avoids unbounded HEVC while keeping hardware encoding.
#[cfg(target_os = "macos")]
fn has_low_latency_rate_control(name: &str) -> bool {
    name == "h264_videotoolbox" || (cfg!(target_arch = "aarch64") && name == "hevc_videotoolbox")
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
    pub scene: Scene,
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
    /// What the pictures show that did not come back yet.
    scenes: Scenes,
    /// The time of the last picture, or of the blank one.
    last_pts_ms: i64,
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
            match Self::open_candidate(name, codec, size, quality) {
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

    /// Opens `name`, retrying with VideoToolbox's low-latency rate control when
    /// fast mode fails on a codec that has it.
    fn open_candidate(
        name: &'static str,
        codec: VideoCodec,
        size: (usize, usize),
        quality: QualityTarget,
    ) -> Result<Self, Box<dyn Error>> {
        let opened = Self::with(name, codec, size, quality);
        #[cfg(target_os = "macos")]
        if let Err(reason) = &opened {
            if quality.videotoolbox_fast && has_low_latency_rate_control(name) {
                let (width, height) = size;
                eprintln!(
                    "{name} cannot encode {width}x{height} in fast mode ({reason}); \
                     retrying with low-latency rate control"
                );
                let fallback = QualityTarget {
                    videotoolbox_fast: false,
                    ..quality
                };
                return Self::with(name, codec, size, fallback);
            }
        }
        opened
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
            Codec::open(
                name,
                size,
                fps,
                bitrate,
                #[cfg(target_os = "macos")]
                quality.videotoolbox_fast,
            )
            .map(Inner::Hardware)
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
            scenes: Scenes::default(),
            last_pts_ms: 0,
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

    /// Changes the frame rate and bitrate in place where supported; false otherwise.
    pub fn set_rate(&mut self, fps: u64, kbps: u32) -> bool {
        if fps == self.quality.effective_fps() {
            self.set_bitrate(kbps);
            return true;
        }
        match &mut self.inner {
            Inner::Software(codec) => {
                let fps = fps.min(openh264::MOST_FPS as u64);
                codec.set_rate(fps, kbps);
                self.quality.max_fps = Some(fps);
                self.bitrate = kbps;
                true
            }
            Inner::Hardware(_) => false,
        }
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
    /// Its packet has the time `pts_ms`, or a later one that no picture before had.
    /// After an error, the next one to open is another one.
    pub fn encode(
        &mut self,
        picture: Option<(&Image, Scene)>,
        pts_ms: i64,
    ) -> Result<Vec<Packet>, Box<dyn Error>> {
        let started = Instant::now();
        let pts_ms = pts_ms.max(self.last_pts_ms + 1);
        self.last_pts_ms = pts_ms;
        if let Some((_, scene)) = picture {
            self.scenes.record(pts_ms as u64, scene);
        }
        let mut packets = match (&mut self.inner, picture) {
            (Inner::Hardware(codec), Some((pixels, _))) => match codec.encode(pixels, pts_ms) {
                Ok(packets) => packets,
                #[cfg(target_os = "macos")]
                Err(code)
                    if self.quality.videotoolbox_fast
                        && has_low_latency_rate_control(self.name) =>
                {
                    return self.fallback_encode(picture, pts_ms, code);
                }
                Err(code) => {
                    CANDIDATES.lock().unwrap().failed(self.name);
                    return Err(format!("{} could not encode: {code}", self.name).into());
                }
            },
            (Inner::Hardware(_), None) => Vec::new(),
            (Inner::Software(codec), picture) => {
                #[cfg(windows)]
                let picture = match picture.map(|(pixels, _)| pixels) {
                    Some(Image::Memory(bytes)) => Some(bytes.as_slice()),
                    Some(Image::Texture(_)) => return Err("OpenH264 needs pixels in memory".into()),
                    None => None,
                };
                #[cfg(target_os = "macos")]
                let picture = match picture {
                    Some((frame, _)) => {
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

    /// Reopens this VideoToolbox encoder with low-latency rate control after a
    /// fast-mode encode failure, such as a rejected bitrate change, so hardware
    /// encoding keeps running without interrupting the viewer.
    #[cfg(target_os = "macos")]
    fn fallback_encode(
        &mut self,
        picture: Option<(&Image, Scene)>,
        pts_ms: i64,
        code: i32,
    ) -> Result<Vec<Packet>, Box<dyn Error>> {
        eprintln!(
            "{} could not encode in fast mode ({code}); retrying with low-latency rate control",
            self.name
        );
        let Nv12Layout { width, height, .. } = self.nv12_layout();
        let fallback = QualityTarget {
            videotoolbox_fast: false,
            ..self.quality
        };
        let mut replacement = match Self::with(self.name, self.codec, (width, height), fallback) {
            Ok(encoder) => encoder,
            Err(reason) => {
                CANDIDATES.lock().unwrap().failed(self.name);
                return Err(reason);
            }
        };
        replacement.set_bitrate(self.bitrate);
        let packets = replacement.encode(picture, pts_ms)?;
        *self = replacement;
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
    /// goes, when the screen showed its change and how long it took: for one that
    /// shows a still screen again, since that was found at `found_us`.
    /// A failure here ends the session, as a wire failure does.
    pub fn write(
        &mut self,
        packets: Vec<Packet>,
        wire: &mut Wire,
        reach: Reach,
        capture_us: u64,
        found_us: u64,
        marker: &mut Marker,
    ) -> Result<(usize, bool), WorkerFailure> {
        let (mut bytes, mut keyframe) = (0, false);
        for packet in packets {
            let unit = self.unit(packet).map_err(|reason| wire.fail(reason))?;
            let marked = marker.mark(self.codec, &unit.data, reach, unit.scene, found_us, None);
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
        let scene = self.scenes.at(packet.pts_ms as u64);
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
            scene,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCENE: Scene = Scene {
        changed_us: Some(1),
        pointer: true,
    };
    const CHANGED: Scene = Scene {
        changed_us: Some(2),
        ..SCENE
    };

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
        let encoded = encoder.encode(Some((pixels, SCENE)), pts_ms);
        encoded.expect("frame encodes")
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

    fn on_the_cpu() -> VideoEncoder {
        let quality = QualityTarget::default();
        VideoEncoder::with(openh264::NAME, VideoCodec::H264, (320, 240), quality).unwrap()
    }

    /// The packet of a picture of this shade, or of the last one again. It is a
    /// keyframe, as the encoder declines most other repeats.
    fn encode_shade(encoder: &mut VideoEncoder, shade: Option<(u8, Scene)>, pts_ms: i64) -> Packet {
        let length = encoder.nv12_layout().buffer_len();
        let picture = shade.map(|(shade, scene)| {
            let nv12 = vec![shade; length];
            #[cfg(target_os = "macos")]
            let picture = Image::new((320, 240), Some(&nv12)).unwrap();
            #[cfg(windows)]
            let picture = Image::Memory(nv12);
            (picture, scene)
        });
        let picture = picture.as_ref().map(|(picture, scene)| (picture, *scene));
        encoder.request_keyframe();
        encoder.encode(picture, pts_ms).unwrap().pop().unwrap()
    }

    #[test]
    fn a_repeat_keeps_its_scene_and_a_change_has_its_own() {
        let mut encoder = on_the_cpu();
        for (shade, scene, pts_ms) in [
            (Some(0), SCENE, 17),
            (None, SCENE, 34),
            (Some(200), CHANGED, 51),
            (None, CHANGED, 68),
        ] {
            let shade = shade.map(|shade| (shade, scene));
            let packet = encode_shade(&mut encoder, shade, pts_ms);
            assert_eq!(encoder.unit(packet).unwrap().scene, scene, "{pts_ms}");
        }
    }

    #[test]
    fn a_late_picture_keeps_its_scene_beside_one_of_the_same_time() {
        let mut encoder = on_the_cpu();
        let late = encode_shade(&mut encoder, Some((0, SCENE)), 17);
        let next = encode_shade(&mut encoder, Some((200, CHANGED)), 17);
        assert_eq!((late.pts_ms, next.pts_ms), (17, 18));
        assert_eq!(encoder.unit(late).unwrap().scene, SCENE);
        assert_eq!(encoder.unit(next).unwrap().scene, CHANGED);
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

    /// The encoded size of each of `frames` frames of noise, optionally
    /// changing bitrate before frame `at`. Each frame needs more bits than the
    /// tested bitrates allow, so the sizes follow the bitrate. The noise spans
    /// 32 levels: full-range noise needs more than 1000 kbit/s on hevc_qsv even
    /// at its coarsest quantizer.
    fn noise_sizes(
        name: &'static str,
        codec: VideoCodec,
        quality: QualityTarget,
        frames: i64,
        change: Option<(i64, u32)>,
    ) -> Vec<usize> {
        let mut encoder =
            VideoEncoder::with(name, codec, (1280, 720), quality).expect("encoder opens");
        let mut pixels = vec![128; encoder.nv12_layout().buffer_len()];
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let sizes = (0..frames)
            .map(|frame| {
                if let Some((_, kbps)) = change.filter(|&(at, _)| at == frame) {
                    encoder.set_bitrate(kbps);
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
            .collect();
        #[cfg(target_os = "macos")]
        assert_eq!(
            encoder.quality.videotoolbox_fast, quality.videotoolbox_fast,
            "{name} left fast mode"
        );
        sizes
    }

    #[test]
    #[ignore = "requires a hardware H.264 encoder"]
    fn encoders_apply_a_new_bitrate() {
        #[cfg(not(target_os = "macos"))]
        let cases = [(8000, 1000, false)];
        #[cfg(target_os = "macos")]
        let cases = [(8000, 1000, false), (8000, 2000, true), (2000, 8000, true)];
        for (name, codec) in probed() {
            for (open, next, fast) in cases {
                let quality = QualityTarget {
                    kbps: Some(open),
                    max_fps: Some(30),
                    #[cfg(target_os = "macos")]
                    videotoolbox_fast: fast,
                    ..QualityTarget::default()
                };
                let sizes = noise_sizes(name, codec, quality, 120, Some((60, next)));
                let before: usize = sizes[30..60].iter().sum();
                let after: usize = sizes[90..120].iter().sum();
                let followed = if next < open {
                    after > 0 && after * 2 < before
                } else {
                    before > 0 && before * 2 < after
                };
                assert!(
                    followed,
                    "{name} (fast={fast}) kept its bitrate: {before} bytes in 30 frames at {open} kbit/s, {after} at {next} kbit/s"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires a hardware H.264 encoder"]
    fn encoders_apply_a_bitrate_set_before_the_first_frame() {
        #[cfg(not(target_os = "macos"))]
        let cases = [(8000, 1000, false)];
        #[cfg(target_os = "macos")]
        let cases = [(8000, 1000, false), (2000, 8000, true)];
        for (name, codec) in probed() {
            for (open, next, fast) in cases {
                let quality = QualityTarget {
                    kbps: Some(open),
                    max_fps: Some(30),
                    #[cfg(target_os = "macos")]
                    videotoolbox_fast: fast,
                    ..QualityTarget::default()
                };
                let kept: usize = noise_sizes(name, codec, quality, 60, None)[30..]
                    .iter()
                    .sum();
                let changed: usize = noise_sizes(name, codec, quality, 60, Some((0, next)))[30..]
                    .iter()
                    .sum();
                let followed = if next < open {
                    changed > 0 && changed * 2 < kept
                } else {
                    kept > 0 && kept * 2 < changed
                };
                assert!(
                    followed,
                    "{name} (fast={fast}) kept its bitrate: {changed} bytes in 30 frames after a change to {next} kbit/s before the first frame, {kept} at {open} kbit/s"
                );
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod videotoolbox {
    use super::*;

    const FPS: u64 = 60;
    const TARGETS: [u32; 3] = [8_000, 3_000, 16_000];

    #[test]
    #[ignore = "requires hardware H.264 and H.265 encoders"]
    fn encoders_measure_videotoolbox() {
        let mut failed = Vec::new();
        for size in [(1920, 1080), (3024, 1964)] {
            let scenes = scenes(size);
            for (name, codec) in ffmpeg::NAMES
                .into_iter()
                .zip([VideoCodec::H264, VideoCodec::H265])
            {
                // In the order of the targets, for each mode.
                let mut dropped = [[0; TARGETS.len()]; 2];
                for fast in [false, true] {
                    let quality = QualityTarget {
                        kbps: Some(TARGETS[0]),
                        max_fps: Some(FPS),
                        videotoolbox_fast: fast,
                        ..QualityTarget::default()
                    };
                    let mut encoder = VideoEncoder::with(name, codec, size, quality).unwrap();
                    for (phase, target) in TARGETS.into_iter().enumerate() {
                        encoder.set_bitrate(target);
                        let frames = measure(&mut encoder, &scenes, phase as u64 * FPS * 2);
                        assert_eq!(
                            encoder.quality.videotoolbox_fast, fast,
                            "{name} left fast mode at {target} kbps"
                        );
                        dropped[usize::from(fast)][phase] =
                            report(name, size, fast, target, &frames);
                    }
                }
                let [low_bandwidth, fast] = dropped;
                // Allow a couple of frames of slack for jitter on a shared runner.
                if (0..TARGETS.len()).any(|phase| fast[phase] > low_bandwidth[phase] + 2) {
                    failed.push((name, size, dropped));
                }
            }
        }
        assert!(
            failed.is_empty(),
            "the fast mode dropped more pictures: {failed:?}"
        );
    }

    fn scenes((width, height): (usize, usize)) -> Vec<Image> {
        let mut seed = 41_u32;
        let mut pixels = vec![128; Nv12Layout::packed((width, height)).buffer_len()];
        // Each scene changes the whole image, with the detail of a desktop
        // and with luma levels in the video range.
        (0..8)
            .map(|_| {
                for (y, band) in pixels[..width * height].chunks_mut(width * 16).enumerate() {
                    let mut row = vec![0; width];
                    for tile in row.chunks_mut(16) {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        tile.fill(32 + (seed >> 25) as u8);
                    }
                    for (dy, scanline) in band.chunks_exact_mut(width).enumerate() {
                        scanline.copy_from_slice(&row);
                        scanline[0..width / 2]
                            .iter_mut()
                            .step_by(13)
                            .for_each(|byte| {
                                *byte = if (y + dy) % 4 == 0 { 220 } else { 22 };
                            });
                    }
                }
                Image::new((width, height), Some(&pixels)).expect("a frame")
            })
            .collect()
    }

    fn measure(encoder: &mut VideoEncoder, scenes: &[Image], first: u64) -> Vec<(Duration, usize)> {
        let shown = Scene {
            changed_us: None,
            pointer: true,
        };
        let start = Instant::now();
        (0..FPS * 2)
            .map(|i| {
                let scheduled = Duration::from_micros(i * 1_000_000 / FPS);
                std::thread::sleep(scheduled.saturating_sub(start.elapsed()));
                let keyframe = i == 0 || i == FPS;
                if keyframe {
                    encoder.request_keyframe();
                }
                let expect_idr = keyframe || encoder.first;
                // The still period ends with a scene change without a keyframe
                // request. The later keyframe also sees a different scene.
                let scene = if i < FPS / 2 {
                    0
                } else {
                    i as usize % scenes.len()
                };
                let pts = ((first + i + 1) * 1_000 / FPS) as i64;
                let packets = encoder.encode(Some((&scenes[scene], shown)), pts).unwrap();
                let mut bytes = 0;
                let mut idr = false;
                for packet in packets {
                    assert_eq!(packet.pts_ms, pts, "{} withheld a frame", encoder.name);
                    let unit = encoder.unit(packet).unwrap();
                    idr |= unit.idr;
                    bytes += unit.data.len();
                }
                // Low-latency rate control drops a picture now and then, also one
                // that was to be a keyframe. The report counts what is dropped.
                assert!(
                    idr == expect_idr || bytes == 0 || !encoder.quality.videotoolbox_fast,
                    "{} frame {i}",
                    encoder.name
                );
                (encoder.last_encode, bytes)
            })
            .collect()
    }

    fn report(
        name: &str,
        (w, h): (usize, usize),
        fast: bool,
        target: u32,
        frames: &[(Duration, usize)],
    ) -> usize {
        let mut times: Vec<_> = frames[FPS as usize / 2..]
            .iter()
            .map(|(time, _)| time.as_secs_f64() * 1_000.0)
            .collect();
        times.sort_by(f64::total_cmp);
        let dropped = frames.iter().filter(|(_, bytes)| *bytes == 0).count();
        let rolling_kbps = |count: usize| {
            let max = frames
                .windows(count)
                .map(|window| window.iter().map(|(_, bytes)| bytes).sum::<usize>())
                .max()
                .unwrap();
            max as f64 * 8.0 * FPS as f64 / (count as f64 * 1_000.0)
        };
        let peak = rolling_kbps(FPS as usize);
        let burst = rolling_kbps(2);
        let mode = if fast { "fast" } else { "low-bandwidth" };
        let key = frames[0].1.max(frames[FPS as usize].1);
        let scene = frames[FPS as usize / 2].1;
        eprintln!(
            "videotoolbox: {name} {w}x{h} {mode} at {target} kbps: encode p50 {:.1} ms, p90 {:.1} ms, peak 1 s {peak:.0} kbps, peak 2 frames {burst:.0} kbps, keyframe {key} bytes, scene change {scene} bytes, {dropped} drops",
            times[times.len() / 2],
            times[times.len() * 9 / 10],
        );
        dropped
    }
}
