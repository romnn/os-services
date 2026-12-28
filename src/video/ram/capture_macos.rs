//! macOS capture: a ScreenCaptureKit stream that delivers NV12 with the
//! pointer drawn in, which the worker encodes where it is.

use super::{FrameClock, FrameJob};
use crate::macos::screen_capture::{Frame, Next, ScreenCapture};
use crate::protocol::VideoSchedule;
use crate::session::worker::Worker;
use crate::video::{
    clock::now_us, display::Display, schedule::Schedule, Captured, Configured, FPS, FRAME_INTERVAL,
};
use std::{
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
};

/// A picture as the encoders take it.
pub type Image = Frame;
/// A picture on its way to an encoder.
pub type OwnedImage = Arc<Frame>;

#[cfg(test)]
pub fn image(size: (usize, usize), nv12: Vec<u8>) -> OwnedImage {
    Arc::new(Frame::new(size, Some(&nv12)).expect("a buffer for the picture"))
}

/// Which frame goes to the worker.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sent {
    /// A new capture.
    Fresh,
    /// The newest frame again. The worker keys it for an encoder that waits
    /// for a frame; the repeat of an idle desktop is not keyed.
    Again { keyed: bool },
}

pub struct Source {
    /// None between one display and the next.
    capture: Option<ScreenCapture>,
    /// `Configured::takes_idle`.
    takes_idle: bool,
    clock: FrameClock,
    /// The newest frame. ScreenCaptureKit delivers nothing while the screen
    /// does not change, so an idle desktop sends this frame again: for an
    /// encoder that waits for one, and every `IDLE_REPEAT`.
    last: Option<Arc<Frame>>,
    /// The encoder waits for a frame: the first one after a restart, or the
    /// answer to a keyframe request. An idle desktop sends `last`.
    owed: bool,
    /// A frame went to the encoder since the last restart.
    sent: bool,
    schedule: Schedule,
}

impl Source {
    pub fn open(display: Display, configured: &Configured) -> Result<Self, Box<dyn Error>> {
        let mut source = Self {
            capture: None,
            takes_idle: configured.takes_idle,
            clock: FrameClock::new(),
            last: None,
            owed: false,
            sent: false,
            schedule: Schedule::default(),
        };
        source.reopen(display, configured)?;
        Ok(source)
    }

    /// Captures the display afresh: one that came back after an EDID swap,
    /// or the same one for a new encoder.
    pub fn reopen(
        &mut self,
        display: Display,
        configured: &Configured,
    ) -> Result<(), Box<dyn Error>> {
        self.close();
        self.set_configured(configured);
        self.capture = Some(ScreenCapture::start(
            display.id(),
            configured.layout.width,
            configured.layout.height,
            FPS,
            true,
        )?);
        Ok(())
    }

    /// Ends the stream and releases the last captured frame.
    pub fn close(&mut self) {
        self.capture = None;
        self.last = None;
    }

    /// ScreenCaptureKit can take seconds to stop. Let the session keep
    /// serving the other services while the native completion is pending.
    pub fn pause(&mut self) -> std::sync::mpsc::Receiver<bool> {
        self.last = None;
        self.capture.take().expect("capture is open").stop()
    }

    /// The encoder changed.
    pub fn set_configured(&mut self, configured: &Configured) {
        self.takes_idle = configured.takes_idle;
        self.restart();
    }

    fn restart(&mut self) {
        self.clock.restart();
        self.sent = false;
        self.owed = true;
    }

    /// One capture pass; the stream waits for the schedule, or up to one
    /// frame interval for a frame.
    pub fn next(&mut self, worker: &Worker) -> Result<Captured, Box<dyn Error>> {
        let capture = self.capture.as_mut().expect("capture is open");
        let window = self.schedule.wait().unwrap_or(FRAME_INTERVAL);
        let started = Instant::now();
        let frame = capture.next(window);
        let (capture_us, capture_wait) = self.clock.pass(started);
        match frame {
            Next::Frame(frame) => {
                let shown_us = frame.shown_us;
                self.last = Some(Arc::new(frame));
                self.submit(worker, Sent::Fresh, shown_us, capture_us, capture_wait);
                Ok(Captured::Frame)
            }
            Next::Idle => {
                if self.last.is_some() && (self.owed || self.clock.repeat_due()) {
                    let again = Sent::Again { keyed: self.owed };
                    // The display shows the last one still.
                    let shown_us = Some(now_us());
                    self.submit(worker, again, shown_us, capture_us, capture_wait);
                } else {
                    self.clock.check_first_frame(self.sent)?;
                    worker.note_idle();
                    if self.takes_idle {
                        worker.submit(FrameJob::idle(capture_us, capture_wait));
                    }
                }
                Ok(Captured::Idle)
            }
            Next::Resized => Ok(Captured::DisplayChanged),
            Next::Stopped(reason) => {
                eprintln!("screen capture stopped: {reason}");
                Ok(Captured::DisplayChanged)
            }
        }
    }

    /// Hands the newest frame to the worker.
    fn submit(
        &mut self,
        worker: &Worker,
        sent: Sent,
        shown_us: Option<u64>,
        capture_us: u64,
        capture_wait: Duration,
    ) {
        self.sent = true;
        self.owed = false;
        self.clock.sent();
        worker.submit(FrameJob {
            nv12: self.last.clone(),
            capture_us,
            shown_us,
            capture_wait,
            convert: Duration::ZERO,
            fresh: sent == Sent::Fresh,
            keyframe_resend: sent == Sent::Again { keyed: true },
        });
    }

    pub fn keyframe_requested(&mut self) {
        self.owed = true;
    }

    /// The pipeline captures in this thread, so the schedule stays here.
    pub fn set_schedule(&mut self, schedule: VideoSchedule, _worker: &Worker) {
        self.schedule.set(schedule, Instant::now());
    }

    /// A new encoder stream needs a current frame even on an idle desktop.
    pub fn stream_reset(&mut self) -> Result<(), Box<dyn Error>> {
        self.owed = true;
        Ok(())
    }
}
