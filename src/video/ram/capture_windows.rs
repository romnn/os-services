//! Windows capture for a KVM: the desktop of `video::desktop`, the pointer
//! overlay, and the frames an idle desktop still needs.
//!
//! DXGI delivers nothing while the desktop does not change, so an idle
//! desktop sends its last frame again every `IDLE_REPEAT`.

use super::{cursor::CursorCompositor, dxgi::Desktop, FrameClock, FrameJob, FrameMailbox};
use crate::protocol::VideoSchedule;
use crate::session::worker::Worker;
pub use crate::video::desktop::Image;
use crate::video::{
    desktop::{Frame, Pass},
    display::Display,
    schedule::Schedule,
    Captured, Configured, FRAME_INTERVAL,
};
use std::{
    error::Error,
    io,
    sync::Arc,
    time::{Duration, Instant},
};

/// A desktop without a fresh capture for this long is idle. The frame it
/// sends again for a keyframe request is marked as the answer to that
/// request, and the worker keys it.
const IDLE_DESKTOP: Duration = Duration::from_secs(1);

pub type OwnedImage = Image;

impl FrameMailbox {
    /// Keep the picture while capture restores the pixels under the pointer.
    fn keep(&self, picture: &Image) -> Image {
        match picture {
            Image::Texture(texture) => Image::Texture(Arc::clone(texture)),
            Image::Memory(bytes) => {
                let mut copy = self.buffers.lock().unwrap().pop().unwrap_or_default();
                copy.clone_from(bytes);
                Image::Memory(copy)
            }
        }
    }
}

pub struct Source {
    /// None between one display and the next. DXGI allows one duplication of an
    /// output per process, so the old one goes before the new one opens.
    desktop: Option<Desktop>,
    frames: Frames,
    schedule: Schedule,
}

/// What the pictures of the desktop become for the worker.
struct Frames {
    /// `Configured::takes_idle`.
    takes_idle: bool,
    clock: FrameClock,
    cursor: CursorCompositor,
    /// A keyframe request waits for a frame to key.
    keyframe_pending: bool,
    last_fresh_capture: Instant,
}

impl Source {
    pub fn open(display: Display, configured: &Configured) -> Result<Self, Box<dyn Error>> {
        let frames = Frames {
            takes_idle: configured.takes_idle,
            clock: FrameClock::new(),
            cursor: CursorCompositor::new()?,
            keyframe_pending: false,
            last_fresh_capture: Instant::now(),
        };
        Ok(Self {
            desktop: Some(Desktop::open(&display, configured.layout)?),
            frames,
            schedule: Schedule::default(),
        })
    }

    /// Captures the display afresh, starting on GDI.
    pub fn reopen(
        &mut self,
        display: Display,
        configured: &Configured,
    ) -> Result<(), Box<dyn Error>> {
        self.close();
        self.frames.takes_idle = configured.takes_idle;
        self.frames.restart();
        self.desktop = Some(Desktop::open(&display, configured.layout)?);
        Ok(())
    }

    pub fn close(&mut self) {
        self.desktop = None;
    }

    fn open_desktop(&mut self) -> &mut Desktop {
        self.desktop.as_mut().expect("capture is open")
    }

    /// Whether to look at the display before the next pass, since DXGI is due
    /// for a try.
    pub fn dxgi_due(&self) -> bool {
        self.desktop
            .as_ref()
            .is_some_and(|desktop| desktop.dxgi_due(Instant::now()))
    }

    /// `Desktop::try_dxgi`.
    pub fn try_dxgi(&mut self, display: &Display, worker: &Worker) -> bool {
        let pool = worker.frames().pool.lock().unwrap().clone();
        self.desktop
            .as_mut()
            .is_some_and(|desktop| desktop.try_dxgi(display, pool))
    }

    pub fn keyframe_requested(&mut self) {
        self.frames.cursor.invalidate();
        self.frames.keyframe_pending = true;
    }

