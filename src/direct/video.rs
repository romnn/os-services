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
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// The pictures of a second. The capture takes no more than the display
/// shows.
pub const FPS: i32 = 60;
/// How long to wait before the display is opened again, when it changed and
/// while there is none with a picture.
const REOPEN_DELAY: Duration = Duration::from_millis(100);

/// The network's order for the next picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Order {
    pub kbps: i32,
    pub keyframe: bool,
}

/// What the thread hands to the network.
pub enum Output {
    /// No display shows a picture, as while they sleep. The viewer reads this
    /// in its place, until one does.
    Dark(String),
    /// The capture gives pictures: what those that follow are. One that opens
    /// can still have none, and the viewer must not count on it.
    Began {
        codec: VideoCodec,
        width: usize,
        height: usize,
        source: Source,
    },
    /// The answer to an order: one picture, unless the encoder held one back.
    /// None while the screen is still, so that the network can order a
    /// keyframe.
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
    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure>;
}

/// Why there is no picture, with the reason.
#[derive(Debug, PartialEq)]
enum Failure {
    /// No display shows one now. One that wakes up does.
    #[cfg_attr(
        target_os = "macos",
        expect(dead_code, reason = "a Mac wakes it itself")
    )]
    Dark(String),
    /// The display is no longer as it was when it was opened.
    Changed(String),
    /// The computer has no encoder for the codec, but can have one for another.
    NoEncoder(String),
    /// Another try would end the same way.
    Fatal(String),
}

/// The network's end of a viewer's video. The capture ends once it is
/// dropped.
pub struct Video {
    orders: mpsc::Sender<Order>,
    output: mpsc::Receiver<Result<Output, String>>,
    /// Whether the last order still waits for its answer.
    pub ordered: bool,
}

/// The thread's end of a viewer's video.
pub struct Stream {
    /// What the viewer can decode, the better codec first.
    codecs: Vec<VideoCodec>,
    orders: mpsc::Receiver<Order>,
    /// An error is the last one, and says why the capture ended.
    output: mpsc::Sender<Result<Output, String>>,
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
    pub fn next(&mut self) -> Result<Option<Output>, String> {
        let output = match self.output.try_recv() {
            Ok(output) => output?,
            Err(mpsc::TryRecvError::Empty) => return Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => return Err("the capture ended".into()),
        };
        self.ordered &= !matches!(output, Output::Pictures(_));
        Ok(Some(output))
    }
}

/// Serves the streams one after the other. `waker` tells the network of
/// what there is for the viewer, and of the end of a stream.
pub fn run(streams: mpsc::Receiver<Stream>, waker: &Waker) {
    for stream in streams {
        if let Err(error) = stream.serve(waker) {
            let _ = stream.output.send(Err(error));
            let _ = waker.wake();
        }
    }
}

