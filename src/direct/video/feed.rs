//! The picture of a Mac's display for as long as one viewer is there. Its stream
//! outlives the captures: a capture ends when its picture is no longer valid, and
//! the next one goes on with the same stream, unless the display is another one.

use super::{Dark, Failure, Target};
use crate::video::FIRST_FRAME_TIMEOUT;
use std::time::{Duration, Instant};

/// How often to look whether the display is still the one to show, in the same
/// size.
const LOOK: Duration = Duration::from_secs(1);
/// The longest that the viewer waits for a picture without a word.
const FIRST: Duration = Duration::from_secs(1);

const BLANK: Dark = Dark {
    reason: "the display shows nothing",
    takes_input: true,
};
const SILENT: Dark = Dark {
    reason: "macOS has not given a picture yet",
    takes_input: true,
};
const NOT_ENCODED: Dark = Dark {
    reason: "the Mac could not encode the picture",
    takes_input: true,
};

/// What the Mac can show at the time it checks the display's size.
pub struct Selection<T> {
    pub shown: T,
    pub has_alternative: bool,
}

/// What the feed asks macOS for.
pub trait System {
    /// A display in its size.
    type Shown: Copy + PartialEq;
    /// A stream of it, which ends when it is dropped.
    type Stream;
    type Frame;
    /// Why the user wants no capture, which counts for this viewer whichever stream
    /// heard of it.
    fn refusal(&self) -> Option<String>;
    /// The display to show now, or why there is none.
    fn shown(&mut self, target: &Target) -> Result<Selection<Self::Shown>, Dark>;
    /// Which monitor the stream actually shows, including during fallback.
    fn monitor_id(shown: Self::Shown) -> Option<String>;
    /// Starts a stream, which can take its time.
    fn start(&mut self, shown: Self::Shown, pointer: bool) -> Self::Stream;
    /// Changes whether the running stream includes the pointer.
    fn draw_pointer(stream: &mut Self::Stream, drawn: bool);
    /// Waits for what the stream has next.
    fn next(&mut self, stream: &mut Self::Stream, wait: Duration) -> Next<Self::Frame>;
}

pub enum Next<Frame> {
    Frame(Frame),
    /// The display still shows the last frame, if there was one.
    Nothing,
    /// The display no longer shows the last frame. The stream goes on.
    Blank,
    /// The stream is gone, and another one can work.
    Ended,
    /// A capture error, as opposed to a display changing size.
    Failed(String),
}

struct Active<S: System> {
    shown: S::Shown,
    stream: S::Stream,
    pointer: bool,
    /// How long the encoder has to recover at this resolution.
    encode_by: Option<Instant>,
}

pub struct Feed<S: System> {
    pub(super) system: S,
    pub(super) target: Target,
    active: Option<Active<S>>,
    /// What the display shows.
    last: Option<S::Frame>,
    /// A frame can arrive in `first` and wait through several attempts to open
    /// an encoder before `next` hands it out.
    fresh: bool,
    next_look: Option<Instant>,
}

impl<S: System> Feed<S> {
    pub fn new(system: S) -> Self {
        Self {
            system,
            target: Target::Automatic,
            active: None,
            last: None,
            fresh: false,
            next_look: None,
        }
    }

    /// Looks for the display to show, and waits a moment for its picture, which
    /// `last` has then.
    pub fn first(&mut self, pointer: bool) -> Result<S::Shown, Failure> {
        let shown = self.follow()?.shown;
        if self.active.is_none() {
            self.active = Some(Active {
                shown,
                stream: self.system.start(shown, pointer),
                pointer,
                encode_by: None,
            });
        }
        let waited = self.wait(if self.last.is_some() {
            Duration::ZERO
        } else {
            FIRST
        });
        // A display that went away meanwhile is the better reason.
        let still = self.follow()?.shown;
        waited?;
        if still != shown {
            return Err(changed());
        }
        // A new capture can reuse a stream started with another pointer setting.
        self.draw_pointer(pointer);
        Ok(shown)
    }

