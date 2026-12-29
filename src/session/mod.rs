//! One USB session with the KVM. The session opens with a reset and a hello,
//! registers the services that need no capture, and registers video whenever
//! the capture probes pass. A video failure withdraws video and keeps the
//! session; only a wire failure ends it.
//!
//! Two threads own the link: the worker writes the OUT endpoint
//! (`worker`), and the control reader drains the IN endpoint (`control`).
//! The thread that runs the session streams video and serves the records.

mod clipboard;
pub mod control;
pub mod worker;

use crate::approval::{Approval, PinStore};
use crate::direct::pairing::Settings;
use crate::protocol::{self, ControlRecord, Registration, VideoConfig};
use crate::services::{file_transfer, update};
use crate::supervisor::update::{Installation, Staged};
use crate::video::{self, display, stream, CaptureFailure};
use control::{CaptureStop, ControlLink, ControlReader};
use std::{
    error::Error,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use worker::Worker;

/// How long a thread serving the session waits for a record before it
/// checks the session again; a record ends the wait at once.
pub const CONTROL_POLL: Duration = Duration::from_millis(50);
/// How often the capture probes run while video is unregistered.
const CAPTURE_PROBE_INTERVAL: Duration = Duration::from_secs(2);
/// The longest wait between probes that fail for the same reason. Each
/// probe that builds the pipeline writes the libraries' own lines to the
/// log, so a failure that stays, such as a missing driver, must not write
/// them every CAPTURE_PROBE_INTERVAL.
const CAPTURE_PROBE_INTERVAL_MAX: Duration = Duration::from_secs(30);
/// How long video stays withdrawn after a capture or encode failure. A
/// display that does not come back, or an encoder that does not open, must
/// not make the KVM re-plug its display at every probe.
const VIDEO_RETRY: Duration = Duration::from_secs(10);
/// How long the KVM has to answer a video registration with video.config.
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(15);

/// Both USB threads. Teardown completes before `run` returns, so the next
/// session cannot claim the interface while this one still holds it.
struct Session<'a> {
    worker: Worker,
    link: ControlLink<'a>,
}

impl<'a> Session<'a> {
    fn open(
        shutdown: &'a AtomicBool,
        installation: Option<&Installation>,
        capture_stop: &'a mut CaptureStop,
    ) -> Result<(Self, String), Box<dyn Error>> {
        let store = PinStore::for_user()?;
        let negotiated = protocol::find_and_negotiate(&store.load()?)?;
        let approval = Approval::of(store, negotiated.kvm);
        let worker = Worker::spawn(negotiated.tx);
        let settings = negotiated.settings;
        let replier = worker.replier();
        let files = file_transfer::Files::new(settings.files_enabled, move |reply| {
            replier.reply(protocol::ServiceReply::File(reply))
        });
        let replier = worker.replier();
        let staged = update::StagedUpdate::default();
        let updates = update::Updates::new(installation.cloned(), staged.clone(), move |reply| {
            replier.reply(protocol::ServiceReply::Update(reply))
        });
        let reader = ControlReader::spawn(negotiated.rx, files, updates);
        let allows_terminal = Settings::of_user().allow_terminal;
        if settings.terminal_enabled && !allows_terminal {
            eprintln!("ipkvm-os-services: the KVM gets no shell, as the settings allow none");
        }
        let mut link = ControlLink::new(
            reader,
            &settings,
            allows_terminal,
            shutdown,
            staged,
            approval,
            capture_stop,
        );
        link.clipboard
            .register(settings.clipboard_primary, worker.replier());
        Ok((Self { worker, link }, negotiated.device))
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        self.worker.cancel_and_join();
        self.link.stop_reader();
    }
}

/// A display asleep when video last stopped: the display the user picked,
/// if any, and the display's name.
type PausedDisplay = (Option<String>, String);

