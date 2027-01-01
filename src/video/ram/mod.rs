//! The Windows and macOS pipeline. The streaming thread captures and
//! converts frames into NV12; the worker encodes them with a hardware
//! encoder, or on the CPU without one. A one-frame mailbox between them
//! replaces a stale raw frame when encoding falls behind, which bounds latency
//! without dropping encoded frames that later frames depend on.

mod candidates;
#[cfg(target_os = "macos")]
#[path = "capture_macos.rs"]
mod capture;
#[cfg(windows)]
#[path = "capture_windows.rs"]
mod capture;
#[cfg(windows)]
pub mod cursor;
#[cfg(windows)]
pub mod dxgi;
mod encoder;
mod ffmpeg;
mod software;
#[cfg(windows)]
pub mod texture;

pub use capture::{Image, Source};
pub use encoder::{forget_failures, has_h265, VideoEncoder};

use super::{
    clock::now_us,
    message::{Marker, Reach},
    scene::Scene,
    schedule::FrameRate,
    snapshot::{Picture, Snapshots},
    telemetry::{FrameSample, StageWindow},
    within_idr_holdoff, Configured, EncoderRequest, Pipeline, QualityTarget, FIRST_FRAME_TIMEOUT,
};
use crate::protocol::{SnapshotRequest, VideoCodec, VideoConfig};
use crate::session::worker::{FailureSlot, ServiceReplier, Wire, WorkerFailure};
use capture::OwnedImage;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Condvar, Mutex, MutexGuard, WaitTimeoutResult,
    },
    time::{Duration, Instant},
};

/// How long the worker waits for a frame before it pings instead.
const FRAME_WAIT: Duration = Duration::from_millis(250);

/// An idle desktop sends its last frame again this often. A viewer reads a
/// stream without frames as a stalled stream: the web UI of the KVM shows
/// that it waits for video after about 1 s without video data, and a browser
/// asks for a keyframe after 3 s without a frame.
const IDLE_REPEAT: Duration = Duration::from_millis(250);

/// What one pass of the capture has for the encoder.
pub struct FrameJob {
    /// The captured frame, converted and ready to encode. None when nothing
    /// changed since the last one.
    pub nv12: Option<OwnedImage>,
    pub capture_us: u64,
    /// When the pass ended, on the clock of `video::clock`.
    pub found_us: u64,
    /// `Scene::changed_us` of the frame.
    pub changed_us: Option<u64>,
    pub capture_wait: Duration,
    pub convert: Duration,
    /// False when the frame repeats the last capture: with the pointer
    /// redrawn, for a keyframe request, or as the repeat of an idle desktop.
    pub fresh: bool,
    /// The frame answers a keyframe request on an idle desktop: the worker
    /// keys it.
    pub keyframe_resend: bool,
}

impl FrameJob {
    /// A pass without a change, for an encoder that takes it.
    pub fn idle(capture_us: u64, capture_wait: Duration) -> Self {
        Self {
            nv12: None,
            capture_us,
            found_us: now_us(),
            changed_us: None,
            capture_wait,
            convert: Duration::ZERO,
            fresh: false,
            keyframe_resend: false,
        }
    }
}

/// Capture timestamps and the first-frame deadline of a capture.
struct FrameClock {
    /// Timestamps count from here across every reconfigure, so the
    /// encoder's pts never runs backwards.
    epoch: Instant,
    first_frame_deadline: Instant,
    /// When a frame last went to the worker.
    last_sent: Instant,
}

impl FrameClock {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            epoch: now,
            first_frame_deadline: now + FIRST_FRAME_TIMEOUT,
            last_sent: now,
        }
    }

    /// A frame went to the worker.
    fn sent(&mut self) {
        self.last_sent = Instant::now();
    }

    /// True when no frame went to the worker for IDLE_REPEAT: an idle
    /// desktop sends its last frame again.
    fn repeat_due(&self) -> bool {
        self.last_sent.elapsed() >= IDLE_REPEAT
    }

    /// A new capture epoch: the first frame is awaited again.
    fn restart(&mut self) {
        self.first_frame_deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    }

    /// The capture time of a pass that started at `started`, in
    /// microseconds since the epoch, and how long the pass waited.
    fn pass(&self, started: Instant) -> (u64, Duration) {
        let now = Instant::now();
        ((now - self.epoch).as_micros() as u64, now - started)
    }

    /// Fails a capture that has produced no frame by its deadline.
    fn check_first_frame(&self, have_frame: bool) -> Result<(), &'static str> {
        if !have_frame && Instant::now() >= self.first_frame_deadline {
            return Err("capture produced no first frame before timeout");
        }
        Ok(())
    }
}

