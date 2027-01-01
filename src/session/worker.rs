//! The OUT endpoint side of a session. One thread owns the endpoint: it
//! writes registrations, service replies, frames and liveness pings, and
//! closes the session at the end. Frames come from the platform's video
//! pipeline, which the thread drives between command passes. The rest of
//! the process reaches the wire through `Worker`.

use super::control::ControlLink;
use super::CONTROL_POLL;
#[cfg(target_os = "linux")]
use crate::protocol::VideoSchedule;
use crate::protocol::{
    codec, CloseReason, DisplayLayout, Registration, ServiceReply, SnapshotRequest, TerminalReply,
    Transmit, VideoCodec, VideoConfig, VideoStatus, VIDEO_DISPLAY_UNAVAILABLE,
};
#[cfg(not(target_os = "linux"))]
use crate::video::ram::{FrameJob, FrameMailbox};
use crate::video::{Configured, EncoderRequest, Pipeline, PlatformPipeline, QualityTarget};
use std::{
    collections::VecDeque,
    error::Error,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

/// A static desktop produces no frames, and a killed sender produces no USB
/// event on the KVM. The ping keeps records flowing, so the KVM can treat a
/// long silence as a dead sender and restore HDMI capture.
const PING_INTERVAL: Duration = Duration::from_secs(2);
/// Shell output taken from the shells per control pass, or queued for the
/// worker but not yet written. Past this the control thread stops draining
/// the shells, which then block on their own writes, so a fast printer
/// cannot outrun USB or starve the control records.
const TERMINAL_OUTPUT_IN_FLIGHT: usize = 256 << 10;
/// Service replies written per pass before the video pipeline gets its
/// turn, so a shell that refills the queue as fast as it drains still
/// shares the wire with frames.
const SERVICE_REPLIES_PER_PASS: usize = 8;
const CONFIGURE_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// A failure the worker reports: the message the owner logs.
#[derive(Clone, Debug)]
pub struct WorkerFailure {
    message: String,
}

impl From<String> for WorkerFailure {
    fn from(message: String) -> Self {
        Self { message }
    }
}

impl From<&str> for WorkerFailure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl std::fmt::Display for WorkerFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for WorkerFailure {}

/// A failure shared between the worker thread and its owner. The first
/// failure wins, so the root cause survives what follows from it.
#[derive(Clone, Default)]
pub struct FailureSlot(Arc<Mutex<Option<WorkerFailure>>>);

impl FailureSlot {
    /// Keeps `failure` unless one is already kept; the owner reports it.
    pub fn set(&self, failure: impl Into<WorkerFailure>) {
        let mut slot = self.0.lock().unwrap();
        if slot.is_none() {
            *slot = Some(failure.into());
        }
    }

    /// Keeps `failure` and returns it, for a command's reply.
    pub fn record(&self, failure: impl Into<WorkerFailure>) -> WorkerFailure {
        let failure = failure.into();
        self.set(failure.clone());
        failure
    }

    fn is_set(&self) -> bool {
        self.0.lock().unwrap().is_some()
    }

    pub fn get(&self) -> Option<WorkerFailure> {
        self.0.lock().unwrap().clone()
    }

    fn take(&self) -> Option<WorkerFailure> {
        self.0.lock().unwrap().take()
    }
}

type Reply<T> = mpsc::Sender<Result<T, WorkerFailure>>;

/// What the streaming thread asks the video pipeline to do.
enum VideoCommand {
    /// Creates the encoder for a display and announces the stream.
    Configure {
        request: EncoderRequest,
        reply: Reply<Configured>,
    },
    /// Replies with the new configuration if the encoder changed.
    ApplyQuality {
        config: VideoConfig,
        reply: Reply<Option<Configured>>,
    },
    /// Only confirm a stop if the stream also released its capturer.
    Stop {
        config: Option<VideoConfig>,
        display_unavailable: bool,
        reply: Reply<()>,
    },
    KeyframeRequest,
    /// The Linux pipeline captures in the worker, on this schedule.
    #[cfg(target_os = "linux")]
    Schedule(VideoSchedule),
    /// Asks for a still image of the stream; the answer goes through the
    /// replier.
    Snapshot {
        request: SnapshotRequest,
        replier: ServiceReplier,
    },
}

enum Command {
    Register(Registration),
    Reply(ServiceReply),
    /// Sends session.close, then exits. Dropping the command sender instead
    /// exits without a close, and the KVM treats the session as failed.
    Close,
    Video(VideoCommand),
}

/// Whether the worker goes on after a command pass.
enum Pass {
    /// Video gets its turn.
    /// With `commands_left`, the pass ended after its share of replies, and
    /// more commands can be queued.
    Continue {
        commands_left: bool,
    },
    Exit,
}

/// The OUT endpoint with what every write shares: the first wire failure
/// ends the session, and the time of the last write paces the pings.
pub struct Wire {
    tx: Box<dyn Transmit>,
    commands: mpsc::Receiver<Command>,
    /// Commands taken while a pipeline waited, for the next command pass.
    held: VecDeque<Command>,
    error: FailureSlot,
    last_write: Instant,
    queued_output: Arc<AtomicUsize>,
    /// The owner closes the session at once: nothing more goes out but
    /// session.close.
    closing: Arc<AtomicBool>,
}

impl Wire {
    /// Ends the session with this failure, logs it, and returns it for a
    /// reply.
    pub fn fail(&self, failure: impl Into<WorkerFailure>) -> WorkerFailure {
        let failure = failure.into();
        if !self.error.is_set() {
            eprintln!("USB writer failed: {failure}");
        }
        self.error.record(failure)
    }

    pub fn failed(&self) -> bool {
        self.error.is_set()
    }

    fn wrote(&mut self, result: Result<(), Box<dyn Error>>) -> Result<(), WorkerFailure> {
        match result {
            Ok(()) => {
                self.last_write = Instant::now();
                Ok(())
            }
            Err(err) => Err(self.fail(err.to_string())),
        }
    }

    fn send(&mut self, message: std::io::Result<codec::Message>) -> Result<(), WorkerFailure> {
        let written = message
            .map_err(Into::into)
            .and_then(|message| self.tx.send(&message));
        self.wrote(written)
    }

    pub fn write_access_unit(
        &mut self,
        unit: &[u8],
        capture_us: u64,
        keyframe: bool,
        parameter_sets: bool,
    ) -> Result<(), WorkerFailure> {
        if self.closing.load(Ordering::Acquire) {
            return Ok(());
        }
        let written = self
            .tx
            .send_frame(unit, capture_us, keyframe, parameter_sets);
        self.wrote(written)
    }

    /// Reports the applied stream. The status precedes the new encoder's
    /// first frame and starts a new stream epoch on the KVM.
    pub fn announce_stream(
        &mut self,
        config: VideoConfig,
        codec: VideoCodec,
        (width, height): (usize, usize),
        default_kbps: u32,
        quality: QualityTarget,
        stream_reset: bool,
    ) -> Result<(), WorkerFailure> {
        let status = VideoStatus {
            enabled: true,
            layout: config.layout,
            codec,
            stream_reset,
            actual_width: u32::try_from(width).map_err(|err| self.fail(err.to_string()))?,
            actual_height: u32::try_from(height).map_err(|err| self.fail(err.to_string()))?,
            native_fps: quality.native_fps as u32,
            default_kbps,
            target_kbps: quality.applied_kbps(default_kbps),
            maximum_fps: quality.applied_maximum_fps(),
            error_code: 0,
        };
        self.send(codec::video_status(&status))
    }

    fn write_disabled_status(
        &mut self,
        layout: DisplayLayout,
        codec: VideoCodec,
        display_unavailable: bool,
    ) -> Result<(), WorkerFailure> {
        let status = VideoStatus {
            enabled: false,
            layout,
            codec,
            stream_reset: true,
            actual_width: 0,
            actual_height: 0,
            native_fps: 0,
            default_kbps: 0,
            target_kbps: 0,
            maximum_fps: 0,
            error_code: if display_unavailable {
                VIDEO_DISPLAY_UNAVAILABLE
            } else {
                0
            },
        };
        self.send(codec::video_status(&status))
    }

    pub fn ping_if_due(&mut self) {
        if !self.failed() && self.last_write.elapsed() >= PING_INTERVAL {
            let _ = self.send(Ok(codec::ping()));
        }
    }

    /// Spends `wait` writing the service replies that arrive meanwhile. A
    /// pipeline that waits for the display calls this instead of sleeping:
    /// the display is gone for 2 seconds or more while the KVM re-plugs it,
    /// and the KVM abandons a clipboard request after 2 seconds. Other
    /// commands are kept, in order, for the next command pass.
    #[cfg(target_os = "linux")]
    pub fn wait_serving_replies(&mut self, wait: Duration) {
        let deadline = Instant::now() + wait;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.commands.recv_timeout(left) {
                Ok(Command::Reply(reply)) => self.write_reply(&reply),
                Ok(command) => self.held.push_back(command),
                Err(mpsc::RecvTimeoutError::Timeout) => return,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    thread::sleep(left);
                    return;
                }
            }
        }
    }

    fn next_command(&mut self, wait: Duration) -> Result<Command, mpsc::RecvTimeoutError> {
        match self.held.pop_front() {
            Some(command) => Ok(command),
            None => self.commands.recv_timeout(wait),
        }
    }

    /// Serves the queued commands, the video ones through the pipeline,
    /// first waiting for one as long as the pipeline lets it. Yields after
    /// SERVICE_REPLIES_PER_PASS replies so video gets its turn, and exits
    /// after the close or when the owner dropped its handle.
    fn serve_commands(&mut self, video: &mut PlatformPipeline) -> Pass {
        let mut replies = 0;
        let mut wait = video.command_wait();
        while !self.tx.is_cancelled() {
            if self.close_if_asked() {
                return Pass::Exit;
            }
            let command = match self.next_command(wait) {
                Ok(command) => command,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Pass::Continue {
                        commands_left: false,
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Pass::Exit,
            };
            wait = Duration::ZERO;
            match command {
                Command::Close => {
                    self.close();
                    return Pass::Exit;
                }
                Command::Register(registration) => {
                    let _ = self.send(codec::registration(&registration));
                }
                Command::Reply(reply) => {
                    self.write_reply(&reply);
                    replies += 1;
                    if replies == SERVICE_REPLIES_PER_PASS {
                        return Pass::Continue {
                            commands_left: true,
                        };
                    }
                }
                Command::Video(command) => self.handle_video(command, video),
            }
        }
        Pass::Exit
    }

    fn close(&mut self) {
        if let Err(err) = self.tx.send(&codec::close(CloseReason::Shutdown)) {
            eprintln!("ipkvm-os-services: could not close session cleanly: {err}");
        }
    }

    /// Sends session.close when the owner closes the session at once, ahead
    /// of the commands that wait; true when it did.
    fn close_if_asked(&mut self) -> bool {
        let asked = self.closing.load(Ordering::Acquire);
        if asked {
            self.close();
        }
        asked
    }

    /// After a wire failure nothing more goes out, but the in-flight
    /// accounting still settles so the shells drain.
    fn write_reply(&mut self, reply: &ServiceReply) {
        if !self.failed() {
            let _ = self.send(codec::service_reply(reply));
        }
        self.queued_output
            .fetch_sub(terminal_output_len(reply), Ordering::Relaxed);
    }

    fn handle_video(&mut self, command: VideoCommand, video: &mut PlatformPipeline) {
        match command {
            VideoCommand::Configure { request, reply } => {
                let _ = reply.send(video.configure(request, self));
            }
            VideoCommand::ApplyQuality { config, reply } => {
                let _ = reply.send(video.apply_quality(config, self));
            }
            VideoCommand::Stop {
                config,
                display_unavailable,
                reply,
            } => {
                video.stop();
                let written = config.map_or(Ok(()), |config| {
                    self.write_disabled_status(config.layout, config.codec, display_unavailable)
                });
                let _ = reply.send(written);
            }
            VideoCommand::KeyframeRequest if self.failed() => {}
            VideoCommand::KeyframeRequest => video.keyframe_request(),
            #[cfg(target_os = "linux")]
            VideoCommand::Schedule(schedule) => video.set_schedule(schedule),
            VideoCommand::Snapshot { request, replier } => video.snapshot(request, replier),
        }
    }
}

