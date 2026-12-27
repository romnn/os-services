//! The Linux pipeline. Scanout frames go from the display engine into the
//! GPU's encoder (VAAPI, or NVENC through CUDA on NVIDIA's driver) without
//! touching a CPU core, and the worker pulls them itself: the streaming
//! thread submits nothing. NVIDIA's X server has no scanout to grab, so there
//! the frames are copies of the X screen (`x11_nvenc`). Where the GPU has no
//! encoder, as in most virtual machines, the CPU reads the scanout and encodes
//! it (`software`).

mod capture;
pub mod capture_test;
mod openh264;
mod pace;
mod software;
mod target;
mod x11_nvenc;

pub use capture::{h265_enabled, probe, KmsFailure, Probed, Pull};
pub use target::{AccessUnit, Capture};

use super::{
    annex_b::unit_has_parameter_sets,
    backpressure::Backpressure,
    display::{CaptureTarget, Display},
    schedule::Schedule,
    snapshot::{Picture, Snapshots},
    telemetry::{FrameSample, StageWindow},
    wayland::Place,
    within_idr_holdoff, Captured, Configured, EncoderRequest, FramePacer, Pipeline, QualityTarget,
    FIRST_FRAME_TIMEOUT,
};
use crate::protocol::{SnapshotRequest, VideoCodec, VideoConfig, VideoSchedule};
use crate::session::worker::{FailureSlot, ServiceReplier, Wire, Worker, WorkerFailure};
use std::{
    error::Error,
    thread,
    time::{Duration, Instant},
};

/// How long a capture open waits for a scanout. The display is gone for
/// 2 seconds or more while the KVM re-plugs it with a new EDID.
const CAPTURE_OPEN_TIMEOUT: Duration = Duration::from_secs(8);
/// How often a capture open looks for the scanout again.
const SCANOUT_POLL: Duration = Duration::from_millis(250);
/// Reopens that an interrupted or stalled capture gets before video fails.
const REOPEN_ATTEMPTS: u8 = 3;
/// VAAPI forces IDRs in-stream on request, and the KVM asks for one when a
/// viewer connects and when frames are lost, so the stream schedules IDRs
/// as rarely as Intel's driver allows (its GOP field is 16 bits): about one
/// each 9 minutes at 120 fps. A scheduled IDR of a detailed desktop (about
/// 500 KB at 1080p) takes a KVM's USB link longer to send than a viewer waits
/// before it counts a freeze.
pub const GOP_FRAMES: i32 = u16::MAX as i32;
/// How long the worker waits for a command while no capture is live, before
/// it steps again to ping.
const IDLE_WAIT: Duration = Duration::from_millis(50);
/// How often a snapshot that waits for a still picture reads the scanout to
/// see whether it changed. The pull encodes a frame each interval whether
/// the picture changed or not, so it cannot say.
const STILL_SAMPLE: Duration = Duration::from_millis(50);

/// The capture that is streaming, with the configuration it was announced
/// under.
struct Live {
    capture: Box<dyn Capture>,
    config: VideoConfig,
}

/// What one pull wrote to the wire.
#[derive(Default)]
struct Written {
    bytes: usize,
    keyframe: bool,
    elapsed: Duration,
    failed: bool,
}

pub struct KmsPipeline {
    fault: FailureSlot,
    target: Option<CaptureTarget>,
    /// Where a Wayland compositor has the display of a scanout.
    place: Option<Place>,
    live: Option<Live>,
    default_kbps: u32,
    codec: VideoCodec,
    quality: QualityTarget,
    /// The bitrate that the encoder gets, which `quality` limits.
    backpressure: Backpressure,
    /// The next pull keys its frame.
    force_idr: bool,
    reopen_attempts: u8,
    /// When a capture that has produced no frame counts as stalled.
    frame_deadline: Option<Instant>,
    last_idr: Option<Instant>,
    stages: StageWindow,
    snapshots: Snapshots,
    samples: Samples,
    schedule: Schedule,
}

