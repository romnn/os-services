//! The IN endpoint side of a session: the reader thread that consumes the
//! KVM's records at USB speed, and the link through which the streaming
//! thread serves them, with the shells and the clipboard it answers.

use super::{clipboard, worker::Worker, CONTROL_POLL};
use crate::approval::Approval;
use crate::protocol::{
    ControlRecord, NotApproved, ServiceReply, SessionSettings, UsbRx, VideoConfig,
};
use crate::services::{accessibility, file_transfer, terminal, update};
use crate::supervisor::update::Staged;
use crate::video::display;
use std::{
    collections::VecDeque,
    error::Error,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

/// How long the reader blocks on the IN endpoint per wait; it checks the
/// stop flag between waits.
const READ_WAIT: Duration = Duration::from_millis(50);
/// How often the KVM is told which displays are online.
const SESSION_INFO_INTERVAL: Duration = Duration::from_secs(5);
/// The most displays one session.info names.
const MAX_REPORTED_DISPLAYS: usize = 64;

/// What ends the link's wait: a record from the KVM, the error that ended
/// the reader, or output a shell printed.
enum Input {
    Record(Result<ControlRecord, String>),
    ShellOutput,
}

/// Owns the IN endpoint for the session and reads it on its own thread, so
/// control records and file and update chunks are consumed at USB speed
/// whatever the streaming thread is doing. File and update records go
/// straight to their services; every other record queues for the link.
pub struct ControlReader {
    inputs: mpsc::Receiver<Input>,
    /// Feeds `inputs` the shells' wakes.
    wakes: mpsc::Sender<Input>,
    /// A wake is queued: one is enough until the link takes it, since the
    /// link then drains every shell's output.
    wake_queued: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// The user removed the KVM from the approved list: the reader ends
    /// the file and update services and drops every record it reads.
    refused: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ControlReader {
    pub fn spawn(mut rx: UsbRx, files: file_transfer::Files, updates: update::Updates) -> Self {
        let (tx, inputs) = mpsc::channel();
        let wakes = tx.clone();
        let stop = rx.cancellation();
        let thread_stop = stop.clone();
        let refused = Arc::new(AtomicBool::new(false));
        let thread_refused = refused.clone();
        let thread = thread::Builder::new()
            .name("usb-reader".into())
            .spawn(move || {
                let mut failure = None;
                let mut services = Some((files, updates));
                while failure.is_none() && !thread_stop.load(Ordering::Relaxed) {
                    let record = rx.next_record(READ_WAIT);
                    if thread_refused.load(Ordering::Relaxed) {
                        // The services end here and discard a file or a
                        // package they received in part. The endpoint is
                        // still read, so the KVM's writes do not block
                        // while the session closes.
                        services = None;
                    }
                    match (record, &mut services) {
                        (Err(err), _) => failure = Some(err.to_string()),
                        (Ok(None), _) | (Ok(Some(_)), None) => {}
                        (Ok(Some(ControlRecord::File(record))), Some((files, _))) => {
                            files.handle(record)
                        }
                        (Ok(Some(ControlRecord::Update(record))), Some((_, updates))) => {
                            updates.handle(record)
                        }
                        (Ok(Some(record)), Some((files, _))) => {
                            // The file policy applies here, ahead of any
                            // chunk that follows the config.
                            if let ControlRecord::SessionConfig(settings) = &record {
                                files.set_allowed(settings.files_enabled);
                            }
                            if tx.send(Input::Record(Ok(record))).is_err() {
                                break;
                            }
                        }
                    }
                }
                // The shells' wakes keep the channel open, so the link
                // learns of the end from this message, not a disconnect.
                let failure = failure.unwrap_or_else(|| "the USB reader stopped".into());
                let _ = tx.send(Input::Record(Err(failure)));
                thread_stop.store(true, Ordering::Release);
            })
            .expect("spawn the USB reader");
        Self {
            inputs,
            wakes,
            wake_queued: Arc::default(),
            stop,
            refused,
            thread: Some(thread),
        }
    }

    /// Ends the link's wait from a shell's thread.
    fn shell_wake(&self) -> impl Fn() + Send + Sync + 'static {
        let wakes = self.wakes.clone();
        let queued = self.wake_queued.clone();
        move || {
            if !queued.swap(true, Ordering::AcqRel) {
                let _ = wakes.send(Input::ShellOutput);
            }
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    /// The next queued record, waiting up to `wait` for one, or the error
    /// that ended the reader. A shell's output ends the wait without one.
    fn take(&mut self, wait: Duration) -> Result<Option<ControlRecord>, Box<dyn Error>> {
        match self.inputs.recv_timeout(wait) {
            Ok(Input::Record(Ok(record))) => Ok(Some(record)),
            Ok(Input::Record(Err(err))) => Err(err.into()),
            Ok(Input::ShellOutput) => {
                self.wake_queued.store(false, Ordering::Release);
                Ok(None)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("the USB reader stopped".into()),
        }
    }
}

impl Drop for ControlReader {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The native stop completion can outlive a USB session. The next link
/// waits for it without inheriting any commands from the previous KVM.
#[derive(Default)]
pub struct CaptureStop {
    pub pending: Option<mpsc::Receiver<bool>>,
    /// A failed stop cannot be acknowledged on a subsequent connection.
    /// Opening a fresh capture starts a new lifecycle.
    pub failed: bool,
}

/// The records the reader hands the streaming thread, and what the link
/// serves from them itself: the session policy, the clipboard and the
/// shells. A record for the streaming loop that arrives while the loop waits
/// on something else (a display being placed, an encoder opening) is kept
/// for it, in order. While capture stops, only the last config matters.
pub struct ControlLink<'a> {
    pub capture_stop: &'a mut CaptureStop,
    reader: ControlReader,
    terminals: terminal::Terminals,
    /// The user of this computer allows a shell. The KVM has to as well.
    allows_terminal: bool,
    files_allowed: bool,
    capture_display: Option<String>,
    /// The sender sets the mode of the KVM display and tells this KVM so.
    sets_display_mode: bool,
    /// The KVM said at the session's start that it takes the snapshot flag
    /// in video.capabilities.
    video_snapshot: bool,
    /// The same for the schedule flag.
    video_schedule: bool,
    deferred: VecDeque<ControlRecord>,
    pub(super) clipboard: clipboard::Clipboard,
    next_report: Instant,
    shutdown: &'a AtomicBool,
    /// The update package that completed; the session ends to install it.
    staged: update::StagedUpdate,
    /// The user's approval of this KVM; the session ends when it is gone.
    approval: Approval,
    /// The KVM allows the accessibility service.
    accessibility_enabled: bool,
    accessibility_withdrawals: accessibility::Withdrawals,
}

impl<'a> ControlLink<'a> {
    pub fn new(
        reader: ControlReader,
        settings: &SessionSettings,
        allows_terminal: bool,
        shutdown: &'a AtomicBool,
        staged: update::StagedUpdate,
        approval: Approval,
        capture_stop: &'a mut CaptureStop,
    ) -> Self {
        let wake = reader.shell_wake();
        Self {
            reader,
            terminals: terminal::Terminals::new(allows_terminal && settings.terminal_enabled, wake),
            allows_terminal,
            files_allowed: settings.files_enabled,
            capture_display: capture_display(settings),
            sets_display_mode: crate::video::display::SETS_MODE && settings.display_mode_by_sender,
            video_snapshot: settings.video_snapshot,
            video_schedule: settings.video_schedule,
            capture_stop,
            deferred: VecDeque::new(),
            clipboard: clipboard::Clipboard::default(),
            next_report: Instant::now(),
            shutdown,
            staged,
            approval,
            accessibility_enabled: settings.accessibility_enabled,
            accessibility_withdrawals: accessibility::Withdrawals::default(),
        }
    }

    pub fn stop_reader(&mut self) {
        self.reader.stop();
    }

    /// The process is stopping, an update is ready to install, or the user
    /// removed this KVM from the approved list.
    pub fn shutdown_requested(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
            || self.staged.lock().expect("staged update lock").is_some()
            || self.approval_withdrawn()
    }

    /// Whether the user removed this KVM from the approved list. From then
    /// on the reader serves no record.
    pub fn approval_withdrawn(&self) -> bool {
        let withdrawn = self.approval.withdrawn();
        if withdrawn {
            self.reader.refused.store(true, Ordering::Relaxed);
        }
        withdrawn
    }

    /// Fails with `NotApproved` when the approval is withdrawn.
    fn check_approval(&self) -> Result<(), Box<dyn Error>> {
        if self.approval_withdrawn() {
            return Err(NotApproved(self.approval.kvm()).into());
        }
        Ok(())
    }

    /// Ends everything the KVM reaches through the link: the shells, and
    /// the file and update services of the reader. The reader runs on, and
    /// the USB link stays open, so the writer can send session.close.
    pub fn end_services(&mut self) {
        self.terminals.set_shell(false, &mut Vec::new());
        self.reader.refused.store(true, Ordering::Relaxed);
    }

    /// The update package the session ended for, taken once.
    pub fn take_staged(&self) -> Option<Staged> {
        self.staged.lock().expect("staged update lock").take()
    }

    /// Whether the sender sets the mode of the KVM display in this session:
    /// this build does, and the KVM's first session.config asked for it.
    pub fn sets_display_mode(&self) -> bool {
        self.sets_display_mode
    }

    /// Whether the sender offers this KVM video.snapshot: the KVM's first
    /// session.config said that it knows the flag.
    pub fn offers_snapshot(&self) -> bool {
        self.video_snapshot
    }

    /// Whether the sender tells this KVM that it follows video.schedule.
    pub fn offers_schedule(&self) -> bool {
        self.video_schedule
    }

    /// The display the user picked in the KVM's web UI, if any.
    pub fn capture_display(&self) -> Option<String> {
        self.capture_display.clone()
    }

    pub fn terminal_enabled(&self) -> bool {
        self.terminals.shell_enabled()
    }

    pub fn files_allowed(&self) -> bool {
        self.files_allowed
    }

    /// One pass: reports the displays when due, serves the session policy,
    /// the clipboard and the shells, and keeps what is left for the
    /// streaming loop. It takes every record that is ready, waiting up to
    /// `wait` for the first, so a request is answered as soon as it arrives.
    /// A KVM that the user removed from the approved list is served nothing:
    /// the pass fails with `NotApproved`, also for a caller that waits on
    /// the encoder and does not ask whether to stop. The approval is asked
    /// before each record, because a KVM that sends records faster than
    /// the pass serves them keeps the pass from its end.
    fn pass(&mut self, worker: &Worker, mut wait: Duration) -> Result<(), Box<dyn Error>> {
        self.check_approval()?;
        if Instant::now() >= self.next_report {
            let mut displays = display::online_names();
            displays.truncate(MAX_REPORTED_DISPLAYS);
            worker.reply(ServiceReply::SessionInfo { displays });
            self.next_report = Instant::now() + SESSION_INFO_INTERVAL;
        }
        // Shell output that collects for its interval ends the wait when
        // the interval does.
        if let Some(due) = self.terminals.output_due_in() {
            wait = wait.min(due);
        }
        let mut replies = Vec::new();
        while let Some(record) = self.reader.take(wait)? {
            self.check_approval()?;
            self.handle(record, worker, &mut replies);
            wait = Duration::ZERO;
        }
        self.terminals
            .poll(worker.terminal_output_budget(), &mut replies);
        for reply in replies {
            worker.reply(ServiceReply::Terminal(reply));
        }
        Ok(())
    }

    /// Registers the accessibility service for a KVM that allows it. Another KVM gets
    /// no message: a KVM that does not know the service does not name it in
    /// session.config.
    pub fn register_accessibility(&self, worker: &Worker) {
        if accessibility::supported() && self.accessibility_enabled {
            accessibility::allowed_by_kvm();
            worker.register(crate::protocol::Registration::Accessibility { tree: true });
        }
    }

    /// Serves one record, or keeps it for the streaming loop.
    fn handle(
        &mut self,
        record: ControlRecord,
        worker: &Worker,
        replies: &mut Vec<crate::protocol::TerminalReply>,
    ) {
        match record {
            ControlRecord::SessionConfig(settings) => {
                self.apply_session_config(settings, worker, replies)
            }
            ControlRecord::ClipboardConfig { enabled } => self.clipboard.enable(enabled),
            ControlRecord::ClipboardGet { request_id } => {
                self.clipboard
                    .request(request_id, clipboard::Operation::Get, worker)
            }
            ControlRecord::ClipboardSet { request_id, text } => {
                self.clipboard
                    .request(request_id, clipboard::Operation::Set(text), worker)
            }
            record if record.is_terminal() => self.terminals.handle(record, replies),
            // A KVM that did not ask for snapshots does not know the answer.
            ControlRecord::VideoSnapshot(_) if !self.video_snapshot => {}
            ControlRecord::VideoSchedule(_) if !self.video_schedule => {}
            ControlRecord::VideoSnapshot(request) => worker.snapshot(request),
            ControlRecord::AccessibilityGet(request) => {
                let replier = worker.replier();
                let reply = self
                    .accessibility_withdrawals
                    .until_withdrawn(move |tree| replier.reply(ServiceReply::Accessibility(tree)));
                let picked = self.capture_display.clone();
                accessibility::get(request, picked, self.accessibility_enabled, reply);
            }
            // Capture can take longer to stop than the KVM waits for it.
            // A fresh stream starts with a keyframe and the latest settings.
            ControlRecord::KeyframeRequest if self.capture_stop.pending.is_some() => {}
            ControlRecord::Config(_) if self.capture_stop.pending.is_some() => {
                self.deferred.clear();
                self.deferred.push_back(record);
            }
            record => self.deferred.push_back(record),
        }
    }

    /// The session policy, applied each time the KVM sends it: the shells
    /// and the file service follow it at once, video follows the picked
    /// display.
    fn apply_session_config(
        &mut self,
        settings: SessionSettings,
        worker: &Worker,
        replies: &mut Vec<crate::protocol::TerminalReply>,
    ) {
        let shell = self.allows_terminal && settings.terminal_enabled;
        self.terminals.set_shell(shell, replies);
        if self.files_allowed != settings.files_enabled {
            self.files_allowed = settings.files_enabled;
            let capabilities = file_transfer::capabilities(settings.files_enabled);
            worker.register(crate::protocol::Registration::File(capabilities));
        }
        if self.accessibility_enabled != settings.accessibility_enabled {
            self.accessibility_enabled = settings.accessibility_enabled;
            // The service is withdrawn from a KVM that allowed it before. A
            // read that is not done sends no answer after that.
            if accessibility::supported() && !self.accessibility_enabled {
                self.accessibility_withdrawals.withdraw(|| {
                    worker.register(crate::protocol::Registration::Accessibility { tree: false });
                });
            }
            self.register_accessibility(worker);
        }
        self.capture_display = capture_display(&settings);
    }

    /// A pass while the streaming loop waits on something else; records
    /// for the loop are kept for it.
    pub fn serve(&mut self, worker: &Worker) -> Result<(), Box<dyn Error>> {
        self.pass(worker, Duration::ZERO)
    }

    /// Keep terminal and clipboard requests moving during a native stop.
    /// On disconnect the next link inherits the pending completion.
    pub fn wait_for_capture_stop(&mut self, worker: &Worker) -> Option<bool> {
        while !self.shutdown_requested() && worker.failure().is_none() {
            match self
                .capture_stop
                .pending
                .as_ref()?
                .recv_timeout(CONTROL_POLL)
            {
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Err(err) = self.serve(worker) {
                        eprintln!("session ended while stopping capture: {err}");
                        return None;
                    }
                }
                result => {
                    let stopped = result.unwrap_or(false);
                    self.capture_stop.pending = None;
                    self.capture_stop.failed = !stopped;
                    if !stopped {
                        eprintln!("ScreenCaptureKit did not confirm the capture stopped");
                    }
                    return Some(stopped);
                }
            }
        }
        None
    }

    /// The reader may already have queued several video records in the
    /// pass that delivered the stop. Only the newest settings still apply.
    pub fn config_after_stop(&mut self) -> Option<VideoConfig> {
        self.deferred
            .drain(..)
            .rev()
            .find_map(|record| match record {
                ControlRecord::Config(config) => Some(config),
                _ => None,
            })
    }

    /// The next record for the streaming loop, kept records first. With
    /// none kept, a pass waits up to `wait` for the KVM's next record.
    pub fn next(
        &mut self,
        worker: &Worker,
        wait: Duration,
    ) -> Result<Option<ControlRecord>, Box<dyn Error>> {
        if self.deferred.is_empty() {
            self.pass(worker, wait)?;
        }
        Ok(self.deferred.pop_front())
    }

    /// Serves the session until `step` picks something out of a pass (Some),
    /// the session fails (Err), or a stop is requested (None). Records `step`
    /// does not take are consumed: nothing else waits for them.
    pub fn serve_until<T>(
        &mut self,
        worker: &Worker,
        mut step: impl FnMut(Option<ControlRecord>) -> Result<Option<T>, Box<dyn Error>>,
    ) -> Result<Option<T>, Box<dyn Error>> {
        loop {
            if self.shutdown_requested() {
                return Ok(None);
            }
            if let Some(failure) = worker.failure() {
                return Err(failure.into());
            }
            if let Some(found) = step(self.next(worker, CONTROL_POLL)?)? {
                return Ok(Some(found));
            }
        }
    }
}

fn capture_display(settings: &SessionSettings) -> Option<String> {
    (!settings.capture_display.is_empty()).then(|| settings.capture_display.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::PinStore;
    use crate::protocol::{codec::Message, ClipboardReply, ClipboardStatus, Fingerprint, Transmit};

    /// Requests answered one after another, as the KVM's web UI sends them.
    const ROUND_TRIPS: u32 = 20;

    /// The OUT endpoint as the test sees it: each message the worker
    /// writes, as it is written.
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

    /// A list that approves one KVM, and that KVM.
    fn approved_kvm(name: &str) -> (PinStore, Fingerprint) {
        let store = PinStore::temporary(name);
        let kvm = Fingerprint::parse("34:75:0F:98:BD:59:FC:FC").unwrap();
        store.approve(&kvm).unwrap();
        (store, kvm)
    }

    fn approval(name: &str) -> Approval {
        let (store, kvm) = approved_kvm(name);
        Approval::of(store, kvm)
    }

    /// The reply the session writes to a clipboard read while sharing is
    /// off: it needs no clipboard, so only the session's own loops time it.
    fn unsupported(request_id: u32) -> Message {
        let reply = ClipboardReply::Content {
            request_id,
            status: ClipboardStatus::Unsupported,
            truncated: false,
            text: String::new(),
        };
        crate::protocol::codec::service_reply(&ServiceReply::Clipboard(reply)).unwrap()
    }

    fn test_link<'a>(
        name: &str,
        shutdown: &'a AtomicBool,
        capture_stop: &'a mut CaptureStop,
    ) -> (mpsc::Sender<Input>, ControlLink<'a>) {
        let (kvm, inputs) = mpsc::channel();
        let reader = ControlReader {
            inputs,
            wakes: kvm.clone(),
            wake_queued: Arc::default(),
            stop: Arc::default(),
            refused: Arc::default(),
            thread: None,
        };
        let settings = SessionSettings::default();
        let link = ControlLink::new(
            reader,
            &settings,
            true,
            shutdown,
            Default::default(),
            approval(name),
            capture_stop,
        );
        (kvm, link)
    }

    #[test]
    fn capture_keeps_running_while_the_clipboard_owner_renders_text() {
        let (written, wire) = mpsc::channel();
        let worker = Worker::spawn(Recorder {
            written,
            cancelled: Arc::default(),
        });
        let shutdown = AtomicBool::new(false);
        let mut stop = CaptureStop::default();
        let (kvm, mut link) = test_link("clipboard", &shutdown, &mut stop);
        link.next_report = Instant::now() + SESSION_INFO_INTERVAL;
        let (reading, release) = link.clipboard.hold_first_read(worker.replier());
        let send = |record| kvm.send(Input::Record(Ok(record))).unwrap();
        let copy = |request_id: u32| {
            send(ControlRecord::ClipboardSet {
                request_id,
                text: request_id.to_string(),
            })
        };
        let expect = |request_id, status| {
            let reply = ServiceReply::Clipboard(ClipboardReply::Status { request_id, status });
            assert_eq!(
                wire.recv_timeout(Duration::from_secs(5)).unwrap(),
                crate::protocol::codec::service_reply(&reply).unwrap()
            );
        };

        copy(1);
        send(ControlRecord::ClipboardConfig { enabled: true });
        copy(2);
        assert!(link.next(&worker, Duration::ZERO).unwrap().is_none());
        expect(1, ClipboardStatus::Unsupported);
        reading.recv_timeout(Duration::from_secs(5)).unwrap();

        // Each pass returns to capture while the read is held, even
        // when the clipboard queue fills.
        copy(3);
        copy(4);
        copy(5);
        for _ in 0..3 {
            send(ControlRecord::KeyframeRequest);
            assert_eq!(
                link.next(&worker, Duration::ZERO).unwrap(),
                Some(ControlRecord::KeyframeRequest)
            );
        }
        expect(5, ClipboardStatus::Failed);
        release.send(()).unwrap();
        expect(2, ClipboardStatus::Ok);
        expect(3, ClipboardStatus::Ok);
        expect(4, ClipboardStatus::Ok);
    }

    #[test]
    fn turning_sharing_back_on_does_not_authorize_earlier_clipboard_requests() {
        let (written, wire) = mpsc::channel();
        let worker = Worker::spawn(Recorder {
            written,
            cancelled: Arc::default(),
        });
        let shutdown = AtomicBool::new(false);
        let mut stop = CaptureStop::default();
        let (kvm, mut link) = test_link("sharing", &shutdown, &mut stop);
        link.next_report = Instant::now() + SESSION_INFO_INTERVAL;
        let (reading, release) = link.clipboard.hold_first_read(worker.replier());
        let send = |record| kvm.send(Input::Record(Ok(record))).unwrap();
        send(ControlRecord::ClipboardConfig { enabled: true });
        send(ControlRecord::ClipboardSet {
            request_id: 1,
            text: "new".into(),
        });
        link.serve(&worker).unwrap();
        reading.recv_timeout(Duration::from_secs(5)).unwrap();

        // Both the write waiting for the old owner and the read queued
        // behind it belong to the original grant.
        send(ControlRecord::ClipboardGet { request_id: 2 });
        send(ControlRecord::ClipboardConfig { enabled: false });
        send(ControlRecord::ClipboardConfig { enabled: true });
        link.serve(&worker).unwrap();
        release.send(()).unwrap();
        let status = ClipboardStatus::Failed;
        for reply in [
            ClipboardReply::Status {
                request_id: 1,
                status,
            },
            ClipboardReply::Content {
                request_id: 2,
                status,
                truncated: false,
                text: String::new(),
            },
        ] {
            assert_eq!(
                wire.recv_timeout(Duration::from_secs(5)).unwrap(),
                crate::protocol::codec::service_reply(&ServiceReply::Clipboard(reply)).unwrap()
            );
        }
    }

    fn paused_config() -> VideoConfig {
        use crate::protocol::{DisplayLayout, VideoCodec};
        VideoConfig {
            video_enabled: false,
            layout: DisplayLayout::Mirror,
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            target_kbps: 0,
            maximum_fps: 0,
        }
    }

    fn disconnect_while_stopping(worker: &Worker, shutdown: &AtomicBool, stop: &mut CaptureStop) {
        let (old, mut link) = test_link("disconnect", shutdown, stop);
        old.send(Input::Record(Err("USB disconnected".into())))
            .unwrap();
        let result =
            crate::video::stream::wait_for_video_enabled(paused_config(), worker, &mut link);
        assert_eq!(result.unwrap(), None);
    }

    // The clipboard reply tells the test the whole preceding burst of
    // video commands reached the link before the native stop completed.
    fn queue_video_and_clipboard(kvm: &mpsc::Sender<Input>, on: VideoConfig) {
        for target_kbps in (0..256).rev() {
            let config = VideoConfig { target_kbps, ..on };
            kvm.send(Input::Record(Ok(ControlRecord::Config(config))))
                .unwrap();
            kvm.send(Input::Record(Ok(ControlRecord::KeyframeRequest)))
                .unwrap();
        }
        kvm.send(Input::Record(Ok(ControlRecord::ClipboardGet {
            request_id: 1,
        })))
        .unwrap();
    }

    /// Simulate a slow native stop. The clipboard must work before the stop
    /// completes, and an early resume must wait for it. A failed stop never
    /// authorizes the KVM to remove the display.
    #[test]
    fn capture_stop_serves_the_link_and_only_confirms_success() {
        use crate::protocol::{VIDEO_SERVICE, VIDEO_STATUS};
        use crate::video::stream::wait_for_video_enabled;

        let (written, wire) = mpsc::channel();
        let worker = Worker::spawn(Recorder {
            written,
            cancelled: Arc::default(),
        });
        let shutdown = AtomicBool::new(false);
        let off = paused_config();
        let on = VideoConfig {
            video_enabled: true,
            ..off
        };
        let status = |msg: &Message| (msg.service, msg.kind) == (VIDEO_SERVICE, VIDEO_STATUS);
        for (initial, success) in [
            (off, false),
            (off, true),
            (
                VideoConfig {
                    target_kbps: 7000,
                    ..on
                },
                true,
            ),
        ] {
            let (done, pending) = mpsc::channel();
            let mut stop = CaptureStop {
                pending: Some(pending),
                failed: false,
            };
            disconnect_while_stopping(&worker, &shutdown, &mut stop);
            let (kvm, mut link) = test_link("pause", &shutdown, &mut stop);
            thread::scope(|scope| {
                let session =
                    scope.spawn(|| wait_for_video_enabled(initial, &worker, &mut link).unwrap());
                queue_video_and_clipboard(&kvm, on);
                loop {
                    let msg = wire.recv_timeout(Duration::from_secs(5)).unwrap();
                    assert!(!status(&msg));
                    if msg == unsupported(1) {
                        break;
                    }
                }
                done.send(success).unwrap();
                drop(done);
                assert_eq!(session.join().unwrap(), Some(on));
                let statuses: Vec<_> = wire
                    .try_iter()
                    .filter(status)
                    .map(|msg| msg.payload[0])
                    .collect();
                assert_eq!(
                    statuses,
                    vec![0u8; usize::from(success && !initial.video_enabled)]
                );
            });
            assert!(link.deferred.is_empty());
        }
    }

    #[test]
    fn the_stream_gets_a_schedule_only_if_the_kvm_agreed_to_it() {
        let (written, _wire) = mpsc::channel();
        let worker = Worker::spawn(Recorder {
            written,
            cancelled: Arc::default(),
        });
        let shutdown = AtomicBool::new(false);
        let mut stop = CaptureStop::default();
        let (_kvm, mut link) = test_link("schedule", &shutdown, &mut stop);
        let schedule = ControlRecord::VideoSchedule(crate::protocol::VideoSchedule {
            period_us: 10_000,
            shift_us: 0,
        });
        for agreed in [false, true] {
            link.video_schedule = agreed;
            link.handle(schedule.clone(), &worker, &mut Vec::new());
            assert_eq!(!link.deferred.is_empty(), agreed);
        }
    }

    #[test]
    fn failed_stop_is_not_acknowledged_on_a_new_connection() {
        use crate::protocol::{VIDEO_SERVICE, VIDEO_STATUS};
        use crate::video::stream::wait_for_video_enabled;

        let (written, wire) = mpsc::channel();
        let worker = Worker::spawn(Recorder {
            written,
            cancelled: Arc::default(),
        });
        let shutdown = AtomicBool::new(false);
        let (done, pending) = mpsc::channel();
        let mut stop = CaptureStop {
            pending: Some(pending),
            failed: false,
        };
        {
            let (_, mut link) = test_link("failure", &shutdown, &mut stop);
            done.send(false).unwrap();
            assert_eq!(link.wait_for_capture_stop(&worker), Some(false));
        }
        let (kvm, mut link) = test_link("after-failure", &shutdown, &mut stop);
        let off = paused_config();
        let on = VideoConfig {
            video_enabled: true,
            ..off
        };
        kvm.send(Input::Record(Ok(ControlRecord::Config(on))))
            .unwrap();
        assert_eq!(
            wait_for_video_enabled(off, &worker, &mut link).unwrap(),
            Some(on)
        );
        assert!(!wire
            .try_iter()
            .any(|msg| (msg.service, msg.kind) == (VIDEO_SERVICE, VIDEO_STATUS)));
    }

    /// The time from each request reaching the link to its reply leaving on
    /// the wire, for requests sent one after another while the session waits
    /// for a video.config that does not come, as it does while the KVM keeps
    /// video off.
    fn round_trips() -> Vec<Duration> {
        let (written, wire) = mpsc::channel();
        let worker = Worker::spawn(Recorder {
            written,
            cancelled: Arc::default(),
        });
        let shutdown = AtomicBool::new(false);
        let mut stop = CaptureStop::default();
        let (kvm, mut link) = test_link("round-trips", &shutdown, &mut stop);
        let receive = || wire.recv_timeout(Duration::from_secs(5)).expect("a write");
        thread::scope(|scope| {
            let session = scope.spawn(|| {
                link.serve_until(&worker, |_| Ok(None::<()>))
                    .map_err(|err| err.to_string())
            });
            // The first pass reports the displays: the loop is serving.
            receive();
            let round_trips = (1..=ROUND_TRIPS)
                .map(|request_id| {
                    let reply = unsupported(request_id);
                    let sent = Instant::now();
                    kvm.send(Input::Record(Ok(ControlRecord::ClipboardGet {
                        request_id,
                    })))
                    .unwrap();
                    while receive() != reply {}
                    sent.elapsed()
                })
                .collect();
            shutdown.store(true, Ordering::Relaxed);
            assert_eq!(session.join().unwrap(), Ok(None));
            round_trips
        })
    }

    #[test]
    fn a_request_is_answered_without_waiting_out_the_poll() {
        let mut round_trips = round_trips();
        round_trips.sort();
        let median = round_trips[round_trips.len() / 2];
        assert!(
            median < CONTROL_POLL / 2,
            "median {median:?}; round trips {round_trips:?}"
        );
    }

    /// More replies than a worker pass serves, queued at once while no frame
    /// comes: the worker yields to video between passes but does not wait
    /// for a frame while replies are left.
    #[test]
    fn queued_replies_are_written_without_waiting_for_frames() {
        // They take 100 passes, and a wait of 250 ms for a frame after each would
        // add up to 25 seconds, far more than a busy computer needs for them.
        const REPLIES: u32 = 800;
        let (written, wire) = mpsc::channel();
        let worker = Worker::spawn(Recorder {
            written,
            cancelled: Arc::default(),
        });
        let started = Instant::now();
        for request_id in 1..=REPLIES {
            let reply = ClipboardReply::Content {
                request_id,
                status: ClipboardStatus::Unsupported,
                truncated: false,
                text: String::new(),
            };
            worker.reply(ServiceReply::Clipboard(reply));
        }
        for request_id in 1..=REPLIES {
            let message = wire.recv_timeout(Duration::from_secs(5)).expect("a write");
            assert_eq!(message, unsupported(request_id));
        }
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
    }

    /// Output that a shell prints right after a forward collects for its
    /// interval and is written when the interval ends, although no record
    /// and no further output ends the link's wait.
    #[test]
    fn output_that_collects_is_written_when_its_interval_ends() {
        let (written, wire) = mpsc::channel();
        let worker = Worker::spawn(Recorder {
            written,
            cancelled: Arc::default(),
        });
        let (kvm, inputs) = mpsc::channel();
        let reader = ControlReader {
            inputs,
            wakes: kvm,
            wake_queued: Arc::default(),
            stop: Arc::default(),
            refused: Arc::default(),
            thread: None,
        };
        let shutdown = AtomicBool::new(false);
        let settings = SessionSettings::default();
        let mut stop = CaptureStop::default();
        let mut link = ControlLink::new(
            reader,
            &settings,
            true,
            &shutdown,
            Default::default(),
            approval("output"),
            &mut stop,
        );
        let print = link.terminals.printing(7);
        let print_and_wait = |data: &[u8]| {
            let reply = crate::protocol::TerminalReply::Output {
                session_id: 7,
                data: data.to_vec(),
            };
            let message =
                crate::protocol::codec::service_reply(&ServiceReply::Terminal(reply)).unwrap();
            assert!(print(data));
            while wire.recv_timeout(Duration::from_secs(5)).expect("a write") != message {}
        };
        thread::scope(|scope| {
            let session = scope.spawn(|| {
                link.serve_until(&worker, |_| Ok(None::<()>))
                    .map_err(|err| err.to_string())
            });
            let mut waits: Vec<Duration> = (0..ROUND_TRIPS)
                .map(|_| {
                    print_and_wait(b"first");
                    let printed = Instant::now();
                    print_and_wait(b"second");
                    printed.elapsed()
                })
                .collect();
            shutdown.store(true, Ordering::Relaxed);
            assert_eq!(session.join().unwrap(), Ok(None));
            waits.sort();
            let median = waits[waits.len() / 2];
            assert!(
                median < CONTROL_POLL / 2,
                "median {median:?}; waits {waits:?}"
            );
        });
    }

    /// A shell needs the word of the user and that of the KVM, also after the
    /// KVM changed its mind.
    #[test]
    fn a_kvm_gets_no_shell_that_the_user_does_not_allow() {
        let (written, _wire) = mpsc::channel();
        let worker = Worker::spawn(Recorder {
            written,
            cancelled: Arc::default(),
        });
        let shutdown = AtomicBool::new(false);
        let settings = |terminal_enabled| SessionSettings {
            terminal_enabled,
            ..Default::default()
        };
        for allows_terminal in [false, true] {
            let (kvm, inputs) = mpsc::channel();
            let reader = ControlReader {
                inputs,
                wakes: kvm,
                wake_queued: Arc::default(),
                stop: Arc::default(),
                refused: Arc::default(),
                thread: None,
            };
            let mut stop = CaptureStop::default();
            let mut link = ControlLink::new(
                reader,
                &settings(true),
                allows_terminal,
                &shutdown,
                Default::default(),
                approval("shell"),
                &mut stop,
            );
            assert_eq!(link.terminal_enabled(), allows_terminal);
            link.apply_session_config(settings(false), &worker, &mut Vec::new());
            assert!(!link.terminal_enabled());
            link.apply_session_config(settings(true), &worker, &mut Vec::new());
            assert_eq!(link.terminal_enabled(), allows_terminal);
        }
    }

    /// `--forget-kvm` runs in another process and changes only the list;
    /// the open session with that KVM ends and serves nothing more, and a
    /// session with another KVM does not end.
    #[test]
    fn a_session_ends_when_its_kvm_is_forgotten() {
        let (written, _wire) = mpsc::channel();
        let worker = Worker::spawn(Recorder {
            written,
            cancelled: Arc::default(),
        });
        let (store, kvm) = approved_kvm("forgotten");
        let other = Fingerprint::parse("00:75:0F:98:BD:59:FC:FC").unwrap();
        store.approve(&other).unwrap();
        let shutdown = AtomicBool::new(false);
        let settings = SessionSettings::default();
        // Each pass waits for CONTROL_POLL, so these last longer than the second
        // after which the list is read, however late each one comes.
        let passes = 30;
        let serve = |approved: Fingerprint| {
            let (kvm, inputs) = mpsc::channel();
            let reader = ControlReader {
                inputs,
                wakes: kvm,
                wake_queued: Arc::default(),
                stop: Arc::default(),
                refused: Arc::default(),
                thread: None,
            };
            let approval = Approval::of(store.clone(), approved);
            let mut stop = CaptureStop::default();
            let mut link = ControlLink::new(
                reader,
                &settings,
                true,
                &shutdown,
                Default::default(),
                approval,
                &mut stop,
            );
            let mut served = 0;
            let ended = link
                .serve_until(&worker, |_| {
                    served += 1;
                    Ok((served == passes).then_some("still open"))
                })
                .map_err(|err| err.to_string());
            let refused = link
                .serve(&worker)
                .is_err_and(|err| err.is::<NotApproved>());
            (ended, refused)
        };
        assert!(store.forget(&kvm).unwrap());
        thread::scope(|scope| {
            let forgotten = scope.spawn(|| serve(kvm));
            let kept = scope.spawn(|| serve(other));
            assert_eq!(forgotten.join().unwrap(), (Ok(None), true));
            assert_eq!(kept.join().unwrap(), (Ok(Some("still open")), false));
        });
    }

    /// A session that closes at once, as for a forgotten KVM, writes
    /// session.close ahead of the replies that wait. The writer is in its
    /// first write when the close is asked for, as with a KVM that reads
    /// slowly.
    #[test]
    fn a_session_closed_at_once_writes_no_reply_that_waits() {
        struct Gated {
            written: mpsc::Sender<Message>,
            closing: mpsc::Receiver<Arc<AtomicBool>>,
            cancelled: Arc<AtomicBool>,
        }

        impl Transmit for Gated {
            fn cancellation(&self) -> &Arc<AtomicBool> {
                &self.cancelled
            }

            /// Waits until the close is asked for.
            fn send(&mut self, message: &Message) -> Result<(), Box<dyn Error>> {
                if let Ok(closing) = self.closing.recv() {
                    while !closing.load(Ordering::Acquire) {
                        thread::yield_now();
                    }
                }
                let _ = self.written.send(message.clone());
                Ok(())
            }

            fn send_frame(
                &mut self,
                _: &[u8],
                _: u64,
                _: bool,
                _: bool,
            ) -> Result<(), Box<dyn Error>> {
                Ok(())
            }
        }

        let (written, wire) = mpsc::channel();
        let (gate, closing) = mpsc::channel();
        let mut worker = Worker::spawn(Gated {
            written,
            closing,
            cancelled: Arc::default(),
        });
        for request_id in 1..=ROUND_TRIPS {
            let reply = ClipboardReply::Content {
                request_id,
                status: ClipboardStatus::Unsupported,
                truncated: false,
                text: String::new(),
            };
            worker.reply(ServiceReply::Clipboard(reply));
        }
        gate.send(Arc::clone(&worker.closing)).unwrap();
        drop(gate);
        worker.stop_now();
        let written: Vec<Message> = wire.try_iter().collect();
        let close = crate::protocol::codec::close(crate::protocol::CloseReason::Shutdown);
        assert_eq!(written.last(), Some(&close));
        // At most the reply that was in its write when the close was asked.
        assert!(written.len() <= 2, "wrote {} messages", written.len());
    }

    /// A KVM that sends records faster than the link serves them keeps a
    /// pass from its end. The pass refuses a forgotten KVM all the same,
    /// with records still to serve: here, more records than a pass serves
    /// between two reads of the list.
    #[test]
    fn a_pass_refuses_a_forgotten_kvm_while_records_are_left() {
        const BACKLOG: u32 = 200_000;
        const READ_INTERVAL: Duration = Duration::from_millis(5);
        // The receiver is gone, so the replies do not collect.
        let (written, _) = mpsc::channel();
        let worker = Worker::spawn(Recorder {
            written,
            cancelled: Arc::default(),
        });
        let (kvm, inputs) = mpsc::channel();
        for request_id in 1..=BACKLOG {
            let record = ControlRecord::ClipboardGet { request_id };
            kvm.send(Input::Record(Ok(record))).unwrap();
        }
        let reader = ControlReader {
            inputs,
            wakes: kvm,
            wake_queued: Arc::default(),
            stop: Arc::default(),
            refused: Arc::default(),
            thread: None,
        };
        let (store, fingerprint) = approved_kvm("backlog");
        assert!(store.forget(&fingerprint).unwrap());
        let shutdown = AtomicBool::new(false);
        let settings = SessionSettings::default();
        // The first read of the list comes after the pass has started.
        let approval = Approval::read_every(READ_INTERVAL, store, fingerprint);
        let mut stop = CaptureStop::default();
        let mut link = ControlLink::new(
            reader,
            &settings,
            true,
            &shutdown,
            Default::default(),
            approval,
            &mut stop,
        );
        let served = link.serve(&worker);
        assert!(served.is_err_and(|err| err.is::<NotApproved>()));
    }

    /// A shell's output ends the link's wait for the KVM's next record at
    /// once, so its output does not wait out CONTROL_POLL.
    #[test]
    fn a_shell_wake_ends_the_wait_for_a_record() {
        let (kvm, inputs) = mpsc::channel();
        let mut reader = ControlReader {
            inputs,
            wakes: kvm,
            wake_queued: Arc::default(),
            stop: Arc::default(),
            refused: Arc::default(),
            thread: None,
        };
        let wake = reader.shell_wake();
        let shell = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            wake();
        });
        let started = Instant::now();
        assert!(reader.take(Duration::from_secs(5)).unwrap().is_none());
        let waited = started.elapsed();
        shell.join().unwrap();
        assert!(waited < Duration::from_secs(1), "waited {waited:?}");
    }
}
