//! The thread that captures and encodes the screen for a viewer. It owns the
//! capture and its encoder; the network thread tells it what the network
//! takes.

use crate::protocol::VideoCodec;
use crate::video::display::{CaptureTarget, Display};
use crate::video::kms::{Capture, KmsFailure, Pull, GOP_FRAMES};
use mio::Waker;
use std::{
    error::Error,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

/// The pictures of a second. The capture takes no more than the display
/// shows.
const FPS: i32 = 60;
/// How long to wait before a display that changed is captured again.
const REOPEN_DELAY: Duration = Duration::from_millis(100);

/// What the thread hands to the network.
pub enum Output {
    /// The size of the pictures that follow.
    Size { width: usize, height: usize },
    /// One encoded picture.
    Picture {
        codec: VideoCodec,
        data: Vec<u8>,
        captured_us: u64,
    },
}

/// What the network asks of the thread.
struct Orders {
    stop: AtomicBool,
    /// Capture nothing: the pictures before are still on their way out.
    hold: AtomicBool,
    keyframe: AtomicBool,
    kbps: AtomicU32,
}

/// The running thread; dropping it ends the capture.
pub struct Video {
    orders: Arc<Orders>,
    output: mpsc::Receiver<Output>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Video {
    /// Starts to encode at `kbps` with the first of `codecs` that the GPU
    /// has an encoder for. `waker` announces each output.
    pub fn start(codecs: Vec<VideoCodec>, kbps: u32, waker: Arc<Waker>) -> Self {
        let orders = Arc::new(Orders {
            stop: AtomicBool::new(false),
            hold: AtomicBool::new(false),
            keyframe: AtomicBool::new(false),
            kbps: AtomicU32::new(kbps),
        });
        // One picture waits at most: with more, the oldest would be late.
        let (sender, output) = mpsc::sync_channel(1);
        let worker = Worker {
            orders: orders.clone(),
            output: sender,
            waker,
        };
        let thread = thread::spawn(move || {
            if let Err(error) = worker.run(&codecs) {
                eprintln!("direct: video ended: {error}");
            }
        });
        Self {
            orders,
            output,
            thread: Some(thread),
        }
    }

    /// The next output, if there is one; an error once the thread has ended.
    pub fn next(&self) -> Result<Option<Output>, Box<dyn Error>> {
        match self.output.try_recv() {
            Ok(output) => Ok(Some(output)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err("the capture ended".into()),
        }
    }

    pub fn request_keyframe(&self) {
        self.orders.keyframe.store(true, Ordering::Relaxed);
    }

    pub fn set_kbps(&self, kbps: u32) {
        self.orders.kbps.store(kbps, Ordering::Relaxed);
    }

    /// Skips every picture until it is called with false.
    pub fn hold(&self, hold: bool) {
        let held = self.orders.hold.swap(hold, Ordering::Relaxed);
        if held && !hold {
            self.wake();
        }
    }

    fn wake(&self) {
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        self.orders.stop.store(true, Ordering::Relaxed);
        self.wake();
        // The thread can wait for room for an output.
        while self.output.recv().is_ok() {}
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Worker {
    orders: Arc<Orders>,
    output: mpsc::SyncSender<Output>,
    waker: Arc<Waker>,
}

impl Worker {
    fn run(&self, codecs: &[VideoCodec]) -> Result<(), Box<dyn Error>> {
        let display = display()?;
        let target = display.target();
        while !self.stopped() {
            let (codec, capture) = self
                .open(target, codecs)
                .map_err(|failure| failure.to_string())?;
            let (width, height) = capture.size();
            eprintln!(
                "direct: capturing {} at {width}x{height} with {}",
                display.name(),
                capture.encoder_name(),
            );
            let sent = self.stream(codec, capture);
            // A display that changed is captured again, but not one that
            // gave no picture at all.
            if sent == 0 && !self.stopped() {
                return Err(format!("no picture from {}", display.name()).into());
            }
            thread::sleep(REOPEN_DELAY);
        }
        Ok(())
    }

    fn open(
        &self,
        target: &CaptureTarget,
        codecs: &[VideoCodec],
    ) -> Result<(VideoCodec, Box<dyn Capture>), KmsFailure> {
        let mut failure = KmsFailure::EncoderUnavailable;
        for &codec in codecs {
            match target.open(codec, FPS, self.kbps(), GOP_FRAMES) {
                Ok(capture) => return Ok((codec, capture)),
                Err(error) => failure = error,
            }
            // Only this one says anything about the codec.
            if failure != KmsFailure::EncoderUnavailable {
                break;
            }
        }
        Err(failure)
    }

    /// Encodes until the capture ends; returns how many pictures went out.
    fn stream(&self, codec: VideoCodec, mut capture: Box<dyn Capture>) -> usize {
        let (width, height) = capture.size();
        self.send(Output::Size { width, height });
        let mut kbps = self.kbps();
        let mut sent = 0;
        while !self.stopped() {
            if self.orders.hold.load(Ordering::Relaxed) {
                thread::park();
                continue;
            }
            let wanted = self.kbps();
            if wanted != kbps {
                if !capture.set_rate(FPS, wanted) {
                    break;
                }
                kbps = wanted;
            }
            let keyframe = self.orders.keyframe.swap(false, Ordering::Relaxed);
            let pull = capture.next(keyframe, &mut |data, _, captured_us| {
                sent += 1;
                self.send(Output::Picture {
                    codec,
                    data: data.to_vec(),
                    captured_us,
                });
            });
            if !matches!(pull, Pull::Encoded | Pull::Idle) {
                eprintln!("direct: the capture ended: {pull:?}");
                break;
            }
        }
        sent
    }

    fn kbps(&self) -> i32 {
        self.orders.kbps.load(Ordering::Relaxed) as i32
    }

    fn stopped(&self) -> bool {
        self.orders.stop.load(Ordering::Relaxed)
    }

    /// Waits for room. The receiver outlives this thread, so neither call
    /// has an error to act on.
    fn send(&self, output: Output) {
        let _ = self.output.send(output);
        let _ = self.waker.wake();
    }
}

/// The display to show: the primary one, or else the first with a picture.
fn display() -> Result<Display, Box<dyn Error>> {
    let displays = Display::all()?;
    let online = displays.into_iter().filter(Display::is_online);
    let display = online.max_by_key(Display::is_primary);
    Ok(display.ok_or("no display shows a picture")?)
}