/// The hand-over between the capture thread and the worker: the one-frame
/// slot, the buffers that cycle between them so sustained displacement costs
/// no new multi-megabyte allocations, and the counters telemetry reads.
#[derive(Default)]
pub struct FrameMailbox {
    slot: Mutex<Option<FrameJob>>,
    available: Condvar,
    /// A command was queued since the worker last waited: the next wait
    /// returns at once instead of missing a wake that came before it.
    woken: AtomicBool,
    #[cfg(windows)]
    buffers: Mutex<Vec<Vec<u8>>>,
    /// A replacement encoder can have a different device, even at the same size.
    #[cfg(windows)]
    pool: Mutex<Option<Arc<texture::Pool>>>,
    /// Capture passes that produced no frame.
    idle: AtomicU32,
    /// Jobs a newer frame displaced before the worker took them.
    late: AtomicU32,
}

impl FrameMailbox {
    /// Hands `job` over in place of the one that still waits. A pass without a
    /// change never takes the place of a frame.
    pub fn push(&self, job: FrameJob) {
        let mut slot = self.slot.lock().unwrap();
        if job.nv12.is_none() && slot.is_some() {
            return;
        }
        let displaced = slot.replace(job);
        self.available.notify_one();
        drop(slot);
        if let Some(nv12) = displaced.and_then(|job| job.nv12) {
            self.late.fetch_add(1, Ordering::Relaxed);
            self.recycle(Some(nv12));
        }
    }

    /// Ends the worker's wait for a frame so a queued command is served now.
    /// Under the slot's lock, so a worker about to wait either sees the flag
    /// or is waiting when the notification comes.
    pub fn wake(&self) {
        let _slot = self.slot.lock().unwrap();
        self.woken.store(true, Ordering::Relaxed);
        self.available.notify_one();
    }

    /// The next frame, or None when none arrives within `timeout` or a
    /// command was queued.
    fn pop_timeout(&self, timeout: Duration) -> Option<FrameJob> {
        let (mut slot, _) = self.wait(timeout);
        slot.take()
    }

    /// Waits for a frame or a wake, which this uses up.
    fn wait(&self, timeout: Duration) -> (MutexGuard<'_, Option<FrameJob>>, WaitTimeoutResult) {
        let slot = self.slot.lock().unwrap();
        // A condition variable can wake before the timeout with nothing to
        // report; only a frame or a wake ends the wait early.
        let waited = self
            .available
            .wait_timeout_while(slot, timeout, |slot| {
                slot.is_none() && !self.woken.load(Ordering::Relaxed)
            })
            .unwrap();
        self.woken.store(false, Ordering::Relaxed);
        waited
    }

    /// On macOS, the buffer is the capture's, which has it back once it is dropped.
    fn recycle(&self, buffer: Option<OwnedImage>) {
        #[cfg(windows)]
        if let Some(Image::Memory(bytes)) = buffer {
            self.buffers.lock().unwrap().push(bytes);
        }
        #[cfg(target_os = "macos")]
        drop(buffer);
    }

    pub fn note_idle(&self) {
        self.idle.fetch_add(1, Ordering::Relaxed);
    }

    fn take_counts(&self) -> (u32, u32) {
        (
            self.idle.swap(0, Ordering::Relaxed),
            self.late.swap(0, Ordering::Relaxed),
        )
    }
}

pub struct RamPipeline {
    frames: Arc<FrameMailbox>,
    fault: FailureSlot,
    encoder: Option<VideoEncoder>,
    dims: (usize, usize),
    reach: Reach,
    rate: FrameRate,
    last_idr: Option<Instant>,
    stages: StageWindow,
    /// The newest frame of the stream, kept for a snapshot.
    newest: Option<FrameJob>,
    /// When the newest frame goes, if it came too early for the frame rate.
    due: Option<Instant>,
    snapshots: Snapshots,
    marker: Marker,
}