/// Runs one session until the KVM or the user ends it. Ok means a clean
/// stop, or a staged update package to install.
pub fn run(
    shutdown: &AtomicBool,
    installation: Option<&Installation>,
    capture_stop: &mut CaptureStop,
) -> Result<Option<Staged>, Box<dyn Error>> {
    #[cfg(windows)]
    {
        raise_thread_priority();
        raise_gpu_priority();
    }
    let startup = Instant::now();
    let (mut session, device) = Session::open(shutdown, installation, capture_stop)?;
    let Session { worker, link } = &mut session;
    log_startup(&startup, "usb_ready");
    register_services(worker, link, installation);
    let served = serve(&startup, &device, worker, link);
    // A staged package installs however the session ended: the KVM has its
    // Installing status and waits for the new version.
    match (link.take_staged(), served) {
        (Some(staged), Err(err)) => {
            eprintln!("ipkvm-os-services: {err}");
            Ok(Some(staged))
        }
        (staged, served) => served.map(|()| staged),
    }
}

/// Serves the session until it ends, then closes it cleanly. Err means a
/// wire failure. A session that ends because the user removed its KVM from
/// the approved list closes cleanly too, and the next handshake refuses the
/// KVM. Its services end before the close: the close waits for the KVM to
/// read it, and a KVM that does not read must have no access meanwhile. The
/// close goes out ahead of the replies that wait, and no frame follows.
fn serve(
    startup: &Instant,
    device: &str,
    worker: &mut Worker,
    link: &mut ControlLink,
) -> Result<(), Box<dyn Error>> {
    let result = serve_video(startup, device, worker, link);
    link.clipboard.enable(false);
    match result {
        Err(err) if !err.is::<protocol::NotApproved>() => return Err(err),
        _ => {}
    }
    if link.approval_withdrawn() {
        link.end_services();
        worker.stop_now();
    } else {
        worker.stop();
    }
    Ok(())
}

/// Probes for capture and streams video until the session is asked to stop.
fn serve_video(
    startup: &Instant,
    device: &str,
    worker: &mut Worker,
    link: &mut ControlLink,
) -> Result<(), Box<dyn Error>> {
    let mut first_probe = Duration::ZERO;
    let mut paused: Option<PausedDisplay> = None;
    loop {
        let Some(found) = wait_for_capture(first_probe, paused.as_ref(), worker, link)? else {
            break;
        };
        let mut selector = display::DisplaySelector::new(link.capture_display());
        worker.register(Registration::Video(protocol::VideoCapabilities {
            sets_display_mode: link.sets_display_mode(),
            snapshot: link.offers_snapshot(),
            schedule: link.offers_schedule(),
            ..found
        }));
        let Some(config) = wait_for_video_config(worker, link)? else {
            break;
        };
        log_startup(startup, "video_registered");
        let streamed = stream::stream_video(startup, device, &mut selector, config, worker, link);
        match streamed {
            Ok(()) => break,
            Err(err) if worker.failure().is_some() => return Err(err),
            Err(err) => {
                paused = withdraw_video(err.as_ref(), &selector, config, worker, link)?;
                first_probe = VIDEO_RETRY;
            }
        }
    }
    Ok(())
}

/// Terminal, file transfer and updates register at once with the policy
/// the session opened with. A later session.config re-registers what
/// it changes. An installation that cannot replace itself offers no updates.
fn register_services(worker: &Worker, link: &ControlLink, installation: Option<&Installation>) {
    worker.register(Registration::Terminal {
        shell: link.terminal_enabled(),
    });
    worker.register(Registration::File(file_transfer::capabilities(
        link.files_allowed(),
    )));
    if let Some(installation) = installation {
        worker.register(Registration::Update(installation.package()));
    }
    link.register_accessibility(worker);
}