impl Stream {
    /// Captures the display until the viewer is gone. While none shows a
    /// picture it waits for one, since the viewer can wake it. An error when
    /// there will be no picture.
    fn serve(&self, waker: &Waker) -> Result<(), String> {
        let Ok(mut order) = self.orders.recv() else {
            return Ok(());
        };
        // What the viewer reads in place of the picture.
        let mut told = None;
        // When the first picture has to be there, however often the display
        // changes before it.
        let mut deadline = None;
        loop {
            let captured = match self.open(order.kbps) {
                Ok(Some((mut capture, began))) => {
                    let deadline = *deadline.get_or_insert_with(due);
                    self.fill(&mut order, &mut capture, began, deadline, waker)
                }
                Ok(None) => return Ok(()),
                Err(failure) => Err(failure),
            };
            match captured {
                Ok(Filled::ViewerLeft) => return Ok(()),
                Ok(Filled::UntilCaptureEnded) => (told, deadline) = (None, None),
                Err(Failure::Changed(reason)) => eprintln!("direct: the capture ended: {reason}"),
                Err(Failure::Dark(reason)) => {
                    deadline = None;
                    if told.as_ref() != Some(&reason) {
                        eprintln!("direct: {reason}");
                        let _ = self.output.send(Ok(Output::Dark(reason.clone())));
                        let _ = waker.wake();
                        told = Some(reason);
                    }
                }
                Err(Failure::NoEncoder(reason) | Failure::Fatal(reason)) => return Err(reason),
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
    /// capture did not fill stays in `order`, for the next capture. An error
    /// when it gave no picture at all.
    fn fill(
        &self,
        order: &mut Order,
        capture: &mut impl Capture,
        began: Output,
        mut deadline: Instant,
        waker: &Waker,
    ) -> Result<Filled, Failure> {
        let mut kbps = order.kbps;
        let mut began = Some(began);
        loop {
            if order.kbps != kbps && !capture.set_rate(order.kbps) {
                return Ok(Filled::UntilCaptureEnded);
            }
            kbps = order.kbps;
            let pictures = match self.take(capture, order.keyframe, deadline) {
                Err(failure) if began.is_none() => {
                    eprintln!("direct: the capture ended: {failure:?}");
                    return Ok(Filled::UntilCaptureEnded);
                }
                taken => taken?,
            };
            if self.abandoned() {
                return Ok(Filled::ViewerLeft);
            }
            let empty = pictures.is_empty();
            if empty && began.is_some() {
                continue;
            }
            if let Some(began) = began.take() {
                let _ = self.output.send(Ok(began));
            }
            // The encoder can still hold a picture from before the keyframe.
            let keyframe = order.keyframe && !pictures.iter().any(|picture| picture.keyframe);
            if self.output.send(Ok(Output::Pictures(pictures))).is_err() {
                return Ok(Filled::ViewerLeft);
            }
            let _ = waker.wake();
            match self.orders.recv() {
                Ok(next) => *order = next,
                Err(_) => return Ok(Filled::ViewerLeft),
            }
            order.keyframe |= keyframe;
            if !empty {
                deadline = due();
            }
        }
    }

    /// Captures once. Empty when nothing came, and when the viewer is gone.
    fn take(
        &self,
        capture: &mut impl Capture,
        keyframe: bool,
        deadline: Instant,
    ) -> Result<Vec<Picture>, Failure> {
        let mut pictures = Vec::new();
        if !self.abandoned() {
            if Instant::now() >= deadline {
                return Err(Failure::Fatal("the display gave no picture".into()));
            }
            capture.next(keyframe, &mut pictures)?;
        }
        Ok(pictures)
    }
}

/// When a picture that is ordered now has to be there.
fn due() -> Instant {
    Instant::now() + FIRST_FRAME_TIMEOUT
}

/// How far a capture got with the orders.
#[derive(Debug, PartialEq)]
enum Filled {
    /// It gave pictures until it ended.
    UntilCaptureEnded,
    ViewerLeft,
}

/// The one of these displays to show: the primary one, or else the first with
/// a picture. Each capture looks anew, since the one before can be gone.
fn choose(displays: Vec<Display>) -> Option<Display> {
    let online = displays.into_iter().filter(Display::is_online);
    online.min_by_key(|display| !display.is_primary())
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
        Failed,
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

        fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure> {
            let asked = if keyframe { "keyframe" } else { "picture" };
            self.asked.push(asked.into());
            match self.answers.next().expect("one picture for each order") {
                Answer::Picture => pictures.push(picture(keyframe)),
                Answer::OldPicture => pictures.push(picture(false)),
                Answer::Idle => {}
                Answer::Ended => return Err(Failure::Changed("it changed".into())),
                Answer::Failed => return Err(Failure::Fatal("no encoder left".into())),
            }
            Ok(())
        }
    }

    fn began() -> Output {
        Output::Began {
            codec: VideoCodec::H265,
            width: 1920,
            height: 1080,
            source: Source::numbered(1),
        }
    }

    /// Orders a picture and waits for the answer, as the network does. Whether
    /// the capture began with it, and for each picture whether it is a keyframe.
    fn order(video: &mut Video, poll: &mut mio::Poll, order: Order) -> (bool, Vec<bool>) {
        let (mut first, mut keyframes) = (false, Vec::new());
        let mut events = mio::Events::with_capacity(1);
        assert!(!video.ordered);
        video.order(order);
        while video.ordered {
            poll.poll(&mut events, Some(Duration::from_secs(5)))
                .unwrap();
            assert!(!events.is_empty(), "the order has no answer");
            while let Some(output) = video.next().unwrap() {
                match output {
                    Output::Began { .. } => first = true,
                    Output::Pictures(pictures) => {
                        keyframes.extend(pictures.iter().map(|picture| picture.keyframe));
                    }
                    Output::Dark(reason) => panic!("{reason}"),
                }
            }
        }
        (first, keyframes)
    }

    /// Orders until there is a picture. Whether it is the first of its capture.
    fn get_picture(video: &mut Video, poll: &mut mio::Poll, kbps: i32, keyframe: bool) -> bool {
        let mut next = Order { kbps, keyframe };
        loop {
            let (first, keyframes) = order(video, poll, next);
            if !keyframes.is_empty() {
                return first;
            }
            assert!(!first);
            next.keyframe = false;
        }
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
                let filled = stream.fill(&mut order, first, began(), due(), &waker);
                assert_eq!(filled, Ok(Filled::UntilCaptureEnded));
                let (kbps, keyframe) = (20_000, false);
                assert_eq!(order, Order { kbps, keyframe });
                let filled = stream.fill(&mut order, second, began(), due(), &waker);
                assert_eq!(filled, Ok(Filled::ViewerLeft));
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
            // The second order has no picture, and the one after it none that is
            // the keyframe, so each next order asks for it again.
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
    fn a_keyframe_can_be_ordered_while_the_screen_is_still() {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, stream) = Video::new(vec![VideoCodec::H265]);
        let mut capture = Fake::new(vec![
            Answer::Idle,
            Answer::Picture,
            Answer::Idle,
            Answer::Idle,
            Answer::Picture,
        ]);

        let kbps = 7_000;
        let picture = Order {
            kbps,
            keyframe: false,
        };
        let keyframe = Order {
            kbps,
            keyframe: true,
        };
        thread::scope(|scope| {
            let capture = &mut capture;
            scope.spawn(move || {
                let mut order = stream.orders.recv().unwrap();
                let filled = stream.fill(&mut order, capture, began(), due(), &waker);
                assert_eq!(filled, Ok(Filled::ViewerLeft));
            });
            // The first answer waits for a picture.
            assert_eq!(order(&mut video, &mut poll, picture), (true, vec![false]));
            assert_eq!(order(&mut video, &mut poll, picture), (false, vec![]));
            assert_eq!(order(&mut video, &mut poll, keyframe), (false, vec![]));
            assert_eq!(order(&mut video, &mut poll, picture), (false, vec![true]));
            drop(video);
        });

        let asked = ["picture", "picture", "picture", "keyframe", "keyframe"];
        assert_eq!(capture.asked, asked);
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
        for (answer, failure) in [
            (Answer::Ended, Failure::Changed("it changed".into())),
            (Answer::Failed, Failure::Fatal("no encoder left".into())),
        ] {
            let mut capture = Fake::new(vec![Answer::Idle, answer]);
            let filled = stream.fill(&mut order, &mut capture, began(), due(), &waker);
            assert_eq!(filled, Err(failure));
            assert!(video.next().unwrap().is_none());
        }

        // The attempts before this one took all the time.
        let mut capture = Fake::new(Vec::new());
        let filled = stream.fill(&mut order, &mut capture, began(), Instant::now(), &waker);
        assert!(matches!(filled, Err(Failure::Fatal(_))));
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
        let filled = stream.fill(&mut order, &mut capture, began(), due(), &waker);

        assert_eq!(filled, Ok(Filled::ViewerLeft));
        assert!(capture.asked.is_empty());
    }
}
