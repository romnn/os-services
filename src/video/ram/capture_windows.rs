//! Windows capture for a KVM: the desktop of `video::desktop`, the pointer
//! overlay, and the frames an idle desktop still needs.
//!
//! DXGI delivers nothing while the desktop does not change, so an idle
//! desktop sends its last frame again every `IDLE_REPEAT`.

use super::{cursor::CursorCompositor, dxgi::Desktop, FrameClock, FrameJob};
use crate::protocol::VideoSchedule;
use crate::session::worker::Worker;
use crate::video::{
    desktop::{Frame, Pass},
    display::Display,
    schedule::Schedule,
    Captured, Configured, FRAME_INTERVAL,
};
use std::{
    error::Error,
    time::{Duration, Instant},
};

/// A desktop without a fresh capture for this long is idle. The frame it
/// sends again for a keyframe request is marked as the answer to that
/// request, and the worker keys it.
const IDLE_DESKTOP: Duration = Duration::from_secs(1);

/// A picture as the encoders take it: NV12 in their layout.
pub type Image = [u8];
/// A picture on its way to an encoder.
pub type OwnedImage = Vec<u8>;

#[cfg(test)]
pub fn image(_size: (usize, usize), nv12: Vec<u8>) -> OwnedImage {
    nv12
}

/// A frame an idle desktop sends.
struct IdleFrame {
    nv12: Vec<u8>,
    /// The frame is the re-send that answers a keyframe request.
    resend: bool,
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

    /// The encoder changed: convert into its layout from the next frame on.
    /// `stream_reset` comes after it.
    pub fn set_configured(&mut self, configured: &Configured) {
        self.open_desktop().set_layout(configured.layout);
        self.frames.takes_idle = configured.takes_idle;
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
    pub fn try_dxgi(&mut self, display: &Display) -> bool {
        self.desktop
            .as_mut()
            .is_some_and(|desktop| desktop.try_dxgi(display))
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
    pub fn stream_reset(&mut self) -> Result<(), Box<dyn Error>> {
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
            .next(started + window.unwrap_or(FRAME_INTERVAL))
            .map_err(|err| format!("capture failed: {err}"))?;
        let frames = &mut self.frames;
        let (capture_us, capture_wait) = frames.clock.pass(started);
        let idle = FrameJob::idle(capture_us, capture_wait);
        match pass {
            Pass::Fresh {
                mut frame,
                shown_us,
                convert,
            } => {
                worker.submit(FrameJob {
                    shown_us: Some(shown_us),
                    nv12: Some(frames.fresh_frame(&mut frame, worker)?),
                    capture_wait: capture_wait.saturating_sub(convert),
                    convert,
                    fresh: true,
                    ..idle
                });
                Ok(Captured::Frame)
            }
            Pass::Changed => Ok(Captured::DisplayChanged),
            Pass::Unchanged(mut frame) => {
                frames.clock.check_first_frame(frame.is_some())?;
                let again = match &mut frame {
                    Some(frame) => frames.idle_frame(frame, worker)?,
                    None => None,
                };
                match again {
                    Some(IdleFrame { nv12, resend }) => worker.submit(FrameJob {
                        nv12: Some(nv12),
                        keyframe_resend: resend,
                        ..idle
                    }),
                    None => {
                        worker.note_idle();
                        if frames.takes_idle {
                            worker.submit(idle);
                        }
                    }
                }
                Ok(Captured::Idle)
            }
        }
    }
}

impl Frames {
    /// A new frame epoch: the pointer overlay has no frame to draw on, and a
    /// first frame is awaited again.
    fn restart(&mut self) {
        self.clock.restart();
        self.cursor.reset();
    }

    /// The fresh frame of the capture, with the pointer drawn, in a recycled
    /// buffer.
    fn fresh_frame(
        &mut self,
        frame: &mut Frame,
        worker: &Worker,
    ) -> Result<Vec<u8>, Box<dyn Error>> {
        let mut nv12 = worker.take_buffer();
        nv12.clear();
        frame
            .draw(&mut self.cursor, true, |picture| {
                nv12.extend_from_slice(picture)
            })?
            .ok_or("the pointer overlay did not accept a fresh frame")?;
        self.last_fresh_capture = Instant::now();
        self.keyframe_pending = false;
        self.clock.sent();
        Ok(nv12)
    }

    /// The frame an idle desktop sends, if any: the cached frame with the
    /// pointer redrawn after it moved, and a frame for each pending keyframe
    /// request and each due repeat.
    fn idle_frame(
        &mut self,
        frame: &mut Frame,
        worker: &Worker,
    ) -> Result<Option<IdleFrame>, Box<dyn Error>> {
        let repeat = self.clock.repeat_due();
        if repeat {
            // The repeat is a redraw of a pointer that did not move.
            self.cursor.invalidate();
        }
        // A keyframe request and a repeat get a frame also without a redraw:
        // the cached frame as it is, when Windows drew the pointer into it
        // or the redraw failed. A fresh frame whose pointer cannot be drawn
        // goes out without the pointer too.
        let owed = self.keyframe_pending || repeat;
        // A buffer leaves the worker's pool only for a frame that goes out.
        let copy = |picture: &[u8]| {
            let mut nv12 = worker.take_buffer();
            nv12.clear();
            nv12.extend_from_slice(picture);
            nv12
        };
        let nv12 = match frame.draw(&mut self.cursor, false, copy)? {
            Some(nv12) => nv12,
            None if owed => copy(frame.nv12()),
            None => return Ok(None),
        };
        let resend = self.keyframe_pending && self.last_fresh_capture.elapsed() >= IDLE_DESKTOP;
        self.keyframe_pending = false;
        self.clock.sent();
        Ok(Some(IdleFrame { nv12, resend }))
    }
}