/// Stops capture and withdraws video after a video failure, keeping the
/// session. A display that is asleep pauses the probes until it wakes
/// instead of spending the retry budget; returns that display.
fn withdraw_video(
    err: &(dyn Error + 'static),
    selector: &display::DisplaySelector,
    config: VideoConfig,
    worker: &Worker,
    link: &mut ControlLink,
) -> Result<Option<PausedDisplay>, Box<dyn Error>> {
    let asleep = selector.inactive_display().unwrap_or(None);
    match &asleep {
        Some(name) => eprintln!("video paused: display {name} is inactive; waiting for wake"),
        None => eprintln!("ipkvm-os-services: video stopped: {err}"),
    }
    worker.stop_capture(Some(config), asleep.is_some(), link)?;
    worker.register(Registration::VideoWithdrawn);
    // A fault recorded for this failure must not end the next registration.
    let _ = worker.take_fault();
    Ok(asleep.map(|name| (link.capture_display(), name)))
}

/// Serves the session until the capture probes pass; None when the session
/// is asked to stop. The checks before a probe run every
/// CAPTURE_PROBE_INTERVAL, and a probe runs only while they pass. While a
/// probe that ran fails for the same reason again, the wait for the next
/// probe doubles up to CAPTURE_PROBE_INTERVAL_MAX.
fn wait_for_capture(
    first_probe: Duration,
    paused: Option<&PausedDisplay>,
    worker: &Worker,
    link: &mut ControlLink,
) -> Result<Option<protocol::VideoCapabilities>, Box<dyn Error>> {
    let mut schedule = ProbeSchedule::new(Instant::now(), first_probe);
    let mut last_reason = None;
    let mut probe = Probe::default();
    loop {
        if link.shutdown_requested() {
            probe.join();
            return Ok(None);
        }
        if let Some(failure) = worker.failure() {
            probe.join();
            return Err(failure.into());
        }
        if let Err(err) = link.next(worker, CONTROL_POLL) {
            probe.join();
            return Err(err);
        }
        // Only a probe that ran wrote to the log; the checks before it
        // are silent, and what they wait for (a display, a permission the
        // user grants) must start video soon after it changes.
        let (result, probed) = match probe.result() {
            Some(result) => (Some(result), true),
            None if probe.running() || !schedule.check_due(Instant::now()) => continue,
            None if !capture_display_present(paused, link)? => (None, false),
            None => match capture_allowed() {
                Ok(()) => {
                    if schedule.checks_passed(Instant::now()) {
                        probe.start(link.capture_display());
                    }
                    continue;
                }
                Err(reason) => (Some(Err(reason)), false),
            },
        };
        let same_failure = match result {
            Some(Ok(found)) => return Ok(Some(found)),
            Some(Err(reason)) if last_reason != Some(reason) => {
                eprintln!("ipkvm-os-services: video not available: {reason}");
                last_reason = Some(reason);
                false
            }
            Some(Err(reason)) => probed && !reason.waits_for_helper(),
            None => false,
        };
        schedule.failed(Instant::now(), same_failure);
    }
}

/// When the checks before a probe and the probe itself run next. The checks
/// write nothing to the log, so they keep CAPTURE_PROBE_INTERVAL. Only the
/// probe waits longer while it fails for the same reason.
struct ProbeSchedule {
    interval: Duration,
    next_check: Instant,
    next_probe: Instant,
}

impl ProbeSchedule {
    fn new(now: Instant, first_probe: Duration) -> Self {
        Self {
            interval: CAPTURE_PROBE_INTERVAL,
            next_check: now + first_probe,
            next_probe: now + first_probe,
        }
    }

    fn check_due(&self, now: Instant) -> bool {
        now >= self.next_check
    }

    /// Whether the probe may start now that the checks passed. When it may
    /// not, the checks run again after CAPTURE_PROBE_INTERVAL.
    fn checks_passed(&mut self, now: Instant) -> bool {
        if now >= self.next_probe {
            return true;
        }
        self.next_check = now + CAPTURE_PROBE_INTERVAL;
        false
    }

    /// Plans the next round after video did not start. `same_failure` is
    /// true when a probe ran and failed for the reason already logged; the
    /// wait for the next probe then doubles. Any other result, a new reason
    /// or a check that did not pass, starts again at CAPTURE_PROBE_INTERVAL.
    fn failed(&mut self, now: Instant, same_failure: bool) {
        self.interval = if same_failure {
            (self.interval * 2).min(CAPTURE_PROBE_INTERVAL_MAX)
        } else {
            CAPTURE_PROBE_INTERVAL
        };
        self.next_check = now + CAPTURE_PROBE_INTERVAL;
        self.next_probe = now + self.interval;
    }
}

/// A capture probe on its own thread. To try the encoders can take seconds, and
/// the session thread must keep answering the KVM meanwhile: the KVM gives a
/// clipboard request 2 s.
#[derive(Default)]
struct Probe(Option<std::thread::JoinHandle<Result<protocol::VideoCapabilities, CaptureFailure>>>);

impl Probe {
    fn start(&mut self, pick: Option<String>) {
        let thread = std::thread::Builder::new()
            .name("capture-probe".into())
            .spawn(move || probe_capture(pick))
            .expect("spawn capture probe thread");
        self.0 = Some(thread);
    }

    fn running(&self) -> bool {
        self.0.is_some()
    }

    /// The result of a probe that has finished. A probe that panicked
    /// reports the failure that asks for the log.
    fn result(&mut self) -> Option<Result<protocol::VideoCapabilities, CaptureFailure>> {
        if !self.0.as_ref()?.is_finished() {
            return None;
        }
        let thread = self.0.take()?;
        Some(thread.join().unwrap_or(Err(PROBE_PANICKED)))
    }

    /// Waits for a probe that still runs, so that the next probe never runs
    /// alongside it.
    fn join(&mut self) {
        if let Some(thread) = self.0.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(target_os = "linux")]
const PROBE_PANICKED: CaptureFailure = CaptureFailure::Kms(video::kms::KmsFailure::PipelineFailed);
#[cfg(not(target_os = "linux"))]
const PROBE_PANICKED: CaptureFailure = CaptureFailure::EncoderUnavailable;

/// Whether this build may capture the screen. macOS keys the grant to the
/// code signature, and a capture opened without it fails at its first
/// frame, so the grant is checked before a probe, on the session thread,
/// which may show the system's request.
fn capture_allowed() -> Result<(), CaptureFailure> {
    #[cfg(target_os = "macos")]
    if !crate::macos::screen_recording::granted() {
        crate::macos::screen_recording::request_once();
        return Err(CaptureFailure::ScreenRecordingNotGranted);
    }
    Ok(())
}

/// Whether the display capture would use is present and awake. Re-plugging
/// the KVM's display cannot make an absent display appear, so the probes
/// wait for it instead of disturbing the desktop.
fn capture_display_present(
    paused: Option<&PausedDisplay>,
    link: &ControlLink,
) -> Result<bool, Box<dyn Error>> {
    let requested = link.capture_display();
    let asleep = paused
        .filter(|(pick, _)| *pick == requested)
        .map(|(_, name)| name.clone());
    Ok(match requested.or(asleep) {
        Some(name) => display::find_online(&name)?.is_some(),
        None => display::DisplaySelector::new(None)
            .inactive_display()?
            .is_none(),
    })
}

/// The capabilities to register, or why there is no capture yet. The answer
/// changes while the session is open: a grant arrives, a display comes back. The
/// display that the user picked (`pick`) decides where the probe looks, and
/// elsewhere than on Linux how large the pictures are.
fn probe_capture(pick: Option<String>) -> Result<protocol::VideoCapabilities, CaptureFailure> {
    #[cfg(target_os = "linux")]
    {
        // The probe grabs a live scanout, which is absent while the KVM
        // re-plugs the display; a later probe finds it.
        let video::kms::Probed { target, encoder } =
            video::kms::probe(pick).map_err(CaptureFailure::Kms)?;
        eprintln!("KMS capture available on {target} with {encoder}");
        Ok(protocol::VideoCapabilities::new(video::kms::h265_enabled(
            &target,
        )))
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Without a display, H.265 has to work for the largest stream.
        let largest = (
            protocol::CAPTURE_MAX_WIDTH as usize,
            protocol::CAPTURE_MAX_HEIGHT as usize,
        );
        let displays = display::Display::all().unwrap_or_default();
        let selected = display::DisplaySelector::new(pick).select(displays);
        let (size, fps) = match selected {
            Ok(Some(display)) => (
                (display.width(), display.height()),
                display.shown_fps(video::FPS),
            ),
            _ => (largest, video::FPS),
        };
        let h265 = video::ram::has_h265(stream::capture_size(size), fps);
        Ok(protocol::VideoCapabilities::new(h265))
    }
}

/// The KVM answers a video registration with video.config.
fn wait_for_video_config(
    worker: &Worker,
    link: &mut ControlLink,
) -> Result<Option<VideoConfig>, Box<dyn Error>> {
    let deadline = Instant::now() + REGISTRATION_TIMEOUT;
    link.serve_until(worker, |record| match record {
        Some(ControlRecord::Config(config)) => Ok(Some(config)),
        _ if Instant::now() >= deadline => {
            Err("the KVM did not answer the video registration".into())
        }
        _ => Ok(None),
    })
}

/// Runs the calling thread at high priority, so that capture, encoding and
/// sending keep their pace while the desktop is busy.
#[cfg(windows)]
pub(crate) fn raise_thread_priority() {
    use winapi::um::{
        processthreadsapi::{GetCurrentThread, SetThreadPriority},
        winbase::THREAD_PRIORITY_HIGHEST,
    };
    if unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST as i32) } == 0 {
        let error = std::io::Error::last_os_error();
        eprintln!("could not raise the thread priority: {error}");
    }
}