impl RamPipeline {
    pub fn new(frames: Arc<FrameMailbox>, fault: FailureSlot) -> Self {
        forget_failures();
        Self {
            frames,
            fault,
            encoder: None,
            dims: (0, 0),
            reach: Reach::ALL,
            rate: FrameRate::new(super::FRAME_INTERVAL),
            last_idr: None,
            stages: StageWindow::new(),
            newest: None,
            due: None,
            snapshots: Snapshots::new(),
            marker: Marker::default(),
        }
    }

    /// A new encoder for the size of the stream, for H.264 where none can do the
    /// H.265 that the KVM asks for.
    fn replace_encoder(
        &mut self,
        config: VideoConfig,
        quality: QualityTarget,
        wire: &mut Wire,
    ) -> Result<Configured, WorkerFailure> {
        let encoder = VideoEncoder::open(config.codec, self.dims, quality)
            .or_else(|error| match config.codec {
                VideoCodec::H265 => {
                    eprintln!("{error}; using H.264");
                    VideoEncoder::open(VideoCodec::H264, self.dims, quality)
                }
                VideoCodec::H264 => Err(error),
            })
            .map_err(|err| self.fault.record(err))?;
        wire.announce_stream(
            config,
            encoder.codec,
            self.dims,
            encoder.default_kbps,
            encoder.quality,
            true,
        )?;
        let configured = Configured {
            encoder: encoder.name.to_owned(),
            bitrate: encoder.bitrate,
            native_fps: encoder.quality.native_fps,
            layout: encoder.nv12_layout(),
            takes_idle: encoder.takes_idle(),
        };
        self.start(encoder);
        Ok(configured)
    }

    /// Starts a stream with `encoder`. Its first frame is still to be
    /// captured, since one from before can have another layout.
    fn start(&mut self, encoder: VideoEncoder) {
        self.drop_frames();
        #[cfg(windows)]
        {
            *self.frames.pool.lock().unwrap() = encoder.texture_pool();
        }
        let interval = Duration::from_nanos(1_000_000_000 / encoder.quality.effective_fps());
        self.rate = FrameRate::new(interval);
        self.encoder = Some(encoder);
    }

    /// Encodes and writes the frame, whose turn in the frame rate is `now`.
    fn encode(&mut self, job: &FrameJob, now: Instant, wire: &mut Wire) {
        let Some(active) = self.encoder.as_mut().filter(|_| !wire.failed()) else {
            return;
        };
        // The request a re-sent frame answers travels on the command channel
        // and can still be queued behind the frame, so it is applied here.
        if job.keyframe_resend && !within_idr_holdoff(self.last_idr) {
            active.request_keyframe();
        }
        let pts_ms = (job.capture_us / 1_000) as i64;
        #[cfg(windows)]
        let picture = job.nv12.as_ref();
        #[cfg(target_os = "macos")]
        let picture = job.nv12.as_deref();
        let scene = Scene {
            changed_us: job.changed_us,
            pointer: true,
        };
        let packets = match active.encode(picture.map(|picture| (picture, scene)), pts_ms) {
            Ok(packets) => packets,
            Err(err) => {
                // The encoder failed, not the wire: video ends, the session
                // does not.
                self.encoder = None;
                self.fault.set(err.to_string());
                return;
            }
        };
        let write_started = Instant::now();
        let (reach, marker) = (self.reach, &mut self.marker);
        let (capture_us, found_us) = (job.capture_us, job.found_us);
        let written = active.write(packets, wire, reach, capture_us, found_us, marker);
        let Ok((bytes, keyframe)) = written else {
            return;
        };
        if bytes == 0 {
            return;
        }
        self.rate.sent(now);
        if keyframe {
            self.last_idr = Some(Instant::now());
        }
        self.stages.record_frame(FrameSample {
            capture_wait: job.capture_wait,
            convert: job.convert,
            encode: active.last_encode,
            write: write_started.elapsed(),
            bytes,
            keyframe,
            fresh: job.fresh,
        });
    }
}

