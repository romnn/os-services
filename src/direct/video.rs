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
    io,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// The pictures of a second. The capture takes no more than the display
/// shows.
const FPS: i32 = 60;
/// How long to wait before a display that changed is captured again.
const REOPEN_DELAY: Duration = Duration::from_millis(100);
/// How often to look for a display while none shows a picture.
const DISPLAY_POLL: Duration = Duration::from_secs(1);

/// The network's order for the next picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Order {
    pub kbps: i32,
    pub keyframe: bool,
}

/// What the thread hands to the network.
pub enum Output {
    /// The capture gives pictures: what those that follow are. One that opens
    /// can still have none, and the viewer must not count on it.
    Began {
        codec: VideoCodec,
        width: usize,
        height: usize,
        source: Source,
    },
    /// The capture ended. Another one opens, unless the stream ends.
    Closed,
    /// What fills an order: one picture, unless the encoder held one back.
    Pictures(Vec<Picture>),
}

/// The display that the pictures show.
pub struct Source {
    pub name: String,
    pub target: CaptureTarget,
}

/// One encoded picture.
pub struct Picture {
    pub data: Vec<u8>,
    pub keyframe: bool,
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
                self.ordered &= !matches!(output, Output::Pictures(_));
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
        let Some(display) = self.wait_for_display()? else {
            return Ok(());
        };
        loop {
            let opened = self.open(&display, order.kbps);
            let Some((mut capture, began)) = opened.map_err(|failure| failure.to_string())? else {
                return Ok(());
            };
            // A display that changed is captured again, but not one that
            // gave no picture at all.
            match self.fill(&mut order, capture.as_mut(), began, waker) {
                Filled::ViewerLeft => return Ok(()),
                Filled::Nothing => return Err(format!("no picture from {}", display.name()).into()),
                Filled::UntilCaptureEnded => {
                    let _ = self.output.send(Output::Closed);
                    let _ = waker.wake();
                    thread::sleep(REOPEN_DELAY);
                }
            }
        }
    }

    /// Waits until a display shows a picture, which none does while they
    /// sleep: the viewer can use the rest meanwhile, such as a terminal. None
    /// when the viewer is gone.
    fn wait_for_display(&self) -> io::Result<Option<Display>> {
        let mut found = display()?;
        if found.is_none() {
            eprintln!("direct: no display shows a picture; waiting for one");
        }
        while found.is_none() && !self.abandoned() {
            thread::sleep(DISPLAY_POLL);
            found = display()?;
        }
        Ok(found)
    }

    /// Whether the viewer is gone. Its channel tells even while an order is
    /// being filled, when no other order can come.
    fn abandoned(&self) -> bool {
        self.orders.try_recv() == Err(mpsc::TryRecvError::Disconnected)
    }

    /// Opens the display with the first codec that this computer has an
    /// encoder for. None when the viewer is gone.
    fn open(&self, display: &Display, kbps: i32) -> Result<Option<Opened>, KmsFailure> {
        let mut failure = KmsFailure::EncoderUnavailable;
        for &codec in &self.codecs {
            if self.abandoned() {
                return Ok(None);
            }
            match display.target().open(codec, FPS, kbps, GOP_FRAMES) {
                Ok(capture) => {
                    let (width, height) = capture.size();
                    let (name, encoder) = (display.name(), capture.encoder_name());
                    eprintln!("direct: capturing {name} at {width}x{height} with {encoder}");
                    let target = display.target().clone();
                    let began = Output::Began {
                        codec,
                        width,
                        height,
                        source: Source { name, target },
                    };
                    return Ok(Some((capture, began)));
                }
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
    /// first, and sends `began` with its first picture. An order that the capture did not fill stays in `order`, for
    /// the next capture.
    fn fill(
        &self,
        order: &mut Order,
        capture: &mut dyn Capture,
        began: Output,
        waker: &Waker,
    ) -> Filled {
        let mut kbps = order.kbps;
        let mut began = Some(began);
        loop {
            if order.kbps != kbps && !capture.set_rate(FPS, order.kbps) {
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
    fn take(&self, capture: &mut dyn Capture, keyframe: bool) -> Vec<Picture> {
        let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
        let mut pictures = Vec::new();
        while pictures.is_empty() && !self.abandoned() {
            let pull = capture.next(keyframe, &mut |unit| {
                pictures.push(Picture {
                    data: unit.data.to_vec(),
                    keyframe: unit.keyframe,
                    captured_us: unit.captured_us,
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
}

/// An open capture, and what to send with its first picture.
type Opened = (Box<dyn Capture>, Output);

/// How far a capture got with the orders.
#[derive(Debug, PartialEq)]
enum Filled {
    /// It gave no picture.
    Nothing,
    /// It gave pictures until it ended.
    UntilCaptureEnded,
    ViewerLeft,
}

/// The display to show: the primary one, or else the first with a picture.
fn display() -> io::Result<Option<Display>> {
    let displays = Display::all()?;
    let online = displays.into_iter().filter(Display::is_online);
    Ok(online.min_by_key(|display| !display.is_primary()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::kms::AccessUnit;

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

    fn picture(keyframe: bool) -> AccessUnit<'static> {
        AccessUnit {
            data: &[0],
            keyframe,
            captured_us: 0,
            reach: None,
        }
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

        fn next(&mut self, keyframe: bool, callback: &mut dyn FnMut(AccessUnit<'_>)) -> Pull {
            let asked = if keyframe { "keyframe" } else { "picture" };
            self.asked.push(asked.into());
            match self.answers.next().expect("one picture for each order") {
                Answer::Picture => callback(picture(keyframe)),
                Answer::OldPicture => callback(picture(false)),
                Answer::Idle => return Pull::Idle,
                Answer::Ended => return Pull::ScanoutChanged,
            }
            Pull::Encoded
        }

        fn snapshot_size(&self) -> (usize, usize) {
            self.size()
        }

        fn snapshot(&mut self, _: bool) -> Option<Vec<u8>> {
            None
        }
    }

    fn began() -> Output {
        Output::Began {
            codec: VideoCodec::H265,
            width: 1920,
            height: 1080,
            source: Source {
                name: "x11-DP-1".into(),
                target: CaptureTarget::X11 {
                    output: "DP-1".into(),
                },
            },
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