impl KmsPipeline {
    pub fn new(fault: FailureSlot) -> Self {
        Self {
            fault,
            target: None,
            place: None,
            live: None,
            default_kbps: 0,
            codec: VideoCodec::H264,
            quality: QualityTarget::default(),
            backpressure: Backpressure::new(0),
            force_idr: false,
            reopen_attempts: 0,
            frame_deadline: None,
            last_idr: None,
            stages: StageWindow::new(),
            snapshots: Snapshots::new(),
            samples: Samples::default(),
            schedule: Schedule::default(),
        }
    }

    pub fn set_schedule(&mut self, schedule: VideoSchedule) {
        self.schedule.set(schedule, Instant::now());
    }

    /// Announces the stream a new capture produces and makes it the live
    /// one, with the recovery budget reset.
    fn start(
        &mut self,
        capture: Box<dyn Capture>,
        config: VideoConfig,
        quality: QualityTarget,
        wire: &mut Wire,
    ) -> Result<(), WorkerFailure> {
        self.set_quality(quality);
        self.announce(&*capture, config, wire)?;
        self.live = Some(Live { capture, config });
        self.force_idr = false;
        self.reopen_attempts = 0;
        self.expect_frame();
        Ok(())
    }

    fn set_quality(&mut self, quality: QualityTarget) {
        self.quality = quality;
        self.backpressure = Backpressure::new(quality.effective_kbps(self.default_kbps));
    }

    fn announce(
        &self,
        capture: &dyn Capture,
        config: VideoConfig,
        wire: &mut Wire,
    ) -> Result<(), WorkerFailure> {
        let dims = capture.size();
        wire.announce_stream(
            config,
            self.codec,
            dims,
            self.default_kbps,
            self.quality,
            true,
        )
    }

    fn expect_frame(&mut self) {
        self.frame_deadline = Some(Instant::now() + FIRST_FRAME_TIMEOUT);
    }

