//! The video service while it is registered: places the KVM display, keeps
//! the encoder configured for it, and follows the KVM's video.config until
//! the session ends or video fails.

use super::{
    display::{self, describe, Display, DisplaySelector},
    message::Reach,
    Captured, Configured, EncoderRequest, Source, FPS,
};
use crate::protocol::{ControlRecord, VideoConfig, VideoSchedule};
use crate::session::{control::ControlLink, log_startup, worker::Worker};
use std::{
    error::Error,
    thread,
    time::{Duration, Instant},
};

/// How long the KVM display has to appear after a re-plug.
const DISPLAY_TIMEOUT: Duration = Duration::from_secs(10);
const DISPLAY_POLL: Duration = Duration::from_millis(250);
/// How long after an apply of the KVM the sender keeps the KVM display at
/// the applied size. A desktop takes a presented display in at its own
/// pace: it can list the display of before, or the new display at the mode
/// of the one before, for a moment.
const MODE_SET_WINDOW: Duration = Duration::from_secs(10);
/// How often the display's mode is compared with the capture.
const MODE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// How long capture waits for the desktop to give a presented KVM display
/// the size it adopts by itself, and how often it looks.
const MODE_ADOPT_TIMEOUT: Duration = Duration::from_secs(2);
const MODE_ADOPT_POLL: Duration = Duration::from_millis(50);

/// Streams the registered video service until the session ends (Ok) or
/// video fails (Err). The caller asks the worker whether the failure was the
/// wire's.
pub fn stream_video(
    startup: &Instant,
    device: &str,
    selector: &mut DisplaySelector,
    config: VideoConfig,
    worker: &Worker,
    link: &mut ControlLink,
) -> Result<(), Box<dyn Error>> {
    let Some(config) = wait_for_video_enabled(config, worker, link)? else {
        return Ok(());
    };
    let sets_mode = link.sets_display_mode();
    let mut mode_due = mode_window(sets_mode);
    let Some(display) = place_display(selector, config, &mut mode_due, true, worker, link)? else {
        return Ok(());
    };
    let shown = Shown::by(&display);
    let (width, height) = capture_size(shown.size);
    log_startup(startup, "display_ready");
    let request = request(selector, (width, height), shown, config);
    let configured = worker.configure(request, link)?;
    log_startup(startup, "encoder_ready");
    let source = Source::open(display, &configured)?;
    link.capture_stop.failed = false;
    log_startup(startup, "capturer_ready");
    eprintln!(
        "usb={device} display={width}x{height} encoder={} bitrate={}kbit/s native_fps={}",
        configured.encoder, configured.bitrate, configured.native_fps
    );
    VideoStream {
        worker,
        link,
        selector,
        config,
        shown,
        width,
        height,
        source,
        next_mode_check: Instant::now() + MODE_CHECK_INTERVAL,
        reconfigure: false,
        sets_mode,
        mode_due,
        presented: false,
    }
    .run()
}

fn request(
    selector: &DisplaySelector,
    (width, height): (usize, usize),
    shown: Shown,
    config: VideoConfig,
) -> EncoderRequest {
    EncoderRequest {
        display: selector.selected_name().to_owned(),
        width,
        height,
        native_fps: shown.fps,
        #[cfg(not(target_os = "linux"))]
        reach: shown.reach,
        config,
    }
}

/// What a display shows. A stream that was set up for something else is set up
/// again.
#[derive(Clone, Copy, PartialEq)]
struct Shown {
    /// The size of the mode, which may be larger than the encoded picture.
    size: (usize, usize),
    /// The frame rate of the stream without a limit.
    fps: u64,
    reach: Reach,
}

impl Shown {
    fn by(display: &Display) -> Self {
        Self {
            size: (display.width(), display.height()),
            fps: display.shown_fps(FPS),
            reach: display.reach(),
        }
    }
}

/// The size of the stream. The encoders take even ones only, so the last row or
/// column of an odd display, as a virtual machine can have, is left out.
pub(crate) fn capture_size(size: (usize, usize)) -> (usize, usize) {
    #[cfg(target_os = "macos")]
    let size = super::fit_advertised(size);
    let (width, height) = size;
    (width & !1, height & !1)
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::capture_size;

    #[test]
    fn retina_capture_fits_the_advertised_height() {
        assert_eq!(capture_size((3456, 2234)), (3340, 2160));
    }

    #[test]
    fn ultrawide_capture_fits_the_advertised_width() {
        assert_eq!(capture_size((5120, 1440)), (3840, 1080));
    }

    #[test]
    fn capture_inside_the_advertised_limits_keeps_its_size() {
        assert_eq!(capture_size((1920, 1080)), (1920, 1080));
        assert_eq!(capture_size((3840, 2160)), (3840, 2160));
    }
}

