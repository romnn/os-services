//! The thread that captures and encodes the screen, for one viewer after the
//! other. It owns the capture and its encoder, whose setup can take seconds,
//! so the network thread never waits for it. A picture is taken only when
//! the network orders it.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;

use crate::protocol::VideoCodec;
use crate::video::{display::Display, FIRST_FRAME_TIMEOUT};
use mio::Waker;
pub use platform::Source;
use std::{
    error::Error,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// The pictures of a second. The capture takes no more than the display
/// shows.
const FPS: i32 = 60;
/// How long to wait before the display is opened again, when it changed and
/// while it sleeps.
const REOPEN_DELAY: Duration = Duration::from_millis(100);

/// The network's order for the next picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Order {
    pub kbps: i32,
    pub keyframe: bool,
}

/// What the thread hands to the network.
pub enum Output {
    /// No display shows a picture, as while they sleep. One is captured as soon
    /// as it does.
    Asleep,
    /// The capture gives pictures: what those that follow are. One that opens
    /// can still have none, and the viewer must not count on it.
    Began {
        codec: VideoCodec,
        width: usize,
        height: usize,
        source: Source,
    },
    /// What fills an order: one picture, unless the encoder held one back.
    Pictures(Vec<Picture>),
}

/// One encoded picture.
pub struct Picture {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub captured_us: u64,
}

/// An open capture of one display, and its encoder.
trait Capture {
    fn size(&self) -> (usize, usize);
    fn encoder_name(&self) -> String;
    /// Changes the bitrate of the running encoder. False when it cannot.
    fn set_rate(&mut self, kbps: i32) -> bool;
    /// Waits a moment for the next picture and appends it to `pictures`: none
    /// when nothing came, and one from before it when the encoder held that
    /// back. An error when the capture ended.
    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), String>;
}

/// Why no display opens.
enum Failure {
    /// None shows a picture now: they sleep, or one changes its size.
    Asleep,
    /// The computer has no encoder for the codec, but can have one for another.
    NoEncoder(String),
    Other(String),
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
                self.ordered &= !matches!(output, Output::Pictures(_));
                Ok(Some(output))
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err("the capture ended".into()),
        }
    }
}