    fn stalled(&self) -> bool {
        self.frame_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Opens a capture on the live scanout.
    fn open_capture(
        &self,
        quality: QualityTarget,
        codec: VideoCodec,
        wire: &mut Wire,
    ) -> Result<Box<dyn Capture>, KmsFailure> {
        let target = self.target.as_ref().expect("configure sets the target");
        let fps = quality.effective_fps();
        wait_for_scanout(wire, || {
            target.open(
                codec,
                fps as i32,
                quality.effective_kbps(self.default_kbps) as i32,
                GOP_FRAMES,
            )
        })
    }

    /// Retargets the live capture in place. False when there is none, or it
    /// cannot change its rate.
    fn retarget_live(
        &mut self,
        config: VideoConfig,
        quality: QualityTarget,
        wire: &mut Wire,
    ) -> Result<bool, WorkerFailure> {
        let Some(mut live) = self.live.take() else {
            return Ok(false);
        };
        let dims = live.capture.size();
        let set_rate = |fps, kbps| live.capture.set_rate(fps, kbps);
        let kept = self.retarget(set_rate, config, quality, dims, wire);
        if matches!(kept, Ok(true)) {
            live.config = config;
        }
        self.live = Some(live);
        kept
    }

    /// Gives `quality` to the running encoder through `set_rate`, which takes
    /// the frame rate and the bitrate. When the encoder accepts, the stream
    /// goes on, and the status that reports the target keeps it. False, with
    /// nothing written, when the encoder refuses.
    fn retarget(
        &mut self,
        set_rate: impl FnOnce(i32, i32) -> bool,
        config: VideoConfig,
        quality: QualityTarget,
        dims: (usize, usize),
        wire: &mut Wire,
    ) -> Result<bool, WorkerFailure> {
        let fps = quality.effective_fps() as i32;
        let kbps = quality.effective_kbps(self.default_kbps);
        if !set_rate(fps, kbps as i32) {
            eprintln!("kms encoder cannot change its rate in place; recreating it");
            return Ok(false);
        }
        eprintln!("kms encoder changed its rate in place: {kbps} kbps at {fps} fps");
        self.set_quality(quality);
        wire.announce_stream(config, self.codec, dims, self.default_kbps, quality, false)?;
        Ok(true)
    }

    /// Pulls one frame and writes its access units.
    fn pull(&mut self, live: &mut Live, wire: &mut Wire) -> (Pull, Written) {
        if let Some(slot) = self.schedule.take(Instant::now()) {
            live.capture.set_slot(slot);
        }
        let codec = self.codec;
        let place = &mut self.place;
        let mut written = Written::default();
        let pull = live.capture.next(self.force_idr, &mut |unit| {
            let started = Instant::now();
            let AccessUnit {
                data,
                keyframe,
                captured_us,
                reach,
            } = unit;
            let reach = reach.or_else(|| place.as_mut()?.reach());
            let marked = reach.and_then(|reach| reach.mark(codec, data));
            let data = marked.as_deref().unwrap_or(data);
            let parameter_sets = unit_has_parameter_sets(codec, data);
            match wire.write_access_unit(data, captured_us, keyframe, parameter_sets) {
                Ok(()) => {
                    written.bytes += data.len();
                    written.keyframe |= keyframe;
                }
                Err(_) => written.failed = true,
            }
            written.elapsed += started.elapsed();
        });
        (pull, written)
    }

    fn record_frame(&mut self, written: &Written, encode: Duration) {
        self.reopen_attempts = 0;
        self.expect_frame();
        if written.keyframe {
            self.last_idr = Some(Instant::now());
            self.force_idr = false;
        }
        self.stages.record_frame(FrameSample {
            capture_wait: Duration::ZERO,
            convert: Duration::ZERO,
            encode,
            write: written.elapsed,
            bytes: written.bytes,
            keyframe: written.keyframe,
            fresh: true,
        });
    }

    /// Gives the encoder the bitrate that the KVM passes on.
    fn follow_kvm(&mut self, written: &Written, wire: &mut Wire) {
        let changed = self
            .backpressure
            .wrote(written.bytes, written.elapsed, Instant::now());
        let (Some(kbps), Some(live)) = (changed, &mut self.live) else {
            return;
        };
        let fps = self.quality.effective_fps() as i32;
        if !live.capture.set_rate(fps, kbps as i32) {
            self.reopen(true, false, wire);
        }
    }

    /// Rebuilds the capture. A new display configuration needs a new capture;
    /// that is routine and spends none of the recovery budget. A failed grab,
    /// or a capture that stops producing frames, is reopened within one
    /// bounded budget.
    fn reopen(&mut self, routine: bool, stalled: bool, wire: &mut Wire) {
        if !routine && !self.spend_reopen_attempt(stalled) {
            return;
        }
        let Some(Live { capture, config }) = self.live.take() else {
            return;
        };
        drop(capture);
        thread::sleep(Duration::from_millis(100));
        let quality = QualityTarget {
            kbps: Some(self.backpressure.kbps()),
            ..self.quality
        };
        let capture = match self.open_capture(quality, self.codec, wire) {
            Ok(capture) => capture,
            Err(err) => {
                self.fault
                    .set(format!("could not reopen KMS capture: {err}"));
                return;
            }
        };
        if self.announce(&*capture, config, wire).is_err() {
            return;
        }
        self.live = Some(Live { capture, config });
        self.force_idr = true;
        // A routine reopen spends no attempt and buys no time: the frame
        // deadline runs on from the last real progress, so a scanout that
        // keeps changing without a frame still reaches the bounded recovery.
        if !routine || self.frame_deadline.is_none() {
            self.expect_frame();
        }
    }

    /// Counts a recovery reopen; false, with video failed, when the budget
    /// is spent.
    fn spend_reopen_attempt(&mut self, stalled: bool) -> bool {
        if self.reopen_attempts >= REOPEN_ATTEMPTS {
            let message = if stalled {
                format!(
                    "kms capture produced no frame within {FIRST_FRAME_TIMEOUT:?} after {REOPEN_ATTEMPTS} reopen attempts"
                )
            } else {
                format!("kms capture grab failed after {REOPEN_ATTEMPTS} reopen attempts")
            };
            self.live = None;
            self.fault.set(message);
            return false;
        }
        self.reopen_attempts += 1;
        eprintln!(
            "kms capture {}; reopening (attempt {}/{REOPEN_ATTEMPTS})",
            if stalled { "stalled" } else { "interrupted" },
            self.reopen_attempts,
        );
        true
    }

    /// While a snapshot waits for a still picture, reads the scanout each
    /// STILL_SAMPLE, and once more when the wait is over, and says when its
    /// pixels changed. The read leaves out the pointer: that saves a cursor
    /// read, and a pointer that only moves does not count as a change. A
    /// read that fails ends the request.
    fn watch_picture(&mut self) {
        let Some(due) = self.snapshots.watch() else {
            self.samples = Samples::default();
            return;
        };
        let now = Instant::now();
        if !self.samples.wants(now, due) {
            return;
        }
        let Some(live) = self.live.as_mut() else {
            return;
        };
        let Some(pixels) = live.capture.snapshot(false) else {
            return self.snapshots.read_failed();
        };
        if self.samples.add(now, fingerprint(&pixels)) {
            self.snapshots.picture_changed();
        }
    }

    /// Answers the snapshot request whose wait is over, from a read of the
    /// scanout with the pointer. A read that fails ends the request.
    fn serve_snapshot(&mut self) {
        let mut failed = false;
        let live = self.live.as_mut();
        self.snapshots.serve(|| {
            let capture = &mut live?.capture;
            let (width, height) = capture.snapshot_size();
            let pixels = capture.snapshot(true);
            failed = pixels.is_none();
            Picture::bgrx(pixels?, (width, height), width * 4, capture.size())
        });
        if failed {
            self.snapshots.read_failed();
        }
    }
}

impl Pipeline for KmsPipeline {
    fn configure(
        &mut self,
        request: EncoderRequest,
        wire: &mut Wire,
    ) -> Result<Configured, WorkerFailure> {
        let target = CaptureTarget::for_display(&request.display)
            .map_err(|err| self.fault.record(err.to_string()))?;
        let backend = target.backend();
        self.place = match target {
            CaptureTarget::Drm { .. } => Place::follow(&request.display),
            CaptureTarget::X11 { .. } => None,
        };
        self.target = Some(target);
        let default_kbps =
            |codec| crate::video::bitrate::default_kbps(codec, request.width, request.height);
        let quality = QualityTarget::from_config(request.config);
        self.codec = request.config.codec;
        self.default_kbps = default_kbps(self.codec);
        let mut opened = self.open_capture(quality, self.codec, wire);
        // Only the encoder itself refusing to open says anything about the
        // codec, and H.264 is the answer to it.
        if opened.as_ref().err() == Some(&KmsFailure::EncoderUnavailable)
            && self.codec == VideoCodec::H265
        {
            eprintln!(
                "{} unavailable; falling back to H.264",
                backend.encoder(VideoCodec::H265)
            );
            self.codec = VideoCodec::H264;
            self.default_kbps = default_kbps(self.codec);
            opened = self.open_capture(quality, self.codec, wire);
        }
        let capture = opened.map_err(|err| self.fault.record(err.to_string()))?;
        self.start(capture, request.config, quality, wire)?;
        Ok(Configured {
            bitrate: quality.effective_kbps(self.default_kbps),
        })
    }