struct VideoStream<'a, 'c> {
    worker: &'a Worker,
    link: &'a mut ControlLink<'c>,
    selector: &'a mut DisplaySelector,
    config: VideoConfig,
    shown: Shown,
    width: usize,
    height: usize,
    source: Source,
    next_mode_check: Instant,
    /// The display is placed again before the next frame.
    reconfigure: bool,
    /// The sender told the KVM that it sets the mode of the KVM display.
    sets_mode: bool,
    /// Until when the sender sets the display's mode: the KVM applied its
    /// settings less than MODE_SET_WINDOW ago. None otherwise, so a mode
    /// the user picks stays.
    mode_due: Option<Instant>,
    /// The KVM presents the display again (video enabled again, or a new
    /// resolution or layout): the next placement waits for the mode that
    /// the desktop adopts for it.
    presented: bool,
}

impl VideoStream<'_, '_> {
    fn run(mut self) -> Result<(), Box<dyn Error>> {
        loop {
            if self.link.shutdown_requested() {
                return Ok(());
            }
            if let Some(failure) = self.worker.failure() {
                return Err(failure.into());
            }
            if let Some(fault) = self.worker.take_fault() {
                return Err(fault.into());
            }
            self.reconfigure |= self.selector.update_requested(self.link.capture_display());
            #[cfg(windows)]
            let dxgi_due = self.source.dxgi_due();
            #[cfg(not(windows))]
            let dxgi_due = false;
            if (self.reconfigure || dxgi_due || Instant::now() >= self.next_mode_check)
                && !self.follow_display()?
            {
                return Ok(());
            }
            match self.source.next(self.worker)? {
                Captured::DisplayChanged => {
                    self.reconfigure = true;
                    continue;
                }
                Captured::Frame | Captured::Idle => {}
            }
            let record = self.link.next(self.worker, Duration::ZERO)?;
            if !self.handle(record)? {
                return Ok(());
            }
        }
    }

    /// Once a second, and at once when asked: the display changes its size or
    /// refresh rate when the KVM swaps its EDID or the user picks a mode, and
    /// capture follows. On Windows, also when DXGI is due for a try, which it
    /// gets only for the display that is captured.
    /// The layout is applied again to a display that comes back after an
    /// EDID swap. False when the session is stopping.
    fn follow_display(&mut self) -> Result<bool, Box<dyn Error>> {
        let now = Instant::now();
        if self.reconfigure || now >= self.next_mode_check {
            self.next_mode_check = now + MODE_CHECK_INTERVAL;
            // A mode set here changes the display's size, which the check below
            // sees.
            set_due_mode(&mut self.mode_due, self.config);
        }
        let display = self.selector.selected_display()?;
        let reconfigure = std::mem::take(&mut self.reconfigure);
        let same = !reconfigure && display.as_ref().map(Shown::by) == Some(self.shown);
        // A display that moved looks the same to the encoder.
        #[cfg(windows)]
        let same =
            same && display.is_some_and(|display| self.source.try_dxgi(&display, self.worker));
        if same {
            return Ok(true);
        }
        let Some(display) = place_display(
            self.selector,
            self.config,
            &mut self.mode_due,
            std::mem::take(&mut self.presented),
            self.worker,
            self.link,
        )?
        else {
            return Ok(false);
        };
        self.shown = Shown::by(&display);
        (self.width, self.height) = capture_size(self.shown.size);
        self.source.close();
        let configured = self.configure_encoder()?;
        self.source.reopen(display, &configured)?;
        self.link.capture_stop.failed = false;
        eprintln!(
            "capture display reconfigured: {}x{} encoder={} bitrate={}kbit/s native_fps={}",
            self.width, self.height, configured.encoder, configured.bitrate, configured.native_fps
        );
        Ok(true)
    }

    /// Creates the encoder for the current size; the capture converts into
    /// the layout it reports.
    fn configure_encoder(&mut self) -> Result<Configured, Box<dyn Error>> {
        let size = (self.width, self.height);
        let request = request(self.selector, size, self.shown, self.config);
        self.worker.configure(request, self.link)
    }