/// Serves the streams one after the other. `waker` tells the network of
/// what there is for the viewer, and of the end of a stream.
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
    /// Captures the display until the viewer is gone. While none shows a
    /// picture it waits for one, since the viewer can wake it.
    fn serve(&self, waker: &Waker) -> Result<(), String> {
        let Ok(mut order) = self.orders.recv() else {
            return Ok(());
        };
        let mut asleep = false;
        loop {
            match self.open(order.kbps) {
                Ok(None) => return Ok(()),
                Ok(Some((mut capture, began))) => {
                    asleep = false;
                    // A display that changed is captured again, but not one
                    // that gave no picture at all.
                    match self.fill(&mut order, &mut capture, began, waker) {
                        Filled::ViewerLeft => return Ok(()),
                        Filled::Nothing => return Err("the display gave no picture".into()),
                        Filled::UntilCaptureEnded => {}
                    }
                }
                Err(Failure::Asleep) if asleep => {}
                Err(Failure::Asleep) => {
                    asleep = true;
                    eprintln!("direct: no display shows a picture; waiting for one");
                    let _ = self.output.send(Output::Asleep);
                    let _ = waker.wake();
                }
                Err(Failure::NoEncoder(reason) | Failure::Other(reason)) => return Err(reason),
            }
            thread::sleep(REOPEN_DELAY);
        }
    }

    /// Whether the viewer is gone. Its channel tells even while an order is
    /// being filled, when no other order can come.
    fn abandoned(&self) -> bool {
        self.orders.try_recv() == Err(mpsc::TryRecvError::Disconnected)
    }

    /// Opens the display with the first codec that this computer has an
    /// encoder for, and says what to send with the first picture. None when
    /// the viewer is gone.
    fn open(&self, kbps: i32) -> Result<Option<(impl Capture, Output)>, Failure> {
        let mut missing = Failure::NoEncoder(String::new());
        for &codec in &self.codecs {
            if self.abandoned() {
                return Ok(None);
            }
            match platform::open(codec, kbps) {
                Ok((display, capture)) => {
                    let (width, height) = capture.size();
                    let (name, encoder) = (display.name(), capture.encoder_name());
                    eprintln!("direct: capturing {name} at {width}x{height} with {encoder}");
                    let began = Output::Began {
                        codec,
                        width,
                        height,
                        source: Source::new(&display),
                    };
                    return Ok(Some((capture, began)));
                }
                Err(failure @ Failure::NoEncoder(_)) => missing = failure,
                Err(failure) => return Err(failure),
            }
        }
        Err(missing)
    }

    /// Fills orders from a capture that was opened at the bitrate of the
    /// first, and sends `began` with its first picture. An order that the
    /// capture did not fill stays in `order`, for the next capture.
    fn fill(
        &self,
        order: &mut Order,
        capture: &mut impl Capture,
        began: Output,
        waker: &Waker,
    ) -> Filled {
        let mut kbps = order.kbps;
        let mut began = Some(began);
        loop {
            if order.kbps != kbps && !capture.set_rate(order.kbps) {
                break;
            }
            kbps = order.kbps;
            let pictures = self.take(capture, order.keyframe);
            if self.abandoned() {
                return Filled::ViewerLeft;
            }
            if pictures.is_empty() {
                break;
            }
            if let Some(began) = began.take() {
                let _ = self.output.send(began);
            }
            // The encoder can still hold a picture from before the keyframe.
            let keyframe = order.keyframe && !pictures.iter().any(|picture| picture.keyframe);
            if self.output.send(Output::Pictures(pictures)).is_err() {
                return Filled::ViewerLeft;
            }
            let _ = waker.wake();
            match self.orders.recv() {
                Ok(next) => *order = next,
                Err(_) => return Filled::ViewerLeft,
            }
            order.keyframe |= keyframe;
        }
        match began {
            Some(_) => Filled::Nothing,
            None => Filled::UntilCaptureEnded,
        }
    }

    /// Captures until a picture is encoded. Empty when the capture ended or
    /// gave no picture for too long, and when the viewer is gone.
    fn take(&self, capture: &mut impl Capture, keyframe: bool) -> Vec<Picture> {
        let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
        let mut pictures = Vec::new();
        while pictures.is_empty() && !self.abandoned() {
            let tried = if Instant::now() < deadline {
                capture.next(keyframe, &mut pictures)
            } else {
                Err("no picture came".into())
            };
            if let Err(reason) = tried {
                eprintln!("direct: the capture ended: {reason}");
                break;
            }
        }
        pictures
    }
}

/// How far a capture got with the orders.
#[derive(Debug, PartialEq)]
enum Filled {
    /// It gave no picture.
    Nothing,
    /// It gave pictures until it ended.
    UntilCaptureEnded,
    ViewerLeft,
}

/// The display to show now: the primary one, or else the first with a picture.
/// Each capture looks anew, since the one before can be gone.
fn display() -> Result<Display, Failure> {
    let displays = Display::all().map_err(|error| Failure::Other(error.to_string()))?;
    let online = displays.into_iter().filter(Display::is_online);
    let display = online.min_by_key(|display| !display.is_primary());
    display.ok_or(Failure::Asleep)
}

#[cfg(test)]
mod tests {
    use super::*;

    enum Answer {
        /// The picture that was asked for.
        Picture,
        /// A picture from before, without the keyframe that was asked for.
        OldPicture,
        Idle,
        Ended,
    }

    /// Gives the answers in turn and records what it was asked for.
    struct Fake {
        answers: std::vec::IntoIter<Answer>,
        asked: Vec<String>,
    }

    impl Fake {
        fn new(answers: Vec<Answer>) -> Self {
            Self {
                answers: answers.into_iter(),
                asked: Vec::new(),
            }
        }
    }

    fn picture(keyframe: bool) -> Picture {
        Picture {
            data: vec![0],
            keyframe,
            captured_us: 0,
        }
    }

    impl Capture for Fake {
        fn size(&self) -> (usize, usize) {
            (1920, 1080)
        }

        fn encoder_name(&self) -> String {
            "fake".into()
        }

