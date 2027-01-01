//! The video service: display selection, capture, encoding and the stream
//! the KVM receives. Linux captures the scanout through KMS and encodes it
//! with VAAPI or NVENC without a CPU copy (`kms`). Windows and macOS pass native
//! frames to hardware encoders (`ram`). Without one, the CPU encodes
//! (`openh264`).

pub mod annex_b;
pub mod bitrate;
mod capture_failure;
pub mod clock;
#[cfg(any(windows, test))]
pub mod desktop;
pub mod display;
#[cfg(target_os = "linux")]
pub mod kms;
pub mod message;
#[cfg(any(not(target_os = "linux"), test))]
pub(crate) mod nv12;
pub mod openh264;
#[cfg(target_os = "linux")]
pub mod pointer;
#[cfg(not(target_os = "linux"))]
pub mod ram;
pub mod scene;
pub mod schedule;
pub mod snapshot;
pub mod stream;
pub mod telemetry;
#[cfg(target_os = "linux")]
pub mod wayland;
#[cfg(target_os = "linux")]
pub mod x11;

pub use capture_failure::CaptureFailure;
#[cfg(target_os = "linux")]
pub use kms::{KmsPipeline as PlatformPipeline, Source};
#[cfg(not(target_os = "linux"))]
pub use ram::{RamPipeline as PlatformPipeline, Source};

use crate::protocol::{SnapshotRequest, VideoConfig};
use crate::session::worker::{ServiceReplier, Wire, WorkerFailure};
use std::time::{Duration, Instant};

/// The most frames a second that a capture takes, of a display that shows as
/// many.
pub const FPS: u64 = 120;
pub const FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / FPS);
/// How long a new capture or encoder has to produce its first frame.
pub const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);

/// Recovery IDRs answer keyframe requests at most this often. The KVM
/// repeats a request while its decoder waits, and keying again inside the
/// window starts a request, IDR, burst, stall, request loop under
/// congestion.
const RECOVERY_IDR_HOLDOFF: Duration = Duration::from_millis(700);

/// True while the last recovery IDR is recent enough to answer a keyframe
/// request by itself.
pub fn within_idr_holdoff(last_idr: Option<Instant>) -> bool {
    last_idr.is_some_and(|at| at.elapsed() < RECOVERY_IDR_HOLDOFF)
}

/// The largest size that `video.capabilities` advertises.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub const ADVERTISED_MAX: (usize, usize) = (
    crate::protocol::CAPTURE_MAX_WIDTH as usize,
    crate::protocol::CAPTURE_MAX_HEIGHT as usize,
);

/// The size of a stream for a display of `size`: the display's own, or the
/// largest one of its shape within what `video.capabilities` advertises.
#[cfg(target_os = "macos")]
pub fn fit_advertised(size: (usize, usize)) -> (usize, usize) {
    fit_size(size, ADVERTISED_MAX)
}

/// The largest even size of `size`'s shape that fits within `max`, without enlarging.
pub fn fit_size((width, height): (usize, usize), (max_w, max_h): (usize, usize)) -> (usize, usize) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    let (w, h) = if width <= max_w && height <= max_h {
        (width, height)
    } else if max_w as u64 * height as u64 <= max_h as u64 * width as u64 {
        (
            max_w,
            (height as u64 * max_w as u64 / width as u64) as usize,
        )
    } else {
        (
            (width as u64 * max_h as u64 / height as u64) as usize,
            max_h,
        )
    };
    // NV12 chroma samples cover two pixels on each axis.
    ((w & !1).max(2), (h & !1).max(2))
}

/// The quality fields of a video.config. `kbps` overrides the default
/// bitrate; `max_fps` caps the frame rate below the native rate, which is that
/// of the display. None means the encoder default.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QualityTarget {
    pub kbps: Option<u32>,
    pub max_fps: Option<u64>,
    pub native_fps: u64,
    #[cfg(target_os = "macos")]
    pub videotoolbox_fast: bool,
}

impl Default for QualityTarget {
    fn default() -> Self {
        Self {
            kbps: None,
            max_fps: None,
            native_fps: FPS,
            #[cfg(target_os = "macos")]
            videotoolbox_fast: false,
        }
    }
}

impl QualityTarget {
    pub fn from_config(config: VideoConfig, native_fps: u64) -> Self {
        let max_fps = u64::from(config.maximum_fps);
        Self {
            kbps: (config.target_kbps != 0).then_some(config.target_kbps),
            max_fps: (max_fps != 0 && max_fps < native_fps).then_some(max_fps),
            native_fps,
            #[cfg(target_os = "macos")]
            videotoolbox_fast: false,
        }
    }

    /// The same for an encoder that keeps up with no more than `fps`.
    #[cfg(any(not(target_os = "linux"), test))]
    pub fn limited_to(self, fps: u64) -> Self {
        let native_fps = self.native_fps.min(fps);
        Self {
            max_fps: self.max_fps.filter(|&max| max < native_fps),
            native_fps,
            ..self
        }
    }

    pub fn effective_fps(&self) -> u64 {
        self.max_fps.unwrap_or(self.native_fps)
    }

    /// The requested bitrate, capped at four times the default.
    pub fn effective_kbps(&self, default_kbps: u32) -> u32 {
        self.kbps.map_or(default_kbps, |kbps| {
            kbps.min(default_kbps.saturating_mul(4))
        })
    }

    /// The video.status target_kbps field: 0 where the default applies.
    pub fn applied_kbps(&self, default_kbps: u32) -> u32 {
        self.kbps.map_or(0, |_| self.effective_kbps(default_kbps))
    }

    /// The video.status maximum_fps field: 0 where the native rate applies.
    pub fn applied_maximum_fps(&self) -> u32 {
        self.max_fps.map_or(0, |fps| fps as u32)
    }
}