    /// The running encoder takes a new target in place and keeps the stream.
    /// When it cannot, a new capture replaces it and starts a new stream.
    fn apply_quality(
        &mut self,
        config: VideoConfig,
        wire: &mut Wire,
    ) -> Result<bool, WorkerFailure> {
        let quality = QualityTarget::from_config(config);
        if self.retarget_live(config, quality, wire)? {
            return Ok(false);
        }
        let capture = self
            .open_capture(quality, self.codec, wire)
            .map_err(|err| self.fault.record(err.to_string()))?;
        self.start(capture, config, quality, wire)?;
        Ok(true)
    }

    /// Drops the capture, and with it the scanout, before the KVM pulls the
    /// display.
    fn stop(&mut self) {
        self.schedule = Schedule::default();
        self.live = None;
        self.place = None;
        self.frame_deadline = None;
        self.snapshots.stream_stopped();
    }

    fn keyframe_request(&mut self) {
        if !within_idr_holdoff(self.last_idr) {
            self.force_idr = true;
        }
    }

    fn snapshot(&mut self, request: SnapshotRequest, replier: ServiceReplier) {
        self.snapshots
            .request(request, replier, self.live.is_some());
        // A request that does not wait is answered now.
        self.serve_snapshot();
    }

    /// One pull, with the liveness ping first: a pull can block for a frame
    /// interval.
    fn step(&mut self, wire: &mut Wire, _commands_left: bool) {
        wire.ping_if_due();
        if wire.failed() {
            thread::sleep(Duration::from_millis(100));
            return;
        }
        let Some(mut live) = self.live.take() else {
            return;
        };
        let started = Instant::now();
        let (pull, written) = self.pull(&mut live, wire);
        self.live = Some(live);
        if written.failed {
            return;
        }
        let progress = pull == Pull::Encoded && written.bytes > 0;
        let stalled = !progress && self.stalled();
        match pull {
            Pull::ScanoutChanged => {
                if !stalled {
                    eprintln!("kms scanout changed; reopening");
                }
                self.reopen(!stalled, stalled, wire)
            }
            Pull::RateRejected => {
                eprintln!("kms encoder refused its new rate; recreating it");
                self.reopen(true, false, wire)
            }
            Pull::GrabFailed => self.reopen(false, stalled, wire),
            _ if stalled => self.reopen(false, true, wire),
            Pull::Encoded if progress => {
                self.record_frame(&written, started.elapsed() - written.elapsed);
                self.follow_kvm(&written, wire);
            }
            Pull::Encoded => {}
            Pull::Idle => self.stages.add_idle(1),
            Pull::Failed(code) => {
                self.live = None;
                self.fault.set(format!("kms capture/encode failed: {code}"));
            }
        }
        self.watch_picture();
        self.serve_snapshot();
        self.stages.maybe_report();
    }