    /// Acts on a record for the video service. False when the session is
    /// stopping.
    fn handle(&mut self, record: Option<ControlRecord>) -> Result<bool, Box<dyn Error>> {
        match record {
            Some(ControlRecord::KeyframeRequest) => {
                self.worker.request_keyframe();
                self.source.keyframe_requested();
            }
            Some(ControlRecord::VideoSchedule(schedule)) => {
                self.source.set_schedule(schedule, self.worker);
            }
            Some(ControlRecord::Config(config)) if !config.video_enabled => {
                self.source
                    .set_schedule(VideoSchedule::default(), self.worker);
                #[cfg(target_os = "macos")]
                {
                    self.link.capture_stop.pending = Some(self.source.pause());
                }
                #[cfg(not(target_os = "macos"))]
                self.source.close();
                let Some(config) = wait_for_video_enabled(config, self.worker, self.link)? else {
                    return Ok(false);
                };
                self.config = config;
                // The display may have changed while capture was off.
                // Reopen it on the next pass, after its mode settles.
                self.reconfigure = true;
                self.mode_due = mode_window(self.sets_mode);
                self.presented = true;
            }
            Some(ControlRecord::Config(config)) => self.apply_config(config)?,
            _ => {}
        }
        Ok(true)
    }

    /// A new resolution or layout arrives around the time the KVM re-plugs
    /// the display with that timing preferred; the next pass places the
    /// display and sets its mode once it is the one with that timing. A
    /// codec change replaces the encoder. The pipeline decides whether it
    /// can apply a quality change in place.
    fn apply_config(&mut self, config: VideoConfig) -> Result<(), Box<dyn Error>> {
        let current = std::mem::replace(&mut self.config, config);
        if (config.width, config.height, config.layout)
            != (current.width, current.height, current.layout)
        {
            self.reconfigure = true;
            self.mode_due = mode_window(self.sets_mode);
            self.presented = true;
            return Ok(());
        }
        let replacement = if config.codec != current.codec {
            Some(self.configure_encoder()?)
        } else if config != current {
            self.worker.apply_quality(config, self.link)?
        } else {
            None
        };
        if let Some(configured) = replacement {
            self.source.stream_reset(&configured)?;
        }
        Ok(())
    }
}

/// The worker drops the encoder and the Linux capture before it reports
/// video disabled. The KVM can then remove the display or keep it connected
/// between viewers. Pings and the other services continue while we wait.
pub(crate) fn wait_for_video_enabled(
    requested: VideoConfig,
    worker: &Worker,
    link: &mut ControlLink,
) -> Result<Option<VideoConfig>, Box<dyn Error>> {
    let mut config = requested;
    let confirmed = if link.capture_stop.pending.is_some() {
        // Clear the encoder, cached picture and pending snapshots before
        // serving requests during the native stop. Only the status waits.
        worker.stop_capture(None, false, link)?;
        let Some(stopped) = link.wait_for_capture_stop(worker) else {
            return Ok(None);
        };
        if let Some(next) = link.config_after_stop() {
            // A reconnect may already have sent a newer configuration.
            // Report the requested stop before resuming the stream.
            if stopped && !config.video_enabled && next.video_enabled {
                worker.stop_capture(Some(config), false, link)?;
            }
            config = next;
        }
        stopped
    } else {
        !link.capture_stop.failed
    };
    if !config.video_enabled {
        eprintln!("the KVM has video off; waiting for it to turn video on");
    }
    while !config.video_enabled {
        if confirmed {
            worker.stop_capture(Some(config), false, link)?;
        }
        let next = link.serve_until(worker, |record| {
            Ok(match record {
                Some(ControlRecord::Config(next)) => Some(next),
                _ => None,
            })
        })?;
        let Some(next) = next else {
            return Ok(None);
        };
        config = next;
    }
    // The next viewer may already have turned video back on while the
    // previous capture was stopping.
    #[cfg(not(target_os = "linux"))]
    if !requested.video_enabled {
        super::ram::forget_failures();
    }
    Ok(Some(config))
}