impl RamPipeline {
    /// Keeps the frame as the newest picture of the stream, in place of
    /// the one before.
    fn keep(&mut self, job: FrameJob, now: Instant) {
        if job.fresh {
            self.snapshots.picture_changed();
        }
        let due = self.rate.deadline(now);
        let capped = std::mem::replace(&mut self.due, due).is_some();
        if let Some(replaced) = self.newest.replace(job) {
            if capped {
                self.stages.record_capped(replaced.capture_wait);
            }
            self.frames.recycle(replaced.nv12);
        }
    }

    fn encode_newest(&mut self, now: Instant, wire: &mut Wire) {
        if let Some(job) = self.newest.take() {
            self.encode(&job, now, wire);
            self.newest = Some(job);
        }
    }

    /// How long a step at `now` may wait for a frame.
    fn frame_wait(&self, now: Instant, commands_left: bool) -> Duration {
        if commands_left {
            return Duration::ZERO;
        }
        let due = self.due.map(|due| due.saturating_duration_since(now));
        let ends = [due, self.snapshots.due_in()].into_iter().flatten();
        ends.fold(FRAME_WAIT, Duration::min)
    }

    /// Takes what the wait for a frame gave, and sends what has its turn.
    fn take(&mut self, job: Option<FrameJob>, now: Instant, wire: &mut Wire) {
        match job {
            Some(job) if job.nv12.is_some() => {
                self.keep(job, now);
                if self.due.is_none() {
                    self.encode_newest(now, wire);
                }
            }
            Some(idle) if self.due.is_none() && self.rate.deadline(now).is_none() => {
                self.encode(&idle, now, wire)
            }
            _ => {}
        }
        if self.due.is_some_and(|due| due <= now) {
            self.due = None;
            self.encode_newest(now, wire);
        }
    }

    /// Answers the snapshot request whose wait is over, from a copy of the
    /// newest frame.
    fn serve_snapshot(&mut self) {
        let layout = self.encoder.as_ref().map(VideoEncoder::nv12_layout);
        let newest = self.newest.as_ref().and_then(|job| job.nv12.as_ref());
        self.snapshots.serve(newest, |picture| {
            let layout = layout?;
            #[cfg(windows)]
            let nv12 = match picture {
                Image::Memory(bytes) => bytes.clone(),
                Image::Texture(texture) => texture.snapshot(layout)?,
            };
            #[cfg(target_os = "macos")]
            let nv12 = {
                let mut bytes = Vec::new();
                picture
                    .copy_into(&mut bytes, (layout.width, layout.height))
                    .ok()?;
                bytes
            };
            Picture::nv12(nv12, layout)
        });
    }

    /// Forgets the frames of a stream that ended.
    fn drop_frames(&mut self) {
        #[cfg(windows)]
        {
            self.frames.pool.lock().unwrap().take();
        }
        self.due = None;
        let waiting = self.frames.slot.lock().unwrap().take();
        for job in [self.newest.take(), waiting].into_iter().flatten() {
            self.frames.recycle(job.nv12);
        }
    }
}

impl Pipeline for RamPipeline {
    fn configure(
        &mut self,
        request: EncoderRequest,
        wire: &mut Wire,
    ) -> Result<Configured, WorkerFailure> {
        self.dims = (request.width, request.height);
        self.reach = request.reach;
        let quality = QualityTarget::from_config(request.config, request.native_fps);
        self.replace_encoder(request.config, quality, wire)
    }

    fn apply_quality(
        &mut self,
        config: VideoConfig,
        wire: &mut Wire,
    ) -> Result<Option<Configured>, WorkerFailure> {
        let encoder = self.encoder.as_mut().ok_or("no running encoder")?;
        let quality = QualityTarget::from_config(config, encoder.quality.native_fps);
        if quality.effective_fps() != encoder.quality.effective_fps() {
            return self.replace_encoder(config, quality, wire).map(Some);
        }
        let bitrate = quality.effective_kbps(encoder.default_kbps);
        if bitrate != encoder.bitrate {
            encoder.set_bitrate(bitrate);
        }
        wire.announce_stream(
            config,
            encoder.codec,
            self.dims,
            encoder.default_kbps,
            quality,
            false,
        )?;
        Ok(None)
    }