/// What the streaming thread asks the pipeline to encode.
pub struct EncoderRequest {
    /// The display the stream shows. The KMS pipeline captures by it; the
    /// RAM pipelines encode what the streaming thread captures.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub display: String,
    pub width: usize,
    pub height: usize,
    /// The frame rate without a limit of the KVM: `Display::shown_fps`.
    pub native_fps: u64,
    /// `Display::reach`. The KMS pipeline finds it out itself.
    #[cfg(not(target_os = "linux"))]
    pub reach: message::Reach,
    pub config: VideoConfig,
}

/// The encoder a pipeline configured.
pub struct Configured {
    /// The name of the encoder, for the log.
    pub encoder: String,
    pub bitrate: u32,
    pub native_fps: u64,
    /// The NV12 layout the encoder reads, which the capture writes.
    /// On macOS, where a frame brings its own, only the size counts.
    #[cfg(not(target_os = "linux"))]
    pub layout: nv12::Nv12Layout,
    /// Whether the encoder also takes the passes of the capture without a
    /// change.
    #[cfg(not(target_os = "linux"))]
    pub takes_idle: bool,
}

/// What one pass of the streaming thread's `Source` did. Each platform's
/// `Source` has the same methods: `open`, `next`, `reopen`, `close`,
/// `keyframe_requested` and `stream_reset`.
// A KMS pass is always Idle.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub enum Captured {
    /// A frame went to the worker.
    Frame,
    /// Nothing new on the desktop.
    Idle,
    /// The display no longer matches the capture: place it again.
    DisplayChanged,
}

/// Paces the KMS streaming thread to the native frame rate. The Windows and
/// macOS capturers wait for frames themselves.
#[cfg(target_os = "linux")]
pub struct FramePacer {
    next_frame: Instant,
}

#[cfg(target_os = "linux")]
impl FramePacer {
    pub fn new() -> Self {
        Self {
            next_frame: Instant::now(),
        }
    }

    /// Sleeps until the next frame is due. A late loop resumes from now
    /// instead of running several frames back to back.
    pub fn wait(&mut self) {
        let now = Instant::now();
        if now < self.next_frame {
            std::thread::sleep(self.next_frame - now);
        }
        self.next_frame = (self.next_frame + FRAME_INTERVAL).max(Instant::now());
    }
}

/// A video pipeline runs on the session's worker thread, which owns the
/// wire. The worker hands it the streaming thread's commands and calls
/// `step` between command passes.
pub trait Pipeline {
    /// Creates the encoder for a display and announces the new stream.
    fn configure(
        &mut self,
        request: EncoderRequest,
        wire: &mut Wire,
    ) -> Result<Configured, WorkerFailure>;
    /// Applies the target in place or returns the configuration of the new
    /// stream when the encoder had to be replaced.
    fn apply_quality(
        &mut self,
        config: VideoConfig,
        wire: &mut Wire,
    ) -> Result<Option<Configured>, WorkerFailure>;
    /// Drops the encoder and any capture.
    fn stop(&mut self);
    fn keyframe_request(&mut self);
    /// Takes a video.snapshot. The pipeline answers through `replier`:
    /// when the picture is still or the wait of the request is over, or at
    /// once when it has no stream.
    fn snapshot(&mut self, request: SnapshotRequest, replier: ServiceReplier);
    /// Encodes and writes what is ready, or pings when nothing is. With
    /// `commands_left` the worker has more commands to serve, so it does not
    /// wait for a frame.
    fn step(&mut self, wire: &mut Wire, commands_left: bool);
    /// How long the worker may wait for a command before the next `step`.
    /// A pipeline that waits for frames in `step` is woken by each command
    /// and needs none.
    fn command_wait(&self) -> Duration {
        Duration::ZERO
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{DisplayLayout, VideoCodec};

    fn config(target_kbps: u32, maximum_fps: u32) -> VideoConfig {
        VideoConfig {
            video_enabled: true,
            layout: DisplayLayout::Mirror,
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            target_kbps,
            maximum_fps,
        }
    }

    #[test]
    fn zero_fields_select_the_encoder_defaults() {
        let quality = QualityTarget::from_config(config(0, 0), FPS);
        assert_eq!(quality, QualityTarget::default());
        assert_eq!(quality.effective_fps(), FPS);
        assert_eq!(quality.effective_kbps(9_000), 9_000);
        assert_eq!(
            (quality.applied_kbps(9_000), quality.applied_maximum_fps()),
            (0, 0)
        );
    }

    #[test]
    fn a_frame_rate_cap_at_or_above_native_is_no_cap() {
        // A 60 Hz display and a faster display encoded at 60 FPS on the CPU
        // give the same targets, both at open and on a later change.
        for (maximum_fps, cap) in [(0, None), (30, Some(30)), (60, None), (120, None)] {
            let request = config(0, maximum_fps);
            let display = QualityTarget::from_config(request, 60);
            let cpu = QualityTarget::from_config(request, FPS).limited_to(60);
            assert_eq!(cpu, display);
            assert_eq!(display.max_fps, cap);
            assert_eq!(display.effective_fps(), cap.unwrap_or(60));
        }
    }

    #[test]
    fn requested_bitrate_is_capped_at_four_times_the_default() {
        let quality = QualityTarget::from_config(config(50_000, 0), FPS);
        assert_eq!(quality.effective_kbps(9_000), 36_000);
        assert_eq!(quality.applied_kbps(9_000), 36_000);
        let modest = QualityTarget::from_config(config(4_000, 0), FPS);
        assert_eq!(modest.effective_kbps(9_000), 4_000);
    }
}