/// Lets the graphics card run the short work of capture and encoding between
/// the draw calls of a game that keeps it busy. Windows can refuse it, and
/// video then waits its turn.
#[cfg(windows)]
pub(crate) fn raise_gpu_priority() {
    use winapi::{shared::ntdef::HANDLE, um::processthreadsapi::GetCurrentProcess};
    /// D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH.
    const HIGH: i32 = 4;
    #[link(name = "gdi32")]
    extern "system" {
        fn D3DKMTSetProcessSchedulingPriorityClass(process: HANDLE, class: i32) -> i32;
    }
    let status = unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), HIGH) };
    if status != 0 {
        eprintln!("the graphics card priority stays normal: status {status:#x}");
    }
}

/// Logs how long the session took to reach a startup phase, so the service
/// log shows where a slow or failed start stopped.
pub fn log_startup(started: &Instant, phase: &str) {
    eprintln!(
        "startup phase={phase} elapsed_ms={}",
        started.elapsed().as_millis()
    );
}

#[cfg(test)]
mod tests {
    use super::{ProbeSchedule, CAPTURE_PROBE_INTERVAL, CAPTURE_PROBE_INTERVAL_MAX};
    use std::time::{Duration, Instant};

    /// A schedule whose probe failed for the same reason until the wait
    /// reached CAPTURE_PROBE_INTERVAL_MAX, and the time of the last failure.
    fn backed_off() -> (ProbeSchedule, Instant) {
        let start = Instant::now();
        let mut schedule = ProbeSchedule::new(start, Duration::ZERO);
        for _ in 0..10 {
            schedule.failed(start, true);
        }
        (schedule, start)
    }

    #[test]
    fn the_checks_run_on_the_short_interval_while_the_probe_waits_longer() {
        let (mut schedule, failed_at) = backed_off();
        let probe_at = failed_at + CAPTURE_PROBE_INTERVAL_MAX;
        let mut now = failed_at + CAPTURE_PROBE_INTERVAL;
        while now < probe_at {
            assert!(
                schedule.check_due(now),
                "no check {:?} after the failure",
                now - failed_at
            );
            assert!(
                !schedule.checks_passed(now),
                "a probe before the wait ended"
            );
            now += CAPTURE_PROBE_INTERVAL;
        }
        assert!(schedule.check_due(probe_at));
        assert!(schedule.checks_passed(probe_at));
    }

    #[test]
    fn a_check_that_fails_during_the_wait_brings_the_probe_back_soon() {
        let (mut schedule, failed_at) = backed_off();
        let check_failed_at = failed_at + CAPTURE_PROBE_INTERVAL;
        assert!(schedule.check_due(check_failed_at));
        schedule.failed(check_failed_at, false);
        let next = check_failed_at + CAPTURE_PROBE_INTERVAL;
        assert!(schedule.check_due(next));
        assert!(schedule.checks_passed(next));
    }
}