    /// With no capture there is nothing to pull: the worker waits on its
    /// commands instead.
    fn command_wait(&self) -> Duration {
        if self.live.is_none() {
            IDLE_WAIT
        } else {
            Duration::ZERO
        }
    }
}

/// Runs `open` until it finds a scanout. The scanout is briefly absent while
/// the KVM re-plugs the display, so that failure is waited out, with the
/// service replies still written; every other failure is returned at once.
fn wait_for_scanout<T>(
    wire: &mut Wire,
    mut open: impl FnMut() -> Result<T, KmsFailure>,
) -> Result<T, KmsFailure> {
    let deadline = Instant::now() + CAPTURE_OPEN_TIMEOUT;
    loop {
        wire.ping_if_due();
        let attempt = open();
        if !matches!(attempt, Err(KmsFailure::NoScanout)) || Instant::now() >= deadline {
            return attempt;
        }
        wire.wait_serving_replies(SCANOUT_POLL);
    }
}

/// The reads of the scanout for a snapshot that waits for a still picture.
#[derive(Default)]
struct Samples {
    /// When the scanout was last read, and the fingerprint of its pixels.
    last: Option<(Instant, u64)>,
}

impl Samples {
    /// Whether to read the scanout at `now`. A wait that is `due` ends on a
    /// read from now, so that the picture is known until the end.
    fn wants(&self, now: Instant, due: bool) -> bool {
        due || self
            .last
            .is_none_or(|(at, _)| now.duration_since(at) >= STILL_SAMPLE)
    }

