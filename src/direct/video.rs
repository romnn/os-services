//! The thread that captures and encodes the screen, for one viewer after the
//! other. It owns the capture and its encoder, whose setup can take seconds,
//! so the network thread never waits for it. A picture is taken only when
//! the network orders it.

#[cfg(not(target_os = "linux"))]
mod encoder;
#[cfg(any(target_os = "macos", test))]
mod feed;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

use crate::protocol::VideoCodec;
#[cfg(not(target_os = "macos"))]
use crate::video::display::Display;
use crate::video::FIRST_FRAME_TIMEOUT;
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
/// How long to wait before the display is opened again after an open that gave
/// no picture: while none has one, or when it changed meanwhile.
const REOPEN_DELAY: Duration = Duration::from_millis(100);

/// The network's order for the next picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Order {
    pub kbps: i32,
    pub keyframe: bool,
    /// Whether the picture has the pointer in it, where the capture can leave that
    /// out.
    pub pointer: bool,
}

/// Why no display shows a picture for now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dark {
    /// What the viewer reads in place of the picture.
    pub reason: &'static str,
    /// Whether what the viewer enters can bring the picture back, as a key does
    /// that wakes the display. False also where an X server still takes it, for a
    /// desktop that nobody sees while another user has the screen.
    pub takes_input: bool,
}

/// What the thread hands to the network.
pub enum Output {
    /// There is no picture, until a capture begins.
    Dark(Dark),
    /// The answer to an order, even while the screen is still and there is no
    /// new picture.
    Pictures {
        /// Only the first picture of a capture announces its display.
        began: Option<Began>,
        /// The latest rate of that display, as in `Capture::refresh_hz`.
        refresh_hz: u32,
        pictures: Vec<Picture>,
    },
}

/// What the pictures of a capture are.
pub struct Began {
    pub codec: VideoCodec,
    pub width: usize,
    pub height: usize,
    pub source: Source,
}

/// One encoded picture.
pub struct Picture {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub captured_us: u64,
    /// When the screen showed it, on the clock of `video::clock`: as the system
    /// tells where it hands pictures over, and otherwise when the capture began to
    /// read the screen. None for a picture that the system leaves out.
    pub shown_us: Option<u64>,
}

/// An open capture of one display, and its encoder.
trait Capture {
    fn size(&self) -> (usize, usize);
    /// The refresh rate of the display, rounded. 0 for one that changes it by itself,
    /// and when the system does not say for certain.
    fn refresh_hz(&self) -> u32;
    /// The display that the pictures show, and where it is. The capture ends when
    /// that changes.
    fn source(&self) -> Source;
    fn encoder_name(&self) -> String;
    /// Changes the bitrate of the running encoder. False when it cannot.
    fn set_rate(&mut self, kbps: i32) -> bool;
    /// Draws the pointer into the pictures from now on, or leaves it out. One that
    /// cannot leave it out goes on as before.
    fn draw_pointer(&mut self, _drawn: bool) {}
    /// Waits a moment for the next picture and appends it to `pictures`: none
    /// when nothing came, and one from before it when the encoder held that
    /// back. An error when the capture ended.
    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure>;
}

/// Why there is no picture, with the reason.
#[derive(Debug, PartialEq)]
enum Failure {
    /// No display shows one now. One that wakes up does.
    Dark(Dark),
    /// The next capture can work: the display is no longer as it was when it was
    /// opened, or its encoder failed.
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
    #[cfg(target_os = "macos")]
    refusal: std::sync::Arc<crate::macos::screen_capture::Refusal>,
    /// The display the viewer saw last, even if the next capture gave no picture.
    #[cfg(not(target_os = "macos"))]
    last: Option<String>,
    /// Why there is no picture, as the viewer knows it.
    told: Option<Dark>,
    /// What the viewer can decode, the better codec first.
    codecs: Vec<VideoCodec>,
    pub(super) orders: mpsc::Receiver<Order>,
    /// An error is the last one, and says why the capture ended.
    pub(super) output: mpsc::Sender<Result<Output, String>>,
}