    fn stop(&mut self) {
        self.encoder = None;
        self.dims = (0, 0);
        self.drop_frames();
        self.snapshots.stream_stopped();
    }

    fn keyframe_request(&mut self) {
        if within_idr_holdoff(self.last_idr) {
            return;
        }
        // Without an encoder there is no stream to key: either video is
        // stopped, or the encoder failed and that fault ends the stream.
        if let Some(active) = self.encoder.as_mut() {
            active.request_keyframe();
            eprintln!("forced IDR for keyframe request");
        }
    }

    fn snapshot(&mut self, request: SnapshotRequest, replier: ServiceReplier) {
        let streaming = self.encoder.is_some();
        self.snapshots.request(request, replier, streaming);
        // A request that does not wait is answered now.
        self.serve_snapshot();
    }

    fn step(&mut self, wire: &mut Wire, commands_left: bool) {
        let wait = self.frame_wait(Instant::now(), commands_left);
        let job = self.frames.pop_timeout(wait);
        self.take(job, Instant::now(), wire);
        wire.ping_if_due();
        self.serve_snapshot();
        let (idle, late) = self.frames.take_counts();
        self.stages.add_idle(idle);
        self.stages.add_late(late);
        self.stages.maybe_report();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{codec::Message, DisplayLayout, Transmit};
    use crate::video::openh264;
    use std::{error::Error, sync::mpsc};

    /// A command queued while the worker serves the ones before it wakes
    /// the worker before it starts to wait for a frame; the wait must not
    /// run its full FRAME_WAIT then.
    #[test]
    fn a_wake_before_the_wait_ends_it_at_once() {
        let frames = FrameMailbox::default();
        let runs_its_course = || {
            let (_slot, waited) = frames.wait(Duration::ZERO);
            waited.timed_out()
        };
        frames.wake();
        assert!(!runs_its_course());
        // The wake is used up.
        assert!(runs_its_course());
    }

    #[test]
    fn no_step_waits_for_a_frame_while_commands_are_left() {
        let pipeline = RamPipeline::new(Arc::default(), FailureSlot::default());
        let now = Instant::now();
        assert_eq!(pipeline.frame_wait(now, true), Duration::ZERO);
        assert_eq!(pipeline.frame_wait(now, false), FRAME_WAIT);
    }

    fn frame(capture_us: u64) -> FrameJob {
        // Each is another picture.
        let nv12 = vec![capture_us as u8; 320 * 240 * 3 / 2];
        #[cfg(target_os = "macos")]
        let nv12 = Arc::new(Image::new((320, 240), Some(&nv12)).unwrap());
        #[cfg(windows)]
        let nv12 = Image::Memory(nv12);
        FrameJob {
            nv12: Some(nv12),
            fresh: true,
            ..FrameJob::idle(capture_us, Duration::ZERO)
        }
    }

    #[test]
    fn a_pass_without_a_change_leaves_the_frame_that_waits() {
        let frames = FrameMailbox::default();
        frames.push(frame(1));
        frames.push(FrameJob::idle(2, Duration::ZERO));
        assert_eq!(frames.pop_timeout(FRAME_WAIT).unwrap().capture_us, 1);
        frames.push(FrameJob::idle(3, Duration::ZERO));
        frames.push(frame(4));
        assert_eq!(frames.pop_timeout(FRAME_WAIT).unwrap().capture_us, 4);
        assert!(frames.pop_timeout(Duration::ZERO).is_none());
    }

    /// Hears the capture time of each picture on the wire.
    struct Listener(mpsc::Sender<u64>, Arc<AtomicBool>);

    impl Transmit for Listener {
        fn cancellation(&self) -> &Arc<AtomicBool> {
            &self.1
        }

        fn send(&mut self, _: &Message) -> Result<(), Box<dyn Error>> {
            Ok(())
        }

        fn send_frame(
            &mut self,
            _: &[u8],
            capture_us: u64,
            _: bool,
            _: bool,
        ) -> Result<(), Box<dyn Error>> {
            Ok(self.0.send(capture_us)?)
        }
    }

    #[test]
    fn only_a_change_of_effective_frame_rate_replaces_the_encoder() {
        let (sent, _frames) = mpsc::channel();
        let (mut wire, _replier) = Wire::with_replier(Listener(sent, Arc::default()));
        let mut pipeline = RamPipeline::new(Arc::default(), FailureSlot::default());
        pipeline.dims = (320, 240);
        let mut config = VideoConfig {
            video_enabled: true,
            layout: DisplayLayout::Mirror,
            codec: VideoCodec::H264,
            width: 320,
            height: 240,
            target_kbps: 800,
            maximum_fps: 60,
        };
        let encoder = VideoEncoder::with(
            openh264::NAME,
            config.codec,
            pipeline.dims,
            QualityTarget::default(),
        )
        .unwrap();
        pipeline.start(encoder);
        pipeline.keep(frame(1), Instant::now());

        // The CPU already limits this display to 60 FPS. Only the bitrate changes.
        for limit in [60, 120, 0] {
            config.maximum_fps = limit;
            assert!(pipeline.apply_quality(config, &mut wire).unwrap().is_none());
            assert_eq!(pipeline.encoder.as_ref().unwrap().bitrate, 800);
            assert!(pipeline.newest.is_some());
        }

        // The new layout applies to fresh frames only.
        config.maximum_fps = 30;
        let replacement = pipeline.apply_quality(config, &mut wire).unwrap().unwrap();
        let active = pipeline.encoder.as_ref().unwrap();
        assert_eq!(replacement.encoder, active.name);
        assert_eq!(replacement.takes_idle, active.takes_idle());
        assert_eq!(active.quality.effective_fps(), 30);
        assert!(pipeline.newest.is_none());
    }

    /// The pointer moves, a frame for each of its moves comes much faster than
    /// the frame rate, and it stops.
    #[test]
    fn the_last_frame_of_a_motion_is_sent_once_its_turn_comes() {
        let (sent, on_the_wire) = mpsc::channel();
        let (mut wire, _replier) = Wire::with_replier(Listener(sent, Arc::default()));
        let mut pipeline = RamPipeline::new(Arc::default(), FailureSlot::default());
        pipeline.dims = (320, 240);
        let quality = QualityTarget {
            max_fps: Some(2),
            ..QualityTarget::default()
        };
        let codec = VideoCodec::H264;
        let encoder = VideoEncoder::with(openh264::NAME, codec, pipeline.dims, quality).unwrap();
        pipeline.start(encoder);
        let interval = Duration::from_millis(500);
        let mut take = |pipeline: &mut RamPipeline, job, now| {
            pipeline.take(job, now, &mut wire);
            on_the_wire.try_recv().ok()
        };
        let idle = |capture_us| Some(FrameJob::idle(capture_us, Duration::ZERO));

        // The capture takes its time until the first frame. A pass that the
        // encoder declines uses up no turn.
        let start = Instant::now() + interval / 2;
        assert_eq!(take(&mut pipeline, idle(0), start), None);

        // Two pictures arrive while the worker is busy. Only the newest
        // can take the available turn.
        pipeline.frames.push(frame(1));
        pipeline.frames.push(frame(2));
        let newest = pipeline.frames.pop_timeout(Duration::ZERO);
        assert_eq!(take(&mut pipeline, newest, start), Some(2));
        assert_eq!(take(&mut pipeline, Some(frame(3)), start), None);
        let moment = Duration::from_millis(10);
        let stopped = start + moment;
        assert_eq!(take(&mut pipeline, Some(frame(4)), stopped), None);
        assert_eq!(take(&mut pipeline, idle(5), stopped), None);

        // The worker waits for the turn and no longer.
        let turn = stopped + interval;
        assert_eq!(pipeline.frame_wait(turn - moment, false), moment);
        assert_eq!(take(&mut pipeline, None, turn - moment), None);
        assert_eq!(take(&mut pipeline, None, turn), Some(4));
        // That it was late does not make the ones after it wait.
        assert!(pipeline.rate.deadline(turn + interval).is_none());
    }
}