    /// Keeps a read, and tells whether the picture counts as changed. The
    /// first read has no read before it to compare with, so the time
    /// without a change starts at it.
    fn add(&mut self, now: Instant, print: u64) -> bool {
        let changed = self.last.is_none_or(|(_, last)| last != print);
        self.last = Some((now, print));
        changed
    }
}

/// A hash of the pixels of a scanout read, FNV-1a over 4-byte pixels. Each
/// step maps the hash before it one to one, so a change of one pixel always
/// changes the result.
fn fingerprint(pixels: &[u8]) -> u64 {
    pixels
        .chunks_exact(4)
        .fold(0xcbf2_9ce4_8422_2325, |hash, pixel| {
            let pixel = u32::from_ne_bytes(pixel.try_into().expect("4 bytes"));
            (hash ^ u64::from(pixel)).wrapping_mul(0x100_0000_01b3)
        })
}

/// The streaming thread's side of KMS capture. The worker pulls frames from
/// the scanout itself, so the thread only paces its control-record handling.
pub struct Source {
    pacer: FramePacer,
}

impl Source {
    pub fn open(_display: Display, _configured: &Configured) -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            pacer: FramePacer::new(),
        })
    }

    pub fn next(&mut self, _worker: &Worker) -> Result<Captured, Box<dyn Error>> {
        self.pacer.wait();
        Ok(Captured::Idle)
    }

    pub fn reopen(&mut self, _display: Display) -> Result<(), Box<dyn Error>> {
        Ok(())
    }

    pub fn close(&mut self) {}

    pub fn set_configured(&mut self, _configured: &Configured) {}

    pub fn keyframe_requested(&mut self) {}

    pub fn set_schedule(&mut self, schedule: VideoSchedule, worker: &Worker) {
        worker.set_schedule(schedule);
    }

    pub fn stream_reset(&mut self) -> Result<(), Box<dyn Error>> {
        Ok(())
    }

    pub fn needs_new_capturer(&self) -> bool {
        false
    }

    pub fn renew(&mut self, _display: Display) -> Result<(), Box<dyn Error>> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{
        codec::{self, Message},
        ClipboardReply, ClipboardStatus, DisplayLayout, ServiceReply, Transmit, VideoStatus,
    };
    use std::sync::{atomic::AtomicBool, mpsc, Arc};

    /// The OUT endpoint as the test sees it: each message written.
    struct Recorder {
        written: mpsc::Sender<Message>,
        cancelled: Arc<AtomicBool>,
    }

    impl Transmit for Recorder {
        fn cancellation(&self) -> &Arc<AtomicBool> {
            &self.cancelled
        }

        fn send(&mut self, message: &Message) -> Result<(), Box<dyn Error>> {
            let _ = self.written.send(message.clone());
            Ok(())
        }

        fn send_frame(&mut self, _: &[u8], _: u64, _: bool, _: bool) -> Result<(), Box<dyn Error>> {
            Ok(())
        }
    }

    /// The KVM abandons a clipboard request after 2 seconds, and a display it
    /// re-plugs has no scanout for 2 seconds or more. An answer queued while
    /// the capture finds no scanout goes out before the next attempt.
    #[test]
    fn a_reply_is_written_while_the_capture_waits_for_a_scanout() {
        let (written, wire_log) = mpsc::channel();
        let (mut wire, replier) = Wire::with_replier(Recorder {
            written,
            cancelled: Arc::default(),
        });
        let answer = ServiceReply::Clipboard(ClipboardReply::Status {
            request_id: 7,
            status: ClipboardStatus::Ok,
        });
        let mut attempts = 0;
        let opened = wait_for_scanout(&mut wire, || {
            attempts += 1;
            if attempts == 1 {
                replier.reply(answer.clone());
                return Err(KmsFailure::NoScanout);
            }
            // The second attempt finds the scanout; the wire holds what was
            // written while the capture waited for it.
            Ok(wire_log.try_iter().collect::<Vec<_>>())
        });
        assert_eq!(opened, Ok(vec![codec::service_reply(&answer).unwrap()]));
    }

    fn recording_wire() -> (Wire, mpsc::Receiver<Message>) {
        let (written, wire_log) = mpsc::channel();
        let (wire, _) = Wire::with_replier(Recorder {
            written,
            cancelled: Arc::default(),
        });
        (wire, wire_log)
    }

    fn quality_config(target_kbps: u32, maximum_fps: u32) -> VideoConfig {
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

    /// The KVM follows the network with new targets while video plays. An
    /// encoder that takes the new rate keeps the stream, so the status that
    /// reports the target must not start a new one: the KVM would wait for
    /// a sync IDR and the viewer would see a freeze.
    #[test]
    fn a_target_the_encoder_accepts_keeps_the_stream() {
        let (mut wire, wire_log) = recording_wire();
        let mut pipeline = KmsPipeline::new(FailureSlot::default());
        pipeline.default_kbps = 9_000;
        let config = quality_config(50_000, 60);
        let mut given = None;
        let kept = pipeline.retarget(
            |fps, kbps| {
                given = Some((fps, kbps));
                true
            },
            config,
            QualityTarget::from_config(config),
            (1920, 1080),
            &mut wire,
        );
        assert_eq!(kept.ok(), Some(true));
        // The bitrate is capped at four times the default, as at open.
        assert_eq!(given, Some((60, 36_000)));
        let status = VideoStatus {
            enabled: true,
            layout: DisplayLayout::Mirror,
            codec: VideoCodec::H264,
            stream_reset: false,
            actual_width: 1920,
            actual_height: 1080,
            native_fps: 120,
            default_kbps: 9_000,
            target_kbps: 36_000,
            maximum_fps: 60,
            error_code: 0,
        };
        assert_eq!(
            wire_log.try_iter().collect::<Vec<_>>(),
            vec![codec::video_status(&status).unwrap()]
        );
    }

    #[test]
    fn a_stopped_pipeline_has_no_schedule() {
        let mut pipeline = KmsPipeline::new(FailureSlot::default());
        pipeline.set_schedule(VideoSchedule {
            period_us: 10_000,
            shift_us: 0,
        });
        pipeline.stop();
        assert_eq!(pipeline.schedule.take(Instant::now()), None);
    }

    /// A refusal leaves the stream to the replacement encoder, which
    /// announces it; this path writes nothing and keeps the old target.
    #[test]
    fn a_refused_target_writes_nothing() {
        let (mut wire, wire_log) = recording_wire();
        let mut pipeline = KmsPipeline::new(FailureSlot::default());
        pipeline.default_kbps = 9_000;
        let config = quality_config(4_000, 0);
        let kept = pipeline.retarget(
            |_, _| false,
            config,
            QualityTarget::from_config(config),
            (1920, 1080),
            &mut wire,
        );
        assert_eq!(kept.ok(), Some(false));
        assert_eq!(pipeline.quality, QualityTarget::default());
        assert!(wire_log.try_iter().next().is_none());
    }

    /// Tells the bitrates that it gets.
    struct Encoder(mpsc::Sender<i32>);

    impl Capture for Encoder {
        fn size(&self) -> (usize, usize) {
            (1920, 1080)
        }

        fn encoder_name(&self) -> String {
            "test".into()
        }

        fn set_rate(&mut self, _: i32, kbps: i32) -> bool {
            self.0.send(kbps).is_ok()
        }

        fn next(&mut self, _: bool, _: &mut dyn FnMut(AccessUnit<'_>)) -> Pull {
            Pull::Idle
        }

        fn snapshot_size(&self) -> (usize, usize) {
            self.size()
        }

        fn snapshot(&mut self, _: bool) -> Option<Vec<u8>> {
            None
        }
    }

    #[test]
    fn a_full_kvm_lowers_the_bitrate_of_the_encoder() {
        let (mut wire, _) = recording_wire();
        let (rates, given) = mpsc::channel();
        let config = quality_config(10_000, 60);
        let mut pipeline = KmsPipeline::new(FailureSlot::default());
        pipeline.default_kbps = 9_000;
        pipeline.set_quality(QualityTarget::from_config(config));
        pipeline.live = Some(Live {
            capture: Box::new(Encoder(rates)),
            config,
        });
        let written = Written {
            bytes: 20_000,
            elapsed: Duration::from_millis(40),
            ..Written::default()
        };
        for _ in 0..16 {
            pipeline.follow_kvm(&written, &mut wire);
        }
        assert_eq!(given.try_iter().collect::<Vec<_>>(), [5_000]);
    }

    /// A snapshot that waits for a still picture sees a change only through
    /// the fingerprint. A pixel that changes, and two pixels that trade
    /// places, as in a scroll by one pixel, each give another fingerprint.
    #[test]
    fn a_changed_pixel_changes_the_fingerprint() {
        let picture: Vec<u8> = (0..64).collect();
        let mut changed = picture.clone();
        changed[37] ^= 1;
        let mut traded = picture.clone();
        traded[..8].rotate_left(4);
        assert_ne!(fingerprint(&changed), fingerprint(&picture));
        assert_ne!(fingerprint(&traded), fingerprint(&picture));
    }

    /// A wait that ends before two reads were compared must not report a
    /// still picture. The first read starts the time without a change, and
    /// a wait that is over gets a read at once.
    #[test]
    fn the_first_read_counts_as_a_change_and_a_due_wait_is_read_at_once() {
        let start = Instant::now();
        let mut samples = Samples::default();
        assert!(samples.wants(start, false));
        assert!(samples.add(start, 7));
        let soon = start + STILL_SAMPLE / 2;
        assert!(!samples.wants(soon, false));
        assert!(samples.wants(soon, true));
        assert!(!samples.add(soon, 7));
        assert!(samples.wants(soon + STILL_SAMPLE, false));
        assert!(samples.add(soon + STILL_SAMPLE, 8));
    }
}