/// Waits for the display to capture, sets the mode of the KVM display when
/// that is due, places the KVM display relative to any other, and waits
/// again: both can change the size the desktop gives the display, so capture
/// binds only to the display as it is afterwards. A display that the KVM has just presented
/// (`presented`) is also given the time to take the mode that the desktop
/// adopts for it. A desktop that refuses the mode or the placement is
/// streamed as it is.
fn place_display(
    selector: &mut DisplaySelector,
    config: VideoConfig,
    mode_due: &mut Option<Instant>,
    presented: bool,
    worker: &Worker,
    link: &mut ControlLink,
) -> Result<Option<Display>, Box<dyn Error>> {
    if wait_for_display(selector, worker, link)?.is_none() {
        return Ok(None);
    }
    set_due_mode(mode_due, config);
    if let Err(error) = display::apply_layout(config) {
        eprintln!("requested display layout not applied: {error}");
    }
    let Some(display) = wait_for_display(selector, worker, link)? else {
        return Ok(None);
    };
    if !presented {
        return Ok(Some(display));
    }
    wait_for_adopted_mode(display, config, selector, worker, link)
}

/// Waits, up to MODE_ADOPT_TIMEOUT, until the display has the size that the
/// desktop gives it by itself (display::adopted_size). Capture that opened
/// at the size of before would be rebuilt when the mode arrives, and the
/// KVM would get a new stream for each. A display that goes offline in the
/// meantime is waited for; one still offline at the end is selected again
/// as wait_for_display does.
fn wait_for_adopted_mode(
    display: Display,
    config: VideoConfig,
    selector: &mut DisplaySelector,
    worker: &Worker,
    link: &mut ControlLink,
) -> Result<Option<Display>, Box<dyn Error>> {
    let name = display.name();
    let Some(size) = display::adopted_size(&name, config) else {
        return Ok(Some(display));
    };
    let started = Instant::now();
    let mut current = Some(display);
    loop {
        if let Some(display) = current.take_if(|d| (d.width(), d.height()) == size) {
            eprintln!(
                "capture display {name} has {}x{} after {} ms",
                size.0,
                size.1,
                started.elapsed().as_millis()
            );
            return Ok(Some(display));
        }
        if started.elapsed() >= MODE_ADOPT_TIMEOUT {
            let Some(display) = current else {
                return wait_for_display(selector, worker, link);
            };
            eprintln!(
                "capture display {name} kept {}x{}; the desktop did not adopt {}x{}",
                display.width(),
                display.height(),
                size.0,
                size.1
            );
            return Ok(Some(display));
        }
        if link.shutdown_requested() {
            return Ok(None);
        }
        link.serve(worker)?;
        thread::sleep(MODE_ADOPT_POLL);
        current = display::find_online(&name)?;
    }
}

/// The time until which the mode is set after an apply of the KVM, for a
/// sender that told the KVM that it sets the mode.
fn mode_window(sets_mode: bool) -> Option<Instant> {
    sets_mode.then(|| Instant::now() + MODE_SET_WINDOW)
}

/// Sets the mode of the KVM display to the size in `config` until the time
/// in `mode_due`: the stream asks at each placement and once a second. A
/// desktop can refuse a mode while it takes the display in, so a refusal is
/// logged and the next pass asks again; after the time the display keeps
/// the mode it has.
fn set_due_mode(mode_due: &mut Option<Instant>, config: VideoConfig) {
    if mode_due.is_none_or(|deadline| Instant::now() >= deadline) {
        *mode_due = None;
    } else if let Err(error) = display::apply_mode(config) {
        eprintln!("requested display mode not set: {error}");
    }
}

/// Serves the session, keeping records for the streaming loop, until the
/// KVM display can be selected; fails after DISPLAY_TIMEOUT.
fn wait_for_display(
    selector: &mut DisplaySelector,
    worker: &Worker,
    link: &mut ControlLink,
) -> Result<Option<Display>, Box<dyn Error>> {
    let deadline = Instant::now() + DISPLAY_TIMEOUT;
    let mut seen = String::new();
    while Instant::now() < deadline {
        if link.shutdown_requested() {
            return Ok(None);
        }
        if let Some(failure) = worker.failure() {
            return Err(failure.into());
        }
        selector.update_requested(link.capture_display());
        let displays = Display::all()?;
        seen = describe(&displays);
        if let Some(display) = selector.select(displays)? {
            selector.log_selection(seen);
            return Ok(Some(display));
        }
        link.serve(worker)?;
        thread::sleep(DISPLAY_POLL);
    }
    Err(format!("KVM display not found; detected: {seen}").into())
}