    /// Waits for a frame. True the first time this frame goes to an encoder.
    /// An error when the last frame is no longer valid.
    pub fn next(&mut self, wait: Duration, now: Instant) -> Result<bool, Failure> {
        if self.next_look.is_none_or(|look| now >= look) {
            self.next_look = Some(now + LOOK);
            self.still_shown()?;
        }
        self.wait(wait)?;
        Ok(std::mem::take(&mut self.fresh))
    }

    pub fn last(&self) -> Option<&S::Frame> {
        self.last.as_ref()
    }

    /// Only consecutive failures at this resolution count against it.
    pub fn reset_encoder_deadline(&mut self) {
        if let Some(active) = &mut self.active {
            active.encode_by = None;
        }
    }

    /// A change of resolution can interrupt encoding. Give the next encoder
    /// time to take over before ruling out the chosen display.
    pub fn not_encoded(&mut self, failure: Failure, now: Instant) -> Failure {
        let reason = match failure {
            Failure::NoEncoder(reason) | Failure::Changed(reason) | Failure::Fatal(reason) => {
                reason
            }
            Failure::Dark(_) => return failure,
        };
        let Some(active) = &mut self.active else {
            return changed();
        };
        let shown = active.shown;
        let deadline = *active.encode_by.get_or_insert(now + FIRST_FRAME_TIMEOUT);
        if now < deadline || !self.chosen(shown) {
            return Failure::Dark(NOT_ENCODED);
        }
        // Refusing the only display would prevent recovery at a lower
        // resolution until the viewer makes another choice.
        match self.still_shown() {
            Err(err) => err,
            Ok(selection) if selection.has_alternative => {
                self.retire();
                Failure::Fatal(reason)
            }
            Ok(_) => Failure::Dark(NOT_ENCODED),
        }
    }

    pub fn draw_pointer(&mut self, drawn: bool) {
        if let Some(active) = &mut self.active {
            if active.pointer != drawn {
                S::draw_pointer(&mut active.stream, drawn);
                active.pointer = drawn;
            }
        }
    }

    /// A refusal can arrive from a stream that has already been retired.
    fn check_refusal(&mut self) -> Result<(), Failure> {
        if let Some(reason) = self.system.refusal() {
            self.retire();
            return Err(Failure::Fatal(reason));
        }
        Ok(())
    }

    /// The display to show now. The stream of another one ends.
    fn follow(&mut self) -> Result<Selection<S::Shown>, Failure> {
        let selection = self.system.shown(&self.target);
        let shown = selection.as_ref().ok().map(|selection| selection.shown);
        if self.active.as_ref().map(|active| active.shown) != shown {
            self.retire();
        }
        self.check_refusal()?;
        selection.map_err(Failure::Dark)
    }

    /// Only a failure on the same display at the same size counts against it.
    fn still_shown(&mut self) -> Result<Selection<S::Shown>, Failure> {
        let selection = self.follow()?;
        self.active.as_ref().ok_or_else(changed)?;
        Ok(selection)
    }

    fn wait(&mut self, wait: Duration) -> Result<(), Failure> {
        let Some(active) = &mut self.active else {
            return Err(Failure::Dark(SILENT));
        };
        let shown = active.shown;
        let next = self.system.next(&mut active.stream, wait);
        self.check_refusal()?;
        match next {
            Next::Frame(frame) => {
                self.last = Some(frame);
                self.fresh = true;
                Ok(())
            }
            Next::Nothing if self.last.is_some() => Ok(()),
            Next::Nothing => Err(Failure::Dark(SILENT)),
            Next::Blank => {
                self.last = None;
                self.reset_encoder_deadline();
                Err(Failure::Dark(BLANK))
            }
            Next::Failed(reason) if self.chosen(shown) => {
                self.still_shown()?;
                self.retire();
                Err(Failure::Fatal(reason))
            }
            Next::Ended | Next::Failed(_) => {
                self.retire();
                Err(Failure::Dark(SILENT))
            }
        }
    }

    fn chosen(&self, shown: S::Shown) -> bool {
        match &self.target {
            Target::Wanted(id) => S::monitor_id(shown).as_ref() == Some(id),
            _ => false,
        }
    }

    fn retire(&mut self) {
        self.active = None;
        self.last = None;
    }
}