        fn set_rate(&mut self, kbps: i32) -> bool {
            self.asked.push(format!("rate {kbps}"));
            true
        }

        fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), String> {
            let asked = if keyframe { "keyframe" } else { "picture" };
            self.asked.push(asked.into());
            match self.answers.next().expect("one picture for each order") {
                Answer::Picture => pictures.push(picture(keyframe)),
                Answer::OldPicture => pictures.push(picture(false)),
                Answer::Idle => {}
                Answer::Ended => return Err("the display changed".into()),
            }
            Ok(())
        }
    }

    fn began() -> Output {
        Output::Began {
            codec: VideoCodec::H265,
            width: 1920,
            height: 1080,
            source: Source::any(),
        }
    }

    /// Orders a picture and waits for it, as the network does. Whether it is
    /// the first of its capture.
    fn get_picture(video: &mut Video, poll: &mut mio::Poll, kbps: i32, keyframe: bool) -> bool {
        let mut first = false;
        let mut events = mio::Events::with_capacity(1);
        assert!(!video.ordered);
        video.order(Order { kbps, keyframe });
        while video.ordered {
            poll.poll(&mut events, Some(Duration::from_secs(5)))
                .unwrap();
            assert!(!events.is_empty(), "the order is not filled");
            while let Some(output) = video.next().unwrap() {
                first |= matches!(output, Output::Began { .. });
            }
        }
        first
    }

    #[test]
    fn each_order_gets_its_picture() {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, stream) = Video::new(vec![VideoCodec::H265]);
        let mut first = Fake::new(vec![
            Answer::Picture,
            Answer::Idle,
            Answer::OldPicture,
            Answer::Picture,
            Answer::Ended,
        ]);
        let mut second = Fake::new(vec![Answer::Picture]);

        thread::scope(|scope| {
            let (first, second) = (&mut first, &mut second);
            scope.spawn(move || {
                let mut order = stream.orders.recv().unwrap();
                let filled = stream.fill(&mut order, first, began(), &waker);
                assert_eq!(filled, Filled::UntilCaptureEnded);
                let (kbps, keyframe) = (20_000, false);
                assert_eq!(order, Order { kbps, keyframe });
                let filled = stream.fill(&mut order, second, began(), &waker);
                assert_eq!(filled, Filled::ViewerLeft);
            });
            assert!(get_picture(&mut video, &mut poll, 7_000, false));
            assert!(!get_picture(&mut video, &mut poll, 28_000, true));
            assert!(!get_picture(&mut video, &mut poll, 28_000, false));
            assert!(get_picture(&mut video, &mut poll, 20_000, false));
            drop(video);
        });

        let asked = [
            // It opened at the rate of the first order.
            "picture",
            // The second order asks until it has a picture. That one is not
            // the keyframe, so the third order asks for it again.
            "rate 28000",
            "keyframe",
            "keyframe",
            "keyframe",
            // The capture ends before it fills the fourth order.
            "rate 20000",
            "picture",
        ];
        assert_eq!(first.asked, asked);
        assert_eq!(second.asked, ["picture"]);
    }

    #[test]
    fn a_capture_without_a_picture_never_began() {
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, stream) = Video::new(vec![VideoCodec::H265]);
        let mut order = Order {
            kbps: 7_000,
            keyframe: true,
        };
        let mut capture = Fake::new(vec![Answer::Idle, Answer::Ended]);
        let filled = stream.fill(&mut order, &mut capture, began(), &waker);
        assert_eq!(filled, Filled::Nothing);
        assert!(video.next().unwrap().is_none());
    }

    #[test]
    fn nothing_is_captured_for_a_viewer_that_left() {
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, stream) = Video::new(vec![VideoCodec::H265]);
        let mut capture = Fake::new(Vec::new());
        video.order(Order {
            kbps: 7_000,
            keyframe: true,
        });
        drop(video);

        let mut order = stream.orders.recv().unwrap();
        let filled = stream.fill(&mut order, &mut capture, began(), &waker);

        assert_eq!(filled, Filled::ViewerLeft);
        assert!(capture.asked.is_empty());
    }
}
