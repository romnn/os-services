//! The thread that captures and encodes the screen, for one viewer after the
//! other. It owns the capture and its encoder, whose setup can take seconds,
//! so the network thread never waits for it. A picture is taken only when
//! the network orders it.

use crate::protocol::VideoCodec;
use crate::video::display::{CaptureTarget, Display};
use crate::video::kms::{Capture, KmsFailure, Pull, GOP_FRAMES};
use crate::video::FIRST_FRAME_TIMEOUT;
use mio::Waker;
use std::{
    error::Error,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// The pictures of a second. The capture takes no more than the display
/// shows.
const FPS: i32 = 60;
/// How long to wait before a display that changed is captured again.
const REOPEN_DELAY: Duration = Duration::from_millis(100);

/// The network's order for the next picture.
#[derive(Clone, Copy)]
pub struct Order {
    pub kbps: i32,
    pub keyframe: bool,
}

/// What the thread hands to the network.
pub enum Output {
    /// The capture opened: what the pictures that follow are.
    Opened {
        codec: VideoCodec,
        width: usize,
        height: usize,
    },
    Picture(Picture),
}

/// One encoded picture.
pub struct Picture {
    pub data: Vec<u8>,
    pub captured_us: u64,
}

/// The network's end of a viewer's video. The capture ends once it is
/// dropped.
pub struct Video {
    orders: mpsc::Sender<Order>,
    output: mpsc::Receiver<Output>,
    /// Whether the last order still waits for its picture.
    pub ordered: bool,
}

/// The thread's end of a viewer's video.
pub struct Stream {
    /// What the viewer can decode, the better codec first.
    codecs: Vec<VideoCodec>,
    orders: mpsc::Receiver<Order>,
    output: mpsc::Sender<Output>,
}

impl Video {
    /// A viewer's video in one of `codecs`, and the stream that the thread
    /// has to serve for it.
    pub fn new(codecs: Vec<VideoCodec>) -> (Self, Stream) {
        let (orders, ordered) = mpsc::channel();
        let (sender, output) = mpsc::channel();
        let video = Self {
            orders,
            output,
            ordered: false,
        };
        let stream = Stream {
            codecs,
            orders: ordered,
            output: sender,
        };
        (video, stream)
    }

    pub fn order(&mut self, order: Order) {
        // `next` tells when the thread has given up the stream.
        let _ = self.orders.send(order);
        self.ordered = true;
    }

    /// The next output, if there is one; an error once the capture ended.
    pub fn next(&mut self) -> Result<Option<Output>, Box<dyn Error>> {
        match self.output.try_recv() {
            Ok(output) => {
                self.ordered &= !matches!(output, Output::Picture(_));
                Ok(Some(output))
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err("the capture ended".into()),
        }
    }
}

/// Serves the streams one after the other. `waker` tells the network of
/// each picture, and of the end of a stream.
pub fn run(streams: mpsc::Receiver<Stream>, waker: &Waker) {
    for stream in streams {
        if let Err(error) = stream.serve(waker) {
            eprintln!("direct: video ended: {error}");
        }
        drop(stream);
        let _ = waker.wake();
    }
}

impl Stream {
    /// Captures the display until the viewer is gone.
    fn serve(&self, waker: &Waker) -> Result<(), Box<dyn Error>> {
        let Ok(mut order) = self.orders.recv() else {
            return Ok(());
        };
        let display = display()?;
        loop {
            let (codec, mut capture) = self
                .open(display.target(), order.kbps)
                .map_err(|failure| failure.to_string())?;
            let (width, height) = capture.size();
            eprintln!(
                "direct: capturing {} at {width}x{height} with {}",
                display.name(),
                capture.encoder_name(),
            );
            let opened = Output::Opened {
                codec,
                width,
                height,
            };
            if self.output.send(opened).is_err() {
                return Ok(());
            }
            let filled = self.fill(&mut order, capture.as_mut(), waker);
            // A display that changed is captured again, but not one that
            // gave no picture at all.
            match filled {
                Filled::ViewerLeft => return Ok(()),
                Filled::CaptureEnded { pictures: 0 } => {
                    return Err(format!("no picture from {}", display.name()).into())
                }
                Filled::CaptureEnded { .. } => thread::sleep(REOPEN_DELAY),
            }
        }
    }

    /// Opens the display with the first codec that the GPU has an encoder
    /// for.
    fn open(
        &self,
        target: &CaptureTarget,
        kbps: i32,
    ) -> Result<(VideoCodec, Box<dyn Capture>), KmsFailure> {
        let mut failure = KmsFailure::EncoderUnavailable;
        for &codec in &self.codecs {
            match target.open(codec, FPS, kbps, GOP_FRAMES) {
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

    /// Fills orders from a capture that was opened at the bitrate of the
    /// first. An order that the capture did not fill stays in `order`, for
    /// the next capture.
    fn fill(&self, order: &mut Order, capture: &mut dyn Capture, waker: &Waker) -> Filled {
        let mut kbps = order.kbps;
        let mut pictures = 0;
        loop {
            if order.kbps != kbps && !capture.set_rate(FPS, order.kbps) {
                return Filled::CaptureEnded { pictures };
            }
            kbps = order.kbps;
            let taken = take(capture, order.keyframe);
            if taken.is_empty() {
                return Filled::CaptureEnded { pictures };
            }
            pictures += taken.len();
            for picture in taken {
                if self.output.send(Output::Picture(picture)).is_err() {
                    return Filled::ViewerLeft;
                }
            }
            let _ = waker.wake();
            match self.orders.recv() {
                Ok(next) => *order = next,
                Err(_) => return Filled::ViewerLeft,
            }
        }
    }
}

/// Why no more orders are filled.
enum Filled {
    ViewerLeft,
    CaptureEnded { pictures: usize },
}

/// Captures until a picture is encoded, which is one picture unless the
/// encoder held one back. Empty when the capture ended, or gave no picture
/// for too long.
fn take(capture: &mut dyn Capture, keyframe: bool) -> Vec<Picture> {
    let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    let mut pictures = Vec::new();
    while pictures.is_empty() {
        let pull = capture.next(keyframe, &mut |data, _, captured_us| {
            pictures.push(Picture {
                data: data.to_vec(),
                captured_us,
            });
        });
        let ended = !matches!(pull, Pull::Encoded | Pull::Idle);
        if ended || Instant::now() >= deadline {
            eprintln!("direct: the capture ended: {pull:?}");
            break;
        }
    }
    pictures
}

/// The display to show: the primary one, or else the first with a picture.
fn display() -> Result<Display, Box<dyn Error>> {
    let displays = Display::all()?;
    let online = displays.into_iter().filter(Display::is_online);
    let display = online.min_by_key(|display| !display.is_primary());
    Ok(display.ok_or("no display shows a picture")?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers the pulls in turn and records what it was asked for.
    struct Fake {
        pulls: Vec<Pull>,
        asked: Vec<String>,
    }

    impl Capture for Fake {
        fn size(&self) -> (usize, usize) {
            (1920, 1080)
        }

        fn encoder_name(&self) -> String {
            "fake".into()
        }

        fn set_rate(&mut self, _: i32, kbps: i32) -> bool {
            self.asked.push(format!("rate {kbps}"));
            true
        }

        fn next(&mut self, force_idr: bool, callback: &mut dyn FnMut(&[u8], bool, u64)) -> Pull {
            self.asked.push(format!("picture, keyframe {force_idr}"));
            let pull = self.pulls.remove(0);
            if pull == Pull::Encoded {
                callback(&[0], force_idr, 0);
            }
            pull
        }

        fn snapshot_size(&self) -> (usize, usize) {
            self.size()
        }

        fn snapshot(&mut self, _: bool) -> Option<Vec<u8>> {
            None
        }
    }

    #[test]
    fn each_picture_is_ordered_and_an_unfilled_order_stays() {
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, stream) = Video::new(vec![VideoCodec::H265]);
        let mut capture = Fake {
            pulls: vec![
                Pull::Encoded,
                Pull::Idle,
                Pull::Encoded,
                Pull::ScanoutChanged,
            ],
            asked: Vec::new(),
        };
        let mut order = |kbps, keyframe| {
            video.order(Order { kbps, keyframe });
        };
        order(7_000, false);
        order(28_000, true);
        order(28_000, true);

        let mut first = stream.orders.recv().unwrap();
        let filled = stream.fill(&mut first, &mut capture, &waker);

        assert!(matches!(filled, Filled::CaptureEnded { pictures: 2 }));
        // The capture opened at the first rate, so only the change is set,
        // and the keyframe is asked for until there is one.
        assert_eq!(
            capture.asked,
            [
                "picture, keyframe false",
                "rate 28000",
                "picture, keyframe true",
                "picture, keyframe true",
                "picture, keyframe true",
            ]
        );
        // The next capture fills the order that this one did not.
        assert!(first.keyframe);
    }

    #[test]
    fn the_capture_ends_with_its_viewer() {
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, stream) = Video::new(vec![VideoCodec::H265]);
        let mut capture = Fake {
            pulls: vec![Pull::Encoded],
            asked: Vec::new(),
        };
        video.order(Order {
            kbps: 7_000,
            keyframe: false,
        });
        drop(video);

        let mut order = stream.orders.recv().unwrap();
        let filled = stream.fill(&mut order, &mut capture, &waker);

        assert!(matches!(filled, Filled::ViewerLeft));
    }
}