fn changed() -> Failure {
    Failure::Changed("another display is the one to show, or it has another size".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    const NONE: Dark = Dark {
        reason: "no display",
        takes_input: true,
    };
    const ANOTHERS: Dark = Dark {
        reason: "another user",
        takes_input: false,
    };
    const REFUSED: &str = "stopped by the user";

    /// Answers with what is next in the script, and `shown` with the display.
    struct Script {
        shown: Result<u32, Dark>,
        has_alternative: bool,
        /// What the stream gives, and which display there is from then on.
        next: VecDeque<(Next<char>, Result<u32, Dark>)>,
        starts: Vec<u32>,
        refusal: Option<String>,
    }

    impl System for Script {
        type Shown = u32;
        type Stream = Vec<bool>;
        type Frame = char;

        fn refusal(&self) -> Option<String> {
            self.refusal.clone()
        }

        fn shown(&mut self, _: &Target) -> Result<Selection<u32>, Dark> {
            self.shown.map(|shown| Selection {
                shown,
                has_alternative: self.has_alternative,
            })
        }

        fn monitor_id(shown: u32) -> Option<String> {
            Some(shown.to_string())
        }

        fn start(&mut self, shown: u32, pointer: bool) -> Self::Stream {
            self.starts.push(shown);
            vec![pointer]
        }

        fn draw_pointer(stream: &mut Self::Stream, drawn: bool) {
            stream.push(drawn);
        }

        fn next(&mut self, _stream: &mut Self::Stream, _wait: Duration) -> Next<char> {
            let (next, shown) = self.next.pop_front().unwrap_or((Next::Nothing, self.shown));
            self.shown = shown;
            next
        }
    }

    fn feed(shown: Result<u32, Dark>, next: Vec<(Next<char>, Result<u32, Dark>)>) -> Feed<Script> {
        Feed::new(Script {
            shown,
            has_alternative: false,
            next: next.into(),
            starts: Vec::new(),
            refusal: None,
        })
    }

    fn dark(reason: Dark) -> Result<u32, Failure> {
        Err(Failure::Dark(reason))
    }

    /// Whatever ends a picture before the viewer has it, the next display brings
    /// one, without a limit of time.
    #[test]
    fn each_reason_for_no_picture_has_a_way_back() {
        for (next, then, said) in [
            (Next::Nothing, Err(NONE), dark(NONE)),
            (Next::Frame('a'), Err(NONE), dark(NONE)),
            (Next::Ended, Err(NONE), dark(NONE)),
            (Next::Ended, Ok(1), dark(SILENT)),
            (Next::Nothing, Ok(1), dark(SILENT)),
            (Next::Blank, Ok(1), dark(BLANK)),
            (Next::Frame('a'), Err(ANOTHERS), dark(ANOTHERS)),
            (Next::Frame('a'), Ok(2), Err(changed())),
        ] {
            let mut feed = feed(Ok(1), vec![(next, then)]);
            assert_eq!(feed.first(true), said);
            for _ in 0..1000 {
                assert!(matches!(feed.first(true), Err(Failure::Dark(_))));
            }
            assert!(feed.last().is_none());
            feed.system.next.push_back((Next::Frame('b'), Ok(3)));
            feed.system.shown = Ok(3);
            assert_eq!(feed.first(true), Ok(3));
            assert_eq!(feed.last(), Some(&'b'));
        }
    }

    #[test]
    fn only_a_capture_error_rules_out_the_chosen_display() {
        let failed = || Next::Failed("capture failed".into());
        for (wanted, then, expected) in [
            ("1", Err(NONE), dark(NONE)),
            ("1", Ok(2), Err(changed())),
            ("1", Ok(1), Err(Failure::Fatal("capture failed".into()))),
            ("2", Ok(1), dark(SILENT)),
        ] {
            let mut feed = feed(Ok(1), vec![(failed(), then)]);
            feed.target = Target::Wanted(wanted.into());
            assert_eq!(feed.first(true), expected);
            assert!(feed.active.is_none());
        }
    }

    #[test]
    fn only_a_persistent_failure_at_the_chosen_size_rules_out_a_display() {
        let mut feed = feed(Ok(1), vec![(Next::Frame('a'), Ok(1))]);
        feed.system.has_alternative = true;
        feed.target = Target::Wanted("1".into());
        let start = Instant::now();
        let rejected = || Failure::NoEncoder("size refused".into());
        let retry = || Failure::Dark(NOT_ENCODED);

        // A working picture ends the interruption.
        assert_eq!(feed.first(true), Ok(1));
        let interrupted = Failure::Fatal("encoder stopped".into());
        assert_eq!(feed.not_encoded(interrupted, start), retry());
        assert_eq!(feed.first(true), Ok(1));
        feed.reset_encoder_deadline();
        let later = start + FIRST_FRAME_TIMEOUT;
        let stopped = Failure::Changed("encoder stopped".into());
        assert_eq!(feed.not_encoded(stopped, later), retry());

        // Changing encoders at the same size cannot extend the wait forever.
        assert_eq!(feed.first(true), Ok(1));
        let end = later + FIRST_FRAME_TIMEOUT;
        assert_eq!(
            feed.not_encoded(rejected(), end),
            Failure::Fatal("size refused".into())
        );
        assert!(feed.active.is_none());
    }

    #[test]
    fn the_only_display_can_recover_at_a_lower_resolution_after_the_deadline() {
        let mut feed = feed(Ok(1), vec![(Next::Frame('a'), Ok(1))]);
        feed.target = Target::Wanted("1".into());
        let start = Instant::now();
        let rejected = || Failure::NoEncoder("size refused".into());
        let retry = Failure::Dark(NOT_ENCODED);
        feed.system.has_alternative = true;
        assert_eq!(feed.first(true), Ok(1));
        assert_eq!(feed.not_encoded(rejected(), start), retry);

        // The laptop lid closes while the encoder retries the external display.
        assert_eq!(feed.first(true), Ok(1));
        feed.system.has_alternative = false;
        assert_eq!(
            feed.not_encoded(rejected(), start + FIRST_FRAME_TIMEOUT),
            retry
        );

        // ScreenCaptureKit ends the stream when the resolution changes.
        feed.system
            .next
            .extend([(Next::Ended, Ok(1)), (Next::Frame('b'), Ok(1))]);
        assert_eq!(feed.first(true), dark(SILENT));
        assert_eq!(feed.first(true), Ok(1));
        assert_eq!(feed.last(), Some(&'b'));
        assert_eq!(feed.system.starts, [1, 1]);
    }

    #[test]
    fn an_encoder_failure_belongs_to_the_display_that_gave_the_picture() {
        let start = Instant::now();
        let end = start + FIRST_FRAME_TIMEOUT;
        let rejected = || Failure::NoEncoder("size refused".into());
        let retry = Failure::Dark(NOT_ENCODED);
        for (wanted, then, expected) in [
            ("1", Ok(2), changed()),
            ("1", Err(NONE), Failure::Dark(NONE)),
            ("2", Ok(1), Failure::Dark(NOT_ENCODED)),
        ] {
            let mut feed = feed(Ok(1), vec![(Next::Frame('a'), Ok(1))]);
            feed.target = Target::Wanted(wanted.into());
            assert_eq!(feed.first(true), Ok(1));
            assert_eq!(feed.not_encoded(rejected(), start), retry);
            feed.system.shown = then;
            assert_eq!(feed.not_encoded(rejected(), end), expected);
        }
    }

    #[test]
    fn a_blank_display_keeps_its_stream_and_loses_its_picture() {
        let blank = || (Next::Blank, Ok(1));
        let frame = |frame| (Next::Frame(frame), Ok(1));
        let mut feed = feed(Ok(1), vec![blank(), blank(), frame('a'), blank(), blank()]);
        let now = Instant::now();
        assert_eq!(feed.first(true), dark(BLANK));
        assert_eq!(feed.first(true), dark(BLANK));
        assert_eq!(feed.first(true), Ok(1));
        assert_eq!(feed.next(FIRST, now), Err(Failure::Dark(BLANK)));
        assert!(feed.last().is_none() && feed.active.is_some());
        assert_eq!(feed.first(true), dark(BLANK));
        // The stream goes on in silence, which does not bring the old one back.
        assert_eq!(feed.first(true), dark(SILENT));
        feed.system.next.push_back(frame('b'));
        assert_eq!(feed.first(true), Ok(1));
        assert_eq!(feed.last(), Some(&'b'));
        assert_eq!(feed.system.starts, [1]);
    }

    #[test]
    fn a_reused_stream_follows_the_new_pointer_setting() {
        let mut feed = feed(Ok(1), vec![(Next::Frame('a'), Ok(1))]);
        assert_eq!(feed.first(true), Ok(1));
        assert_eq!(feed.first(false), Ok(1));
        feed.draw_pointer(false);
        feed.draw_pointer(true);
        assert_eq!(feed.first(true), Ok(1));
        assert_eq!(feed.system.starts, [1]);
        assert_eq!(feed.active.unwrap().stream, [true, false, true]);
    }

    /// As when its encoder failed: a still display gives no other frame.
    #[test]
    fn the_next_capture_has_the_picture_of_a_still_display() {
        let mut feed = feed(Ok(1), vec![(Next::Frame('a'), Ok(1))]);
        let now = Instant::now();
        // Opening an encoder can take more than one attempt.
        assert_eq!(feed.first(true), Ok(1));
        assert_eq!(feed.first(true), Ok(1));
        assert_eq!(feed.next(FIRST, now), Ok(true));

        // A replacement encoder needs the pixels again, but the original
        // display time would count the whole pause as latency.
        assert_eq!(feed.first(true), Ok(1));
        assert_eq!(feed.next(FIRST, now), Ok(false));
        assert_eq!(feed.last(), Some(&'a'));

        feed.system.next.push_back((Next::Frame('b'), Ok(1)));
        assert_eq!(feed.first(true), Ok(1));
        assert_eq!(feed.next(FIRST, now), Ok(true));
        assert_eq!(feed.last(), Some(&'b'));
        assert_eq!(feed.system.starts, [1]);
    }

    /// The delegate heard the refusal, but the display changes before the feed
    /// reads the stream again.
    #[test]
    fn changing_displays_cannot_lose_an_unread_refusal() {
        let mut feed = feed(Ok(1), vec![(Next::Frame('a'), Ok(1))]);
        assert_eq!(feed.first(true), Ok(1));

        feed.system.refusal = Some(REFUSED.into());
        feed.system.shown = Ok(2);
        feed.system.next.push_back((Next::Frame('b'), Ok(2)));
        let refused = Failure::Fatal(REFUSED.into());
        assert_eq!(feed.next(FIRST, Instant::now()).as_ref(), Err(&refused));
        assert!(feed.last().is_none() && feed.active.is_none());
        assert_eq!(feed.first(true), Err(refused));
        assert_eq!(feed.system.starts, [1]);
        assert_eq!(feed.system.next.len(), 1);
    }

    /// A pending start or a stream that sent its stopped frame can report the
    /// refusal after the next display has already started.
    #[test]
    fn a_late_refusal_stops_the_replacement_stream() {
        for before in [Next::Nothing, Next::Blank] {
            let mut feed = feed(Ok(1), vec![(before, Ok(2)), (Next::Frame('b'), Ok(2))]);
            assert!(matches!(feed.first(true), Err(Failure::Dark(_))));
            assert_eq!(feed.first(true), Ok(2));
            let now = Instant::now();
            assert_eq!(feed.next(FIRST, now), Ok(true));

            feed.system.refusal = Some(REFUSED.into());
            feed.system.next.push_back((Next::Frame('c'), Ok(2)));
            assert_eq!(feed.next(FIRST, now), Err(Failure::Fatal(REFUSED.into())));
            assert!(feed.last().is_none() && feed.active.is_none());
            assert_eq!(feed.system.starts, [1, 2]);
        }
    }

    #[test]
    fn an_open_capture_looks_at_the_display_once_a_second() {
        let now = Instant::now();
        let mut feed = feed(Ok(1), vec![(Next::Frame('a'), Ok(1))]);
        assert_eq!(feed.first(true), Ok(1));
        assert_eq!(feed.next(FIRST, now), Ok(true));
        feed.system.shown = Ok(2);
        let before = now + LOOK - Duration::from_millis(1);
        assert_eq!(feed.next(FIRST, before), Ok(false));
        assert_eq!(feed.next(FIRST, now + LOOK), Err(changed()));
        assert!(feed.last().is_none());
    }
}