impl Video {
    /// A viewer's video in one of `codecs`, and the stream that the thread
    /// has to serve for it.
    pub fn new(
        codecs: Vec<VideoCodec>,
        #[cfg(target_os = "macos")] refusal: std::sync::Arc<crate::macos::screen_capture::Refusal>,
    ) -> (Self, Stream) {
        let (orders, ordered) = mpsc::channel();
        let (sender, output) = mpsc::channel();
        let video = Self {
            orders,
            output,
            ordered: false,
        };
        let stream = Stream {
            #[cfg(target_os = "macos")]
            refusal,
            #[cfg(not(target_os = "macos"))]
            last: None,
            told: None,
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
        self.ordered &= !matches!(output, Output::Pictures { .. });
        Ok(Some(output))
    }
}

/// Serves the streams one after the other. `waker` tells the network of
/// what there is for the viewer, and of the end of a stream.
pub fn run(streams: mpsc::Receiver<Stream>, waker: &Waker) {
    #[cfg(windows)]
    crate::session::raise_thread_priority();
    for mut stream in streams {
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
    fn serve(&mut self, waker: &Waker) -> Result<(), String> {
        let Ok(mut order) = self.orders.recv() else {
            return Ok(());
        };
        #[cfg(not(target_os = "linux"))]
        crate::video::ram::forget_failures();
        // When the first picture has to be there, however often the display
        // changes before it.
        let mut deadline = None;
        #[cfg(target_os = "macos")]
        let mut feed = platform::Feed::new(platform::Mac::new(self.refusal.clone()));
        loop {
            #[cfg(target_os = "macos")]
            let opened = self.open(order, &mut feed);
            #[cfg(not(target_os = "macos"))]
            let opened = self.open(order);
            let captured = match opened {
                Ok(Some((mut capture, began))) => {
                    deadline = deadline.or_else(due);
                    self.fill(&mut order, &mut capture, began, deadline, waker)
                }
                Ok(None) => return Ok(()),
                Err(failure) => Err(failure),
            };
            match captured {
                Ok(Filled::ViewerLeft) => return Ok(()),
                // A display that gave pictures can give the next one at once.
                Ok(Filled::UntilCaptureEnded) => {
                    deadline = None;
                    continue;
                }
                Err(Failure::Changed(reason)) => eprintln!("direct: the capture ended: {reason}"),
                Err(Failure::Dark(dark)) => {
                    deadline = None;
                    self.tell(dark, waker);
                }
                Err(Failure::NoEncoder(reason) | Failure::Fatal(reason)) => return Err(reason),
            }
            thread::sleep(REOPEN_DELAY);
        }
    }

    fn tell(&mut self, dark: Dark, waker: &Waker) {
        if self.told == Some(dark) {
            return;
        }
        self.told = Some(dark);
        eprintln!("direct: {}", dark.reason);
        let _ = self.output.send(Ok(Output::Dark(dark)));
        let _ = waker.wake();
    }

    /// Whether the viewer is gone. Its channel tells even while an order is
    /// being filled, when no other order can come.
    fn abandoned(&self) -> bool {
        self.orders.try_recv() == Err(mpsc::TryRecvError::Disconnected)
    }

    /// Opens the display as `order` wants it, with the first codec that this
    /// computer has an encoder for, and says what to send with the first picture.
    /// None when the viewer is gone.
    #[cfg(not(target_os = "macos"))]
    fn open(&self, order: Order) -> Result<Option<(impl Capture, Began)>, Failure> {
        let opened =
            self.first_codec(|codec| platform::open(codec, order, self.last.as_deref()))?;
        Ok(opened.map(|(codec, (display, capture))| {
            let began = began(codec, &display.name(), &capture);
            (capture, began)
        }))
    }

    /// The same with the picture that `feed` has, for which it waits a moment.
    #[cfg(target_os = "macos")]
    fn open<'feed>(
        &self,
        order: Order,
        feed: &'feed mut platform::Feed,
    ) -> Result<Option<(impl Capture + 'feed, Began)>, Failure> {
        if self.abandoned() {
            return Ok(None);
        }
        let shown = platform::first(feed, order)?;
        let opened = self.first_codec(|codec| platform::encoder(codec, shown, order));
        Ok(opened
            .map_err(platform::not_encoded)?
            .map(|(codec, encoder)| {
                let capture = platform::Screen::new(feed, shown, encoder);
                let began = began(codec, &shown.id.to_string(), &capture);
                (capture, began)
            }))
    }

    /// What `open` gives for the first of the viewer's codecs that this computer has
    /// an encoder for. None when the viewer is gone.
    fn first_codec<T>(
        &self,
        open: impl Fn(VideoCodec) -> Result<T, Failure>,
    ) -> Result<Option<(VideoCodec, T)>, Failure> {
        let mut missing = Failure::NoEncoder(String::new());
        for &codec in &self.codecs {
            if self.abandoned() {
                return Ok(None);
            }
            match open(codec) {
                Ok(opened) => return Ok(Some((codec, opened))),
                Err(failure @ Failure::NoEncoder(_)) => missing = failure,
                Err(failure) => return Err(failure),
            }
        }
        Err(missing)
    }

    /// Fills orders from a capture that was opened for the first, and sends `began`
    /// with its first picture. An order that the capture did not fill stays in
    /// `order`, for the next capture.
    fn fill(
        &mut self,
        order: &mut Order,
        capture: &mut impl Capture,
        began: Began,
        mut deadline: Option<Instant>,
        waker: &Waker,
    ) -> Result<Filled, Failure> {
        let mut kbps = order.kbps;
        let mut pointer = order.pointer;
        let mut began = Some(began);
        loop {
            if order.kbps != kbps && !capture.set_rate(order.kbps) {
                return Ok(Filled::UntilCaptureEnded);
            }
            kbps = order.kbps;
            if order.pointer != pointer {
                capture.draw_pointer(order.pointer);
                pointer = order.pointer;
            }
            let pictures = match self.take(capture, order.keyframe, deadline) {
                // A Mac already knows why the picture is gone. The other systems
                // find out when they reopen the display.
                Err(failure @ (Failure::Dark(_) | Failure::Fatal(_))) if deadline.is_none() => {
                    return Err(failure);
                }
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
            if let Some(_first) = &began {
                if empty {
                    continue;
                }
                self.told = None;
                #[cfg(not(target_os = "macos"))]
                {
                    self.last = Some(_first.source.name.clone());
                }
            }
            // The encoder can still hold a picture from before the keyframe.
            let keyframe = order.keyframe && !pictures.iter().any(|picture| picture.keyframe);
            let answer = Output::Pictures {
                began: began.take(),
                refresh_hz: capture.refresh_hz(),
                pictures,
            };
            if self.output.send(Ok(answer)).is_err() {
                return Ok(Filled::ViewerLeft);
            }
            let _ = waker.wake();
            match self.orders.recv() {
                Ok(next) => *order = next,
                Err(_) => return Ok(Filled::ViewerLeft),
            }
            order.keyframe |= keyframe;
            if !empty && deadline.is_some() {
                deadline = due();
            }
        }
    }

    /// Captures once. Empty when nothing came, and when the viewer is gone.
    fn take(
        &self,
        capture: &mut impl Capture,
        keyframe: bool,
        deadline: Option<Instant>,
    ) -> Result<Vec<Picture>, Failure> {
        let mut pictures = Vec::new();
        if !self.abandoned() {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(Failure::Fatal("the display gave no picture".into()));
            }
            capture.next(keyframe, &mut pictures)?;
        }
        Ok(pictures)
    }
}

/// Logs the capture now and prepares the announcement for its first picture.
fn began(codec: VideoCodec, display: &str, capture: &impl Capture) -> Began {
    let (width, height) = capture.size();
    let encoder = capture.encoder_name();
    eprintln!("direct: capturing {display} at {width}x{height} with {encoder}");
    Began {
        codec,
        width,
        height,
        source: capture.source(),
    }
}

/// When a picture that is ordered now has to be there. A Mac has all the time, as
/// it says why there is none.
fn due() -> Option<Instant> {
    (!cfg!(target_os = "macos")).then(|| Instant::now() + FIRST_FRAME_TIMEOUT)
}

/// How far a capture got with the orders.
#[derive(Debug, PartialEq)]
enum Filled {
    /// It gave pictures until it ended.
    UntilCaptureEnded,
    ViewerLeft,
}

/// The one of these displays to show: the one with the name `last`, which the
/// viewer saw before, or else the primary one, or else the first with a picture.
#[cfg(not(target_os = "macos"))]
fn choose(displays: Vec<Display>, last: Option<&str>) -> Option<Display> {
    let online = displays.into_iter().filter(Display::is_online);
    online.min_by_key(|display| {
        let is_last = last == Some(display.name().as_str());
        (!is_last, !display.is_primary())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video() -> (Video, Stream) {
        Video::new(
            vec![VideoCodec::H265],
            #[cfg(target_os = "macos")]
            Default::default(),
        )
    }

    enum Answer {
        /// The picture that was asked for.
        Picture,
        /// A picture from before, without the keyframe that was asked for.
        OldPicture,
        Idle,
        Rate(u32),
        Ended,
        Failed,
        Dark,
    }

    const ASLEEP: Dark = Dark {
        reason: "asleep",
        takes_input: true,
    };

    /// Gives the answers in turn and records what it was asked for.
    struct Fake {
        /// The number of the display it shows.
        display: u8,
        refresh_hz: u32,
        answers: std::vec::IntoIter<Answer>,
        asked: Vec<String>,
    }

    impl Fake {
        fn new(answers: Vec<Answer>) -> Self {
            Self {
                display: 1,
                refresh_hz: 60,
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
            shown_us: None,
        }
    }

    impl Capture for Fake {
        fn size(&self) -> (usize, usize) {
            (1920, 1080)
        }

        fn refresh_hz(&self) -> u32 {
            self.refresh_hz
        }

        fn source(&self) -> Source {
            Source::numbered(self.display.into())
        }

        fn encoder_name(&self) -> String {
            "fake".into()
        }

        fn set_rate(&mut self, kbps: i32) -> bool {
            self.asked.push(format!("rate {kbps}"));
            true
        }

        fn draw_pointer(&mut self, drawn: bool) {
            self.asked.push(format!("pointer {drawn}"));
        }

        fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure> {
            let asked = if keyframe { "keyframe" } else { "picture" };
            self.asked.push(asked.into());
            match self.answers.next().expect("one picture for each order") {
                Answer::Picture => pictures.push(picture(keyframe)),
                Answer::OldPicture => pictures.push(picture(false)),
                Answer::Idle => {}
                Answer::Rate(hz) => self.refresh_hz = hz,
                Answer::Ended => return Err(Failure::Changed("it changed".into())),
                Answer::Failed => return Err(Failure::Fatal("no encoder left".into())),
                Answer::Dark => return Err(Failure::Dark(ASLEEP)),
            }
            Ok(())
        }
    }

    fn first_began() -> Began {
        began(VideoCodec::H265, "fake", &Fake::new(Vec::new()))
    }

    /// What an order got.
    struct Answered {
        /// The display of a capture that began with it.
        began: Option<Source>,
        refresh_hz: u32,
        /// For each picture whether it is a keyframe.
        keyframes: Vec<bool>,
    }

    /// Orders a picture and waits for the answer, as the network does.
    fn order(video: &mut Video, poll: &mut mio::Poll, order: Order) -> Answered {
        let mut events = mio::Events::with_capacity(1);
        assert!(!video.ordered);
        video.order(order);
        loop {
            poll.poll(&mut events, Some(Duration::from_secs(5)))
                .unwrap();
            assert!(!events.is_empty(), "the order has no answer");
            match video.next().unwrap() {
                Some(Output::Pictures {
                    began,
                    refresh_hz,
                    pictures,
                }) => {
                    return Answered {
                        began: began.map(|shown| shown.source),
                        refresh_hz,
                        keyframes: pictures.iter().map(|picture| picture.keyframe).collect(),
                    };
                }
                Some(Output::Dark(dark)) => panic!("{dark:?}"),
                None => continue,
            }
        }
    }

    /// Orders until there is a picture.
    /// The display of its capture, when it is the first picture of that.
    fn get_picture(
        video: &mut Video,
        poll: &mut mio::Poll,
        kbps: i32,
        keyframe: bool,
    ) -> Option<Source> {
        let mut next = Order {
            kbps,
            keyframe,
            pointer: true,
        };
        loop {
            let answer = order(video, poll, next);
            if !answer.keyframes.is_empty() {
                return answer.began;
            }
            assert!(answer.began.is_none());
            next.keyframe = false;
        }
    }

    #[test]
    fn each_order_gets_its_picture() {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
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
                let filled = stream.fill(&mut order, first, first_began(), due(), &waker);
                assert_eq!(filled, Ok(Filled::UntilCaptureEnded));
                let (kbps, keyframe) = (20_000, false);
                let expected = Order {
                    kbps,
                    keyframe,
                    pointer: true,
                };
                assert_eq!(order, expected);
                let filled = stream.fill(&mut order, second, first_began(), due(), &waker);
                assert_eq!(filled, Ok(Filled::ViewerLeft));
            });
            assert!(get_picture(&mut video, &mut poll, 7_000, false).is_some());
            assert!(get_picture(&mut video, &mut poll, 28_000, true).is_none());
            assert!(get_picture(&mut video, &mut poll, 28_000, false).is_none());
            assert!(get_picture(&mut video, &mut poll, 20_000, false).is_some());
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
        let (mut video, mut stream) = video();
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
            pointer: true,
        };
        let keyframe = Order {
            kbps,
            keyframe: true,
            pointer: true,
        };
        thread::scope(|scope| {
            let capture = &mut capture;
            scope.spawn(move || {
                let mut order = stream.orders.recv().unwrap();
                let filled = stream.fill(&mut order, capture, first_began(), due(), &waker);
                assert_eq!(filled, Ok(Filled::ViewerLeft));
            });
            // The first answer waits for a picture.
            let first = order(&mut video, &mut poll, picture);
            assert!(first.began.is_some() && first.keyframes == [false]);
            for (next, expected) in [(picture, vec![]), (keyframe, vec![]), (picture, vec![true])] {
                let answer = order(&mut video, &mut poll, next);
                assert!(answer.began.is_none());
                assert_eq!(answer.keyframes, expected);
            }
            drop(video);
        });

        let asked = ["picture", "picture", "picture", "keyframe", "keyframe"];
        assert_eq!(capture.asked, asked);
    }

    /// One that takes over opens without the pointer already while the viewer draws
    /// that.
    #[test]
    fn a_capture_opens_with_the_pointer_as_it_was_ordered() {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        let mut first = Fake::new(vec![Answer::Picture, Answer::Picture, Answer::Ended]);
        let mut second = Fake::new(vec![Answer::Picture, Answer::Picture]);
        thread::scope(|scope| {
            let captures = [&mut first, &mut second];
            scope.spawn(move || {
                let mut next = stream.orders.recv().unwrap();
                for capture in captures {
                    let filled = stream.fill(&mut next, capture, first_began(), due(), &waker);
                    assert!(filled.is_ok());
                }
            });
            for pointer in [true, false, false, true] {
                let next = Order {
                    kbps: 7_000,
                    keyframe: false,
                    pointer,
                };
                assert_eq!(order(&mut video, &mut poll, next).keyframes, [false]);
            }
            drop(video);
        });
        let asked = ["picture", "pointer false", "picture", "picture"];
        assert_eq!(first.asked, asked);
        let asked = ["picture", "pointer true", "picture"];
        assert_eq!(second.asked, asked);
    }

    /// The input takes its place from what began, so that comes with the first
    /// picture of the capture, and only with that one.
    #[test]
    fn the_first_picture_of_a_capture_announces_its_display() {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        // Two displays of one size.
        let mut first = Fake::new(vec![Answer::Picture, Answer::Ended]);
        let mut second = Fake::new(vec![Answer::Idle, Answer::Picture, Answer::Picture]);
        second.display = 2;

        thread::scope(|scope| {
            let (first, second) = (&mut first, &mut second);
            scope.spawn(move || {
                let mut order = stream.orders.recv().unwrap();
                for capture in [first, second] {
                    let began = began(VideoCodec::H265, "fake", capture);
                    stream
                        .fill(&mut order, capture, began, due(), &waker)
                        .unwrap();
                    #[cfg(not(target_os = "macos"))]
                    assert_eq!(stream.last, Some(capture.source().name));
                }
            });
            let mut announced = || get_picture(&mut video, &mut poll, 7_000, false);
            assert!(announced() == Some(Source::numbered(1)));
            assert!(announced() == Some(Source::numbered(2)));
            assert!(announced().is_none());
            drop(video);
        });
    }

    /// As when a game has the display wait for its pictures.
    #[test]
    fn a_capture_that_goes_on_tells_another_refresh_rate() {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        let mut capture = Fake::new(vec![Answer::Picture, Answer::Rate(0), Answer::Picture]);
        thread::scope(|scope| {
            scope.spawn(move || {
                let mut next = stream.orders.recv().unwrap();
                let filled = stream.fill(&mut next, &mut capture, first_began(), due(), &waker);
                assert_eq!(filled, Ok(Filled::ViewerLeft));
            });
            let next = Order {
                kbps: 7_000,
                keyframe: false,
                pointer: true,
            };
            let first = order(&mut video, &mut poll, next);
            assert!(first.began.is_some());
            assert_eq!(first.refresh_hz, 60);
            // Even an idle answer carries the change, without announcing the display again.
            for pictures in [0, 1] {
                let answer = order(&mut video, &mut poll, next);
                assert!(answer.began.is_none());
                assert_eq!(answer.refresh_hz, 0);
                assert_eq!(answer.keyframes.len(), pictures);
            }
            drop(video);
        });
    }

    #[test]
    fn a_capture_without_a_picture_never_began() {
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        let mut order = Order {
            kbps: 7_000,
            keyframe: true,
            pointer: true,
        };
        for (answer, failure) in [
            (Answer::Ended, Failure::Changed("it changed".into())),
            (Answer::Failed, Failure::Fatal("no encoder left".into())),
        ] {
            let mut capture = Fake::new(vec![Answer::Idle, answer]);
            let filled = stream.fill(&mut order, &mut capture, first_began(), due(), &waker);
            assert_eq!(filled, Err(failure));
            #[cfg(not(target_os = "macos"))]
            assert!(stream.last.is_none());
            assert!(video.next().unwrap().is_none());
        }

        // The attempts before this one took all the time.
        let mut capture = Fake::new(Vec::new());
        let filled = stream.fill(
            &mut order,
            &mut capture,
            first_began(),
            Some(Instant::now()),
            &waker,
        );
        assert!(matches!(filled, Err(Failure::Fatal(_))));
    }

    /// The next frame is ready at once. The viewer must still hear that the last
    /// picture went away, even if the display went dark for the same reason before.
    #[test]
    fn a_viewer_hears_of_darkness_before_the_next_picture() {
        let mut poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        thread::scope(|scope| {
            scope.spawn(move || {
                let mut order = stream.orders.recv().unwrap();
                for _ in 0..2 {
                    let mut capture = Fake::new(vec![Answer::Picture, Answer::Dark]);
                    let filled = stream.fill(&mut order, &mut capture, first_began(), None, &waker);
                    let Err(Failure::Dark(dark)) = filled else {
                        panic!("expected darkness, got {filled:?}");
                    };
                    stream.tell(dark, &waker);
                }
                let mut capture = Fake::new(vec![Answer::Picture]);
                let filled = stream.fill(&mut order, &mut capture, first_began(), None, &waker);
                assert_eq!(filled, Ok(Filled::ViewerLeft));
            });
            assert!(get_picture(&mut video, &mut poll, 7_000, false).is_some());
            for _ in 0..2 {
                video.order(Order {
                    kbps: 9_000,
                    keyframe: true,
                    pointer: true,
                });
                let until = Instant::now() + Duration::from_secs(1);
                let next = || {
                    video
                        .output
                        .recv_timeout(until.saturating_duration_since(Instant::now()))
                        .unwrap()
                        .unwrap()
                };
                assert!(matches!(next(), Output::Dark(ASLEEP)));
                assert!(matches!(
                    next(),
                    Output::Pictures { began: Some(_), refresh_hz: 60, pictures }
                        if pictures[0].keyframe
                ));
            }
            drop(video);
        });
    }

    #[test]
    fn nothing_is_captured_for_a_viewer_that_left() {
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let (mut video, mut stream) = video();
        let mut capture = Fake::new(Vec::new());
        video.order(Order {
            kbps: 7_000,
            keyframe: true,
            pointer: true,
        });
        drop(video);

        let mut order = stream.orders.recv().unwrap();
        let filled = stream.fill(&mut order, &mut capture, first_began(), due(), &waker);

        assert_eq!(filled, Ok(Filled::ViewerLeft));
        assert!(capture.asked.is_empty());
    }
}