/// Shell output bytes a reply carries, for the in-flight accounting.
fn terminal_output_len(reply: &ServiceReply) -> usize {
    match reply {
        ServiceReply::Terminal(TerminalReply::Output { data, .. }) => data.len(),
        _ => 0,
    }
}

/// Answers a service message on the worker's wire, from any thread.
#[derive(Clone)]
pub struct ServiceReplier {
    commands: mpsc::Sender<Command>,
    #[cfg(not(target_os = "linux"))]
    frames: Arc<FrameMailbox>,
    queued_output: Arc<AtomicUsize>,
}

impl ServiceReplier {
    pub fn register(&self, registration: Registration) {
        self.send(Command::Register(registration));
    }

    pub fn reply(&self, reply: ServiceReply) {
        self.queued_output
            .fetch_add(terminal_output_len(&reply), Ordering::Relaxed);
        self.send(Command::Reply(reply));
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
        // The command is served now, not at the next frame: a keystroke's
        // echo on an idle desktop must not wait for one. The KMS worker
        // needs no wake: with no capture it waits on the commands.
        #[cfg(not(target_os = "linux"))]
        self.frames.wake();
    }
}

/// The owner's handle on the worker thread.
pub struct Worker {
    replier: ServiceReplier,
    /// A wire or worker failure: the session is over.
    error: FailureSlot,
    /// A capture or encode failure: video is over, the session is not. The
    /// session withdraws video on it and registers again once the capture
    /// probes pass.
    fault: FailureSlot,
    cancelled: Arc<AtomicBool>,
    closing: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Worker {
    /// Starts the thread that owns the OUT endpoint. It serves
    /// registrations, replies and pings from the start; frames need codecs
    /// or a capture target, which come later.
    pub fn spawn(tx: impl Transmit + 'static) -> Self {
        let cancelled = tx.cancellation().clone();
        let (commands, command_rx) = mpsc::channel();
        let error = FailureSlot::default();
        let fault = FailureSlot::default();
        let queued_output = Arc::new(AtomicUsize::new(0));
        let closing = Arc::new(AtomicBool::new(false));
        #[cfg(not(target_os = "linux"))]
        let frames = Arc::new(FrameMailbox::default());
        let mut wire = Wire {
            tx: Box::new(tx),
            commands: command_rx,
            held: VecDeque::new(),
            error: error.clone(),
            last_write: Instant::now(),
            queued_output: queued_output.clone(),
            closing: closing.clone(),
        };
        let pipeline_fault = fault.clone();
        #[cfg(not(target_os = "linux"))]
        let pipeline_frames = frames.clone();
        let handle = thread::Builder::new()
            .name("usb-writer".into())
            .spawn(move || {
                #[cfg(windows)]
                super::raise_thread_priority();
                // Encoders stay on the thread that opens them.
                #[cfg(target_os = "linux")]
                let mut video = PlatformPipeline::new(pipeline_fault);
                #[cfg(not(target_os = "linux"))]
                let mut video = PlatformPipeline::new(pipeline_frames, pipeline_fault);
                loop {
                    let Pass::Continue { commands_left } = wire.serve_commands(&mut video) else {
                        break;
                    };
                    // A pass that yields to video has not looked at the
                    // commands that wait, and no frame may go out after
                    // the owner closes the session at once.
                    if wire.close_if_asked() {
                        break;
                    }
                    video.step(&mut wire, commands_left);
                }
            })
            .expect("spawn the USB writer");
        Self {
            replier: ServiceReplier {
                commands,
                #[cfg(not(target_os = "linux"))]
                frames,
                queued_output,
            },
            error,
            fault,
            cancelled,
            closing,
            handle: Some(handle),
        }
    }

    pub fn register(&self, registration: Registration) {
        self.replier.register(registration);
    }

    pub fn request_keyframe(&self) {
        self.video(VideoCommand::KeyframeRequest);
    }

    #[cfg(target_os = "linux")]
    pub fn set_schedule(&self, schedule: VideoSchedule) {
        self.video(VideoCommand::Schedule(schedule));
    }

    pub fn reply(&self, reply: ServiceReply) {
        self.replier.reply(reply);
    }

    /// Hands a video.snapshot to the pipeline, which answers it.
    pub fn snapshot(&self, request: SnapshotRequest) {
        let replier = self.replier.clone();
        self.video(VideoCommand::Snapshot { request, replier });
    }

    pub fn replier(&self) -> ServiceReplier {
        self.replier.clone()
    }

    fn video(&self, command: VideoCommand) {
        self.replier.send(Command::Video(command));
    }

    /// Sends a video command and waits for its reply. Opening an encoder
    /// can take seconds, so the session is served meanwhile: the KVM's
    /// control writes would otherwise block on an unread endpoint.
    fn request<T>(
        &self,
        command: impl FnOnce(Reply<T>) -> VideoCommand,
        timeout: Duration,
        link: &mut ControlLink,
    ) -> Result<T, Box<dyn Error>> {
        let (reply, answer) = mpsc::channel();
        self.video(command(reply));
        let deadline = Instant::now() + timeout;
        loop {
            match answer.recv_timeout(CONTROL_POLL) {
                Ok(result) => return Ok(result?),
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {
                    link.serve(self)?
                }
                Err(_) => {
                    let failure = self.failure();
                    return Err(failure
                        .unwrap_or_else(|| "the USB writer did not answer".into())
                        .into());
                }
            }
        }
    }

    /// Creates the encoder for a display and announces the stream.
    pub fn configure(
        &self,
        request: EncoderRequest,
        link: &mut ControlLink,
    ) -> Result<Configured, Box<dyn Error>> {
        self.request(
            |reply| VideoCommand::Configure { request, reply },
            CONFIGURE_TIMEOUT,
            link,
        )
    }

    /// Stop the encoder and discard snapshots. With no config, defer the
    /// disabled status until the platform confirms the capture stopped.
    pub fn stop_capture(
        &self,
        config: Option<VideoConfig>,
        display_unavailable: bool,
        link: &mut ControlLink,
    ) -> Result<(), Box<dyn Error>> {
        self.request(
            |reply| VideoCommand::Stop {
                config,
                display_unavailable,
                reply,
            },
            STOP_TIMEOUT,
            link,
        )
    }

    /// Returns the new configuration if the target required another encoder.
    pub fn apply_quality(
        &self,
        config: VideoConfig,
        link: &mut ControlLink,
    ) -> Result<Option<Configured>, Box<dyn Error>> {
        self.request(
            |reply| VideoCommand::ApplyQuality { config, reply },
            CONFIGURE_TIMEOUT,
            link,
        )
    }

    #[cfg(windows)]
    pub fn frames(&self) -> &FrameMailbox {
        &self.replier.frames
    }

    #[cfg(not(target_os = "linux"))]
    pub fn submit(&self, job: FrameJob) {
        self.replier.frames.push(job);
    }

    #[cfg(not(target_os = "linux"))]
    pub fn note_idle(&self) {
        self.replier.frames.note_idle();
    }

    /// How much more shell output the control thread may hand over now.
    pub fn terminal_output_budget(&self) -> usize {
        let queued = self.replier.queued_output.load(Ordering::Relaxed);
        TERMINAL_OUTPUT_IN_FLIGHT.saturating_sub(queued)
    }

    pub fn failure(&self) -> Option<WorkerFailure> {
        self.error.get()
    }

    /// The capture or encode failure that ended video, taken once.
    pub fn take_fault(&self) -> Option<WorkerFailure> {
        self.fault.take()
    }

    /// Closes the session cleanly while the reader still drains replies.
    pub fn stop(&mut self) {
        self.replier.send(Command::Close);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    /// Closes the session at once, for a KVM that must get nothing more:
    /// the writer sends session.close ahead of the replies that wait, and
    /// captures and sends no further frame.
    pub fn stop_now(&mut self) {
        self.closing.store(true, Ordering::Release);
        #[cfg(not(target_os = "linux"))]
        self.replier.frames.wake();
        self.stop();
    }

    pub fn cancel_and_join(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        #[cfg(not(target_os = "linux"))]
        self.replier.frames.wake();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel_and_join();
    }
}

#[cfg(any(target_os = "linux", test))]
impl Wire {
    /// A wire on `tx` with no worker thread, and the replier that feeds it.
    /// The tests and the KMS capture test drive a pipeline on it.
    pub fn with_replier(tx: impl Transmit + 'static) -> (Self, ServiceReplier) {
        let (commands, command_rx) = mpsc::channel();
        let queued_output = Arc::new(AtomicUsize::new(0));
        let closing = Arc::new(AtomicBool::new(false));
        let wire = Wire {
            tx: Box::new(tx),
            commands: command_rx,
            held: VecDeque::new(),
            error: FailureSlot::default(),
            last_write: Instant::now(),
            queued_output: queued_output.clone(),
            closing: closing.clone(),
        };
        let replier = ServiceReplier {
            commands,
            #[cfg(not(target_os = "linux"))]
            frames: Arc::default(),
            queued_output,
        };
        (wire, replier)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ClipboardReply, ClipboardStatus};

    /// The OUT endpoint of a KVM that reads slowly: a write begins, and ends
    /// once the test lets it or has dropped its end.
    /// It leaves out the pings, which only the time brings.
    struct Gated {
        begun: mpsc::Sender<codec::Message>,
        go_on: mpsc::Receiver<()>,
        cancelled: Arc<AtomicBool>,
    }

    impl Transmit for Gated {
        fn cancellation(&self) -> &Arc<AtomicBool> {
            &self.cancelled
        }

        fn send(&mut self, message: &codec::Message) -> Result<(), Box<dyn Error>> {
            if *message != codec::ping() {
                self.begun.send(message.clone())?;
                let _ = self.go_on.recv();
            }
            Ok(())
        }

        fn send_frame(&mut self, _: &[u8], _: u64, _: bool, _: bool) -> Result<(), Box<dyn Error>> {
            Ok(())
        }
    }

    fn reply(request_id: u32) -> ServiceReply {
        let status = ClipboardStatus::Ok;
        ServiceReply::Clipboard(ClipboardReply::Status { request_id, status })
    }

    fn written(request_id: u32) -> codec::Message {
        codec::service_reply(&reply(request_id)).unwrap()
    }

    /// The worker gives video its turn while replies are left, and the
    /// pipeline knows then that it must not wait for a frame.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pass_yields_to_video_while_replies_are_left() {
        let (begun, messages) = mpsc::channel();
        let (_, go_on) = mpsc::channel();
        let (mut wire, replier) = Wire::with_replier(Gated {
            begun,
            go_on,
            cancelled: Arc::default(),
        });
        let mut video = PlatformPipeline::new(FailureSlot::default());
        let first = SERVICE_REPLIES_PER_PASS as u32;
        for request_id in 1..=first + 1 {
            replier.reply(reply(request_id));
        }
        let pass = wire.serve_commands(&mut video);
        assert!(matches!(
            pass,
            Pass::Continue {
                commands_left: true
            }
        ));
        assert!(messages.try_iter().eq((1..=first).map(written)));
        let pass = wire.serve_commands(&mut video);
        assert!(matches!(
            pass,
            Pass::Continue {
                commands_left: false
            }
        ));
        assert!(messages.try_iter().eq([written(first + 1)]));
    }

    /// A session that closes at once, as for a forgotten KVM, writes
    /// session.close ahead of the replies that wait.
    #[test]
    fn a_session_closed_at_once_writes_no_reply_that_waits() {
        let (begun, messages) = mpsc::channel();
        let (gate, go_on) = mpsc::channel();
        let mut worker = Worker::spawn(Gated {
            begun,
            go_on,
            cancelled: Arc::default(),
        });
        for request_id in 1..=3 {
            worker.reply(reply(request_id));
        }
        // The writer is in its first write when the close is asked for.
        let first = messages.recv_timeout(Duration::from_secs(5));
        let writer = worker.handle.take().unwrap();
        worker.stop_now();
        drop(gate);
        writer.join().unwrap();
        assert_eq!(first, Ok(written(1)));
        let close = codec::close(CloseReason::Shutdown);
        assert!(messages.try_iter().eq([close]));
    }

    /// The OUT endpoint as the test sees it: the capture time of each frame.
    struct Frames {
        sent: mpsc::Sender<u64>,
        cancelled: Arc<AtomicBool>,
    }

    impl Transmit for Frames {
        fn cancellation(&self) -> &Arc<AtomicBool> {
            &self.cancelled
        }

        fn send(&mut self, _: &codec::Message) -> Result<(), Box<dyn Error>> {
            Ok(())
        }

        fn send_frame(
            &mut self,
            _: &[u8],
            capture_us: u64,
            _: bool,
            _: bool,
        ) -> Result<(), Box<dyn Error>> {
            self.sent.send(capture_us)?;
            Ok(())
        }
    }

    #[test]
    fn a_snapshot_waits_for_a_frame_but_a_failed_read_frees_the_next_request() {
        use crate::protocol::SnapshotStatus;
        use crate::video::snapshot::Snapshots;

        let (sent, _) = mpsc::channel();
        let (wire, replier) = Wire::with_replier(Frames {
            sent,
            cancelled: Arc::default(),
        });
        let mut snapshots = Snapshots::new();
        for request_id in [1, 2] {
            let request = SnapshotRequest {
                request_id,
                area: None,
                max_size: (0, 0),
                settle_ms: 0,
            };
            snapshots.request(request, replier.clone(), true);
            snapshots.serve(None::<()>, |_| panic!("no frame yet"));
            assert!(wire.commands.try_recv().is_err());

            snapshots.serve(Some(()), |_| None);
            let Ok(Command::Reply(ServiceReply::VideoImage(reply))) = wire.commands.try_recv()
            else {
                panic!("expected an immediate snapshot reply");
            };
            assert_eq!(reply.request_id, request_id);
            assert_eq!(reply.status, SnapshotStatus::Failed);
        }
    }

    #[test]
    fn a_frame_captured_while_the_session_closes_at_once_is_not_sent() {
        let (sent, frames) = mpsc::channel();
        let (mut wire, _replier) = Wire::with_replier(Frames {
            sent,
            cancelled: Arc::default(),
        });
        assert!(wire.write_access_unit(&[0], 1, true, true).is_ok());
        wire.closing.store(true, Ordering::Release);
        assert!(wire.write_access_unit(&[0], 2, false, false).is_ok());
        assert_eq!(frames.try_iter().collect::<Vec<_>>(), [1]);
    }
}