    /// The pipeline captures in this thread, so the schedule stays here.
    pub fn set_schedule(&mut self, schedule: VideoSchedule, _worker: &Worker) {
        self.schedule.set(schedule, Instant::now());
    }

    /// A new encoder stream needs a current frame even when DXGI reports no
    /// damage, so capture takes one full GDI frame and moves to a new DXGI
    /// capturer from there. A pending DXGI retry waits for that frame too:
    /// the move to DXGI after it is the retry.
    pub fn stream_reset(&mut self, configured: &Configured) -> Result<(), Box<dyn Error>> {
        self.open_desktop().set_layout(configured.layout);
        self.frames.takes_idle = configured.takes_idle;
        self.frames.restart();
        self.open_desktop()
            .restart()
            .map_err(|err| format!("GDI capture would not start for the new stream: {err}"))?;
        Ok(())
    }

    /// One capture pass; it waits for the schedule, or the capturer blocks
    /// for up to one frame interval.
    pub fn next(&mut self, worker: &Worker) -> Result<Captured, Box<dyn Error>> {
        let window = self.schedule.wait();
        let desktop = self.desktop.as_mut().expect("capture is open");
        if window.is_some() {
            desktop.frame_due();
        }
        let started = Instant::now();
        let pass = desktop
            .next(started + window.unwrap_or(FRAME_INTERVAL), true)
            .map_err(|err| format!("capture failed: {err}"))?;
        let frames = &mut self.frames;
        let (capture_us, capture_wait) = frames.clock.pass(started);
        let mut job = FrameJob::idle(capture_us, capture_wait);
        let mailbox = worker.frames();
        let captured = match pass {
            Pass::Fresh {
                mut frame,
                shown_us,
                convert,
            } => {
                let nv12 = frame
                    .draw(&mut frames.cursor, true, |picture| mailbox.keep(picture))?
                    .ok_or("the pointer overlay did not accept a fresh frame")?;
                job.nv12 = Some(nv12);
                job.shown_us = Some(shown_us);
                job.capture_wait = capture_wait.saturating_sub(convert);
                job.convert = convert;
                job.fresh = true;
                frames.last_fresh_capture = Instant::now();
                Captured::Frame
            }
            Pass::Changed => return Ok(Captured::DisplayChanged),
            Pass::Unchanged(mut frame) => {
                frames.clock.check_first_frame(frame.is_some())?;
                job.nv12 = match &mut frame {
                    Some(frame) => frames.idle_frame(frame, mailbox)?,
                    None => None,
                };
                if job.nv12.is_none() {
                    worker.note_idle();
                    if frames.takes_idle {
                        worker.submit(job);
                    }
                    return Ok(Captured::Idle);
                }
                job.keyframe_resend =
                    frames.keyframe_pending && frames.last_fresh_capture.elapsed() >= IDLE_DESKTOP;
                Captured::Idle
            }
        };
        worker.submit(job);
        frames.keyframe_pending = false;
        frames.clock.sent();
        Ok(captured)
    }
}

impl Frames {
    /// A new frame epoch: the pointer overlay has no frame to draw on, and a
    /// first frame is awaited again.
    fn restart(&mut self) {
        self.clock.restart();
        self.cursor.reset();
    }

    /// A keyframe request or a repeat needs a picture even when Windows
    /// already drew the pointer or the redraw failed.
    fn idle_frame(
        &mut self,
        frame: &mut Frame,
        mailbox: &FrameMailbox,
    ) -> io::Result<Option<Image>> {
        let repeat = self.clock.repeat_due();
        if repeat {
            self.cursor.invalidate();
        }
        let drawn = frame.draw(&mut self.cursor, false, |picture| mailbox.keep(picture))?;
        Ok(match drawn {
            None if self.keyframe_pending || repeat => Some(mailbox.keep(frame.nv12())),
            _ => drawn,
        })
    }
}
