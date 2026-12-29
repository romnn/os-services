//! The capture of one display of a Windows computer, through DXGI desktop
//! duplication or through GDI, and its recovery between them. The way through
//! a KVM (`video::ram`) and the direct connection share it. `video::ram::dxgi`
//! has the two ways to read a display, so the recovery here is tested on every
//! system.
//!
//! A capture reads one display, at one place. It changes how it reads the pixels,
//! never which display, so a picture stays with the geometry it is read by.
//!
//! It starts on GDI, which delivers a full first picture even of a desktop that
//! does not change, and tries DXGI after that one. GDI goes on until DXGI has
//! given a picture. When Windows invalidates the duplication, for example for the
//! lock screen, a UAC prompt or Ctrl+Alt+Del, GDI takes its place at once, and
//! DXGI gets another try once a second.

use crate::video::nv12::Nv12Layout;
use std::{
    io, mem,
    time::{Duration, Instant},
};

/// How long capture stays on GDI before it tries DXGI again.
/// On the secure desktop the attempt fails at once.
const DXGI_RETRY: Duration = Duration::from_secs(1);

/// The display that a capture reads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Target {
    /// The GDI device name.
    pub name: String,
    /// Its place in the desktop.
    pub origin: (i32, i32),
    pub size: (usize, usize),
}

/// What one read of a display got.
pub enum Grab {
    /// A new picture is in the NV12 buffer. The screen showed it at `shown_us` on
    /// the clock of `video::clock`, and converting it took `convert`.
    Frame { shown_us: u64, convert: Duration },
    /// The desktop did not change.
    Unchanged,
    /// The desktop no longer has the size of the display.
    Resized,
}

/// Where Windows draws the pointer. A new duplication need not have reported
/// its first mouse update yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pointer {
    #[default]
    Unknown,
    Separate,
    InFrame,
}

/// One way to read the pixels of a display.
pub trait Grabber {
    /// Waits up to `wait` for a new picture and writes it into `nv12` in
    /// `layout`. DXGI also fails when Windows invalidates the duplication.
    /// Without a `Grab::Frame`, `nv12` can hold a part of one.
    fn grab(&mut self, wait: Duration, layout: &Nv12Layout, nv12: &mut Vec<u8>)
        -> io::Result<Grab>;

    /// The next picture is not early: the caller waited for its time.
    fn frame_due(&mut self) {}

    /// The latest mouse update, which can arrive without a new picture.
    fn pointer(&self) -> Pointer {
        Pointer::Separate
    }
}

/// A display as Windows lists it, which a capture of it opens from.
pub trait Monitor {
    type Gdi: Grabber;
    type Dxgi: Grabber;

    fn target(&self) -> Target;

    /// Opens GDI on the display of `target`.
    fn gdi(target: &Target) -> io::Result<Self::Gdi>;

    /// Opens a DXGI duplication of the display.
    fn duplicate(&self) -> io::Result<Self::Dxgi>;
}

/// How a capture reads its display.
enum Capture<G, D> {
    Gdi { gdi: G, retry: Retry<D> },
    Dxgi(D),
}

/// When DXGI gets a try while GDI reads.
enum Retry<D> {
    /// After the first picture.
    AfterFirst,
    At(Instant),
    /// Now: this duplication has no picture yet.
    Trying(D),
}

impl<G, D> Capture<G, D> {
    fn first(gdi: G) -> Self {
        let retry = Retry::AfterFirst;
        Self::Gdi { gdi, retry }
    }
}

#[derive(Default)]
struct Pixels {
    nv12: Vec<u8>,
    /// A later mouse update cannot remove a pointer from these pixels.
    pointer: Pointer,
}

/// The last picture of a capture, with what it takes to read it.
pub struct Frame<'a> {
    target: &'a Target,
    layout: Nv12Layout,
    nv12: &'a mut [u8],
    /// The latest mouse update tells the compositor whether to draw.
    pointer: Pointer,
}

impl Frame<'_> {
    pub fn layout(&self) -> Nv12Layout {
        self.layout
    }

    /// The picture without a pointer of ours.
    pub fn nv12(&self) -> &[u8] {
        self.nv12
    }
}

#[cfg(windows)]
impl Frame<'_> {
    pub fn target(&self) -> &Target {
        self.target
    }

    /// Hands `use_pixels` the picture with the pointer in it, as
    /// `CursorCompositor::draw` does.
    /// A picture that Windows drew the pointer into is handed on as it is.
    pub fn draw<R>(
        &mut self,
        cursor: &mut crate::video::ram::cursor::CursorCompositor,
        fresh: bool,
        use_pixels: impl FnOnce(&[u8]) -> R,
    ) -> io::Result<Option<R>> {
        if self.pointer == Pointer::InFrame {
            if fresh {
                cursor.invalidate();
            }
            return Ok(fresh.then(|| use_pixels(self.nv12)));
        }
        let (layout, origin) = (self.layout(), self.target.origin);
        cursor.draw(fresh, layout, origin, self.nv12, use_pixels)
    }
}

/// What one pass of a capture got.
pub enum Pass<'a> {
    /// A new picture of the desktop, with the times of its `Grab::Frame`.
    Fresh {
        frame: Frame<'a>,
        shown_us: u64,
        convert: Duration,
    },
    /// The desktop did not change.
    /// None before the first picture.
    Unchanged(Option<Frame<'a>>),
    /// The display is no longer the one that this capture reads.
    Changed,
}

/// An open capture of one display into one encoder layout.
pub struct Desktop<M: Monitor> {
    target: Target,
    layout: Nv12Layout,
    capture: Capture<M::Gdi, M::Dxgi>,
    /// The last picture, of `target` in `layout`.
    /// The pointer is drawn on it, and an idle desktop sends it again.
    last: Option<Pixels>,
    /// A picture is converted here, and takes the place of the last one once it
    /// is whole.
    scratch: Vec<u8>,
}

impl<M: Monitor> Desktop<M> {
    /// Captures the display, starting on GDI.
    pub fn open(display: &M, layout: Nv12Layout) -> io::Result<Self> {
        let target = display.target();
        let capture = Capture::first(M::gdi(&target)?);
        Ok(Self {
            target,
            layout,
            capture,
            last: None,
            scratch: Vec::new(),
        })
    }

    #[cfg(windows)]
    pub fn target(&self) -> &Target {
        &self.target
    }

    /// The encoder changed, and the last picture can have another layout.
    pub fn set_layout(&mut self, layout: Nv12Layout) {
        self.layout = layout;
        self.last = None;
    }

    /// Starts again on GDI, whose first picture is a whole one: a new encoder
    /// stream needs a current picture even of a desktop that does not change.
    pub fn restart(&mut self) -> io::Result<()> {
        self.capture = Capture::first(M::gdi(&self.target)?);
        self.last = None;
        Ok(())
    }

    /// Whether DXGI is due for a try.
    pub fn dxgi_due(&self, now: Instant) -> bool {
        match &self.capture {
            Capture::Gdi { retry, .. } => match retry {
                Retry::AfterFirst => self.last.is_some(),
                Retry::At(at) => now >= *at,
                Retry::Trying(_) => false,
            },
            Capture::Dxgi(_) => false,
        }
    }

    /// Tries DXGI on `display`, as Windows lists it now, if that is due. False when
    /// that is not the display of this capture.
    pub fn try_dxgi(&mut self, display: &M) -> bool {
        if display.target() != self.target {
            return false;
        }
        let now = Instant::now();
        if self.dxgi_due(now) {
            if let Capture::Gdi { retry, .. } = &mut self.capture {
                *retry = match display.duplicate() {
                    Ok(dxgi) => Retry::Trying(dxgi),
                    Err(err) => {
                        // During a lock screen, each further try fails.
                        if matches!(retry, Retry::AfterFirst) {
                            eprintln!("{err}; capturing through GDI");
                        }
                        Retry::At(now + DXGI_RETRY)
                    }
                };
            }
        }
        true
    }

    /// The next image of the display is not early: the caller waited for its
    /// time.
    pub fn frame_due(&mut self) {
        match &mut self.capture {
            Capture::Dxgi(dxgi)
            | Capture::Gdi {
                retry: Retry::Trying(dxgi),
                ..
            } => dxgi.frame_due(),
            Capture::Gdi { .. } => {}
        }
    }

    /// Reads the display once, waiting at most until `deadline` for a change.
    /// When the viewer draws the pointer, only pixels without it may go out.
    pub fn next(&mut self, deadline: Instant, with_pointer: bool) -> io::Result<Pass<'_>> {
        let (width, height) = self.target.size;
        // Encoders take even sizes, so an odd display loses its last row or column.
        if (self.layout.width, self.layout.height) != (width & !1, height & !1) {
            return Err(io::Error::other(format!(
                "the encoder takes {}x{}, and the display is {width}x{height}",
                self.layout.width, self.layout.height
            )));
        }
        let grab = self.read(deadline, with_pointer)?;
        let pointer = match &self.capture {
            Capture::Dxgi(dxgi) => dxgi.pointer(),
            Capture::Gdi { .. } => Pointer::Separate,
        };
        let frame = |nv12| Frame {
            target: &self.target,
            layout: self.layout,
            nv12,
            pointer,
        };
        match grab {
            Grab::Frame { shown_us, convert } => {
                let pixels = self.last.get_or_insert_default();
                mem::swap(&mut pixels.nv12, &mut self.scratch);
                pixels.pointer = pointer;
                Ok(Pass::Fresh {
                    frame: frame(&mut pixels.nv12),
                    shown_us,
                    convert,
                })
            }
            Grab::Unchanged => Ok(Pass::Unchanged(
                self.last.as_mut().map(|pixels| frame(&mut pixels.nv12)),
            )),
            Grab::Resized => Ok(Pass::Changed),
        }
    }

    fn read(&mut self, deadline: Instant, with_pointer: bool) -> io::Result<Grab> {
        let left = || deadline.saturating_duration_since(Instant::now());
        let (layout, nv12) = (&self.layout, &mut self.scratch);
        let mut duplicate = |dxgi: &mut M::Dxgi, wait| {
            let grab = dxgi.grab(wait, layout, nv12)?;
            let pointer = match grab {
                Grab::Frame { .. } => dxgi.pointer(),
                Grab::Unchanged => self.last.as_ref().map_or(Pointer::Separate, |p| p.pointer),
                Grab::Resized => return Ok(grab),
            };
            if !with_pointer && pointer != Pointer::Separate {
                return Err(io::Error::other("DXGI may include the pointer"));
            }
            Ok(grab)
        };
        let lost = match &mut self.capture {
            Capture::Dxgi(dxgi) => match duplicate(dxgi, left()) {
                Ok(grab) => return Ok(grab),
                Err(err) => err,
            },
            Capture::Gdi { gdi, retry } => {
                if let Retry::Trying(dxgi) = retry {
                    // GDI has the time to wait.
                    match duplicate(dxgi, Duration::ZERO) {
                        Ok(Grab::Unchanged) => {}
                        Ok(grab @ Grab::Frame { .. }) => {
                            self.promote();
                            return Ok(grab);
                        }
                        Ok(Grab::Resized) | Err(_) => {
                            *retry = Retry::At(Instant::now() + DXGI_RETRY)
                        }
                    }
                }
                return gdi.grab(left(), layout, nv12);
            }
        };
        eprintln!(
            "DXGI capture ended ({lost}); capturing through GDI and trying DXGI again every second"
        );
        let gdi = M::gdi(&self.target)?;
        let retry = Retry::At(Instant::now() + DXGI_RETRY);
        self.capture = Capture::Gdi { gdi, retry };
        self.read(deadline, with_pointer)
    }

    /// Ends GDI, since the duplication beside it works.
    fn promote(&mut self) {
        if let Capture::Gdi { retry, .. } = &mut self.capture {
            if let Retry::Trying(dxgi) = mem::replace(retry, Retry::AfterFirst) {
                eprintln!("DXGI capture took over from GDI");
                self.capture = Capture::Dxgi(dxgi);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::VecDeque, thread};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Way {
        Gdi,
        Dxgi,
    }

    /// What a read of a display answers.
    enum Answer {
        /// A picture of one shade.
        Picture(u8),
        Unchanged,
        Resized,
        /// Windows invalidated the duplication, or the conversion fails.
        Failed,
    }

    /// A read that the capture asked for.
    #[derive(Debug, PartialEq)]
    struct Asked {
        way: Way,
        wait: Duration,
    }

    /// The answers that the reads get in turn, and what was asked.
    #[derive(Default)]
    struct Script {
        gdi: VecDeque<Answer>,
        dxgi: VecDeque<Answer>,
        asked: Vec<Asked>,
        pointer: Pointer,
    }

    thread_local!(static SCRIPT: RefCell<Script> = RefCell::default());

    impl Grabber for Way {
        fn pointer(&self) -> Pointer {
            SCRIPT.with_borrow(|script| script.pointer)
        }

        fn grab(
            &mut self,
            wait: Duration,
            layout: &Nv12Layout,
            nv12: &mut Vec<u8>,
        ) -> io::Result<Grab> {
            let way = *self;
            SCRIPT.with_borrow_mut(|script| {
                script.asked.push(Asked { way, wait });
                let answers = match way {
                    Way::Gdi => &mut script.gdi,
                    Way::Dxgi => &mut script.dxgi,
                };
                // Every read can leave a part of a picture behind.
                nv12.clear();
                nv12.resize(layout.buffer_len(), 0xff);
                match answers.pop_front().expect("an answer for each read") {
                    Answer::Picture(shade) => {
                        nv12.fill(shade);
                        Ok(Grab::Frame {
                            shown_us: shade.into(),
                            convert: Duration::ZERO,
                        })
                    }
                    Answer::Unchanged => Ok(Grab::Unchanged),
                    Answer::Resized => Ok(Grab::Resized),
                    Answer::Failed => Err(io::Error::other("no picture")),
                }
            })
        }
    }

    struct Display {
        target: Target,
        /// Whether DXGI opens for it.
        duplicates: bool,
    }

    impl Monitor for Display {
        type Gdi = Way;
        type Dxgi = Way;

        fn target(&self) -> Target {
            self.target.clone()
        }

        fn gdi(_: &Target) -> io::Result<Way> {
            Ok(Way::Gdi)
        }

        fn duplicate(&self) -> io::Result<Way> {
            if self.duplicates {
                Ok(Way::Dxgi)
            } else {
                Err(io::Error::other("DXGI duplication failed"))
            }
        }
    }

    fn display(name: &str, origin: (i32, i32), size: (usize, usize)) -> Display {
        let name = name.into();
        Display {
            target: Target { name, origin, size },
            duplicates: true,
        }
    }

    fn first() -> Display {
        display("DISPLAY1", (0, 0), (32, 16))
    }

    fn without_dxgi() -> Display {
        Display {
            duplicates: false,
            ..first()
        }
    }

    fn layout(width: usize, height: usize, stride: usize) -> Nv12Layout {
        Nv12Layout {
            width,
            height,
            y_stride: stride,
            uv_offset: stride * height,
            uv_stride: stride,
        }
    }

    fn open(display: &Display) -> Desktop<Display> {
        Desktop::open(display, layout(32, 16, 32)).unwrap()
    }

    /// A pass, with the shade of its picture.
    #[derive(Debug, PartialEq)]
    enum Got {
        Fresh(u8),
        Unchanged(Option<u8>),
        Changed,
    }

    /// The shade of a picture, which carries the display and the layout that it
    /// is read by.
    fn shade(frame: &Frame, target: &Target) -> u8 {
        assert_eq!(frame.target, target);
        assert_eq!(frame.nv12().len(), frame.layout().buffer_len());
        frame.nv12()[0]
    }

    /// One pass with these answers, which it has to use up unless it fails.
    fn pass_until(
        desktop: &mut Desktop<Display>,
        deadline: Instant,
        gdi: impl IntoIterator<Item = Answer>,
        dxgi: impl IntoIterator<Item = Answer>,
    ) -> io::Result<Got> {
        SCRIPT.with_borrow_mut(|script| {
            script.gdi.extend(gdi);
            script.dxgi.extend(dxgi);
        });
        let target = desktop.target.clone();
        let got = match desktop.next(deadline, true)? {
            Pass::Fresh {
                frame,
                shown_us,
                convert,
            } => {
                assert_eq!(convert, Duration::ZERO);
                let shade = shade(&frame, &target);
                assert_eq!(shown_us, u64::from(shade));
                Got::Fresh(shade)
            }
            Pass::Unchanged(frame) => Got::Unchanged(frame.map(|frame| shade(&frame, &target))),
            Pass::Changed => Got::Changed,
        };
        SCRIPT.with_borrow(|script| {
            assert!(script.gdi.is_empty() && script.dxgi.is_empty());
        });
        Ok(got)
    }

    fn pass(
        desktop: &mut Desktop<Display>,
        gdi: impl IntoIterator<Item = Answer>,
        dxgi: impl IntoIterator<Item = Answer>,
    ) -> Got {
        pass_until(desktop, Instant::now(), gdi, dxgi).unwrap()
    }

    fn asked() -> Vec<Asked> {
        SCRIPT.with_borrow_mut(|script| mem::take(&mut script.asked))
    }

    fn ways() -> Vec<Way> {
        asked().into_iter().map(|asked| asked.way).collect()
    }

    #[test]
    fn another_display_ends_the_capture_before_anything_is_read() {
        let mut desktop = open(&first());
        assert_eq!(pass(&mut desktop, [Answer::Picture(1)], []), Got::Fresh(1));
        asked();

        // Another size, turned, moved, and another display of the same size.
        for other in [
            display("DISPLAY1", (0, 0), (64, 32)),
            display("DISPLAY1", (0, 0), (16, 32)),
            display("DISPLAY1", (32, 0), (32, 16)),
            display("DISPLAY2", (0, 0), (32, 16)),
        ] {
            assert!(!desktop.try_dxgi(&other));
            assert_eq!(&desktop.target, &first().target);
        }
        assert_eq!(asked(), []);
        // DXGI is still due for the display of this capture.
        assert!(desktop.dxgi_due(Instant::now()));

        // What the pictures come from can find that the size changed.
        assert_eq!(pass(&mut desktop, [Answer::Resized], []), Got::Changed);
        assert!(desktop.try_dxgi(&first()));
        pass(&mut desktop, [], [Answer::Picture(2)]);
        assert_eq!(pass(&mut desktop, [], [Answer::Resized]), Got::Changed);
    }

    #[test]
    fn a_picture_is_reused_only_in_the_layout_it_was_read_into() {
        let odd = display("DISPLAY1", (0, 0), (33, 17));
        let mut desktop = open(&odd);
        assert_eq!(pass(&mut desktop, [Answer::Picture(1)], []), Got::Fresh(1));
        let kept = Got::Unchanged(Some(1));
        assert_eq!(pass(&mut desktop, [Answer::Unchanged], []), kept);

        desktop.set_layout(layout(32, 16, 48));
        let none = Got::Unchanged(None);
        assert_eq!(pass(&mut desktop, [Answer::Unchanged], []), none);
        asked();

        // A display that was turned has its sides swapped, and nothing is read
        // into a layout that is not its own.
        desktop.set_layout(layout(16, 32, 32));
        assert!(pass_until(&mut desktop, Instant::now(), [], []).is_err());
        assert_eq!(asked(), []);
    }

    /// A capture on GDI, after DXGI did not open for its display.
    fn on_gdi() -> Desktop<Display> {
        let mut desktop = open(&first());
        assert!(!desktop.dxgi_due(Instant::now()));
        assert_eq!(pass(&mut desktop, [Answer::Picture(1)], []), Got::Fresh(1));
        assert!(desktop.dxgi_due(Instant::now()));
        assert!(desktop.try_dxgi(&without_dxgi()));
        assert!(!desktop.dxgi_due(Instant::now()));
        assert!(desktop.dxgi_due(Instant::now() + DXGI_RETRY));
        asked();
        desktop
    }

    #[test]
    fn a_duplication_without_a_picture_does_not_take_gdi_away() {
        let mut desktop = on_gdi();
        let kept = || Got::Unchanged(Some(1));
        for failure in [Answer::Failed, Answer::Resized] {
            force_retry(&mut desktop);
            assert!(desktop.try_dxgi(&first()));
            desktop.frame_due();
            // It has no image yet.
            let got = pass(&mut desktop, [Answer::Unchanged], [Answer::Unchanged]);
            assert_eq!(got, kept());
            assert_eq!(ways(), [Way::Dxgi, Way::Gdi]);
            assert!(!desktop.dxgi_due(Instant::now() + DXGI_RETRY));
            // What the failed read left behind is not the picture.
            let got = pass(&mut desktop, [Answer::Unchanged], [failure]);
            assert_eq!(got, kept());
            assert!(!desktop.dxgi_due(Instant::now()));
            assert!(desktop.dxgi_due(Instant::now() + DXGI_RETRY));
            asked();
        }
        assert_eq!(pass(&mut desktop, [Answer::Picture(2)], []), Got::Fresh(2));
    }

    /// Makes DXGI due without the wait for it.
    fn force_retry(desktop: &mut Desktop<Display>) {
        if let Capture::Gdi { retry, .. } = &mut desktop.capture {
            *retry = Retry::At(Instant::now());
        }
    }

    #[test]
    fn gdi_takes_the_place_of_a_lost_duplication_in_the_same_pass() {
        let mut desktop = on_gdi();
        force_retry(&mut desktop);
        assert!(desktop.try_dxgi(&first()));
        assert_eq!(pass(&mut desktop, [], [Answer::Picture(2)]), Got::Fresh(2));
        asked();
        let got = pass(&mut desktop, [Answer::Picture(3)], [Answer::Failed]);
        assert_eq!(got, Got::Fresh(3));
        assert_eq!(ways(), [Way::Dxgi, Way::Gdi]);
        assert!(!desktop.dxgi_due(Instant::now()));
        assert!(desktop.dxgi_due(Instant::now() + DXGI_RETRY));
    }

    /// One pass for a viewer that draws its own pointer.
    fn without_pointer(
        desktop: &mut Desktop<Display>,
        pointer: Pointer,
        dxgi: Answer,
        gdi: Option<u8>,
    ) -> u8 {
        SCRIPT.with_borrow_mut(|script| {
            script.pointer = pointer;
            script.dxgi.push_back(dxgi);
            script.gdi.extend(gdi.map(Answer::Picture));
        });
        let Pass::Fresh { frame, .. } = desktop.next(Instant::now(), false).unwrap() else {
            panic!("expected a fresh picture");
        };
        assert_eq!(frame.pointer, Pointer::Separate);
        frame.nv12()[0]
    }

    #[test]
    fn a_viewer_that_draws_the_pointer_gets_only_clean_pixels() {
        let mut desktop = open(&first());
        pass(&mut desktop, [Answer::Picture(1)], []);
        asked();

        // A trial must leave GDI in place until DXGI supplies a clean picture.
        for pointer in [Pointer::InFrame, Pointer::Unknown] {
            force_retry(&mut desktop);
            assert!(desktop.try_dxgi(&first()));
            assert_eq!(
                without_pointer(&mut desktop, pointer, Answer::Picture(2), Some(3)),
                3
            );
            assert_eq!(ways(), [Way::Dxgi, Way::Gdi]);
            assert!(!desktop.dxgi_due(Instant::now()));
        }
        force_retry(&mut desktop);
        assert!(desktop.try_dxgi(&first()));
        assert_eq!(
            without_pointer(&mut desktop, Pointer::Separate, Answer::Picture(4), None),
            4
        );
        assert_eq!(ways(), [Way::Dxgi]);

        // Windows can start drawing the pointer after DXGI has taken over.
        assert_eq!(
            without_pointer(&mut desktop, Pointer::InFrame, Answer::Picture(5), Some(6)),
            6
        );
        assert_eq!(ways(), [Way::Dxgi, Way::Gdi]);
    }

    #[test]
    fn a_mouse_update_cannot_clear_the_pointer_from_cached_pixels() {
        let mut desktop = open(&first());
        pass(&mut desktop, [Answer::Picture(1)], []);
        assert!(desktop.try_dxgi(&first()));
        SCRIPT.with_borrow_mut(|script| script.pointer = Pointer::InFrame);
        assert_eq!(pass(&mut desktop, [], [Answer::Picture(2)]), Got::Fresh(2));
        asked();

        // The viewer takes over on a still desktop.
        assert_eq!(
            without_pointer(&mut desktop, Pointer::Separate, Answer::Unchanged, Some(3)),
            3
        );
        assert_eq!(ways(), [Way::Dxgi, Way::Gdi]);
    }

    #[test]
    fn a_new_stream_starts_with_a_whole_picture() {
        let mut desktop = open(&first());
        pass(&mut desktop, [Answer::Picture(1)], []);
        assert!(desktop.try_dxgi(&first()));
        pass(&mut desktop, [], [Answer::Picture(2)]);
        desktop.restart().unwrap();
        asked();
        let got = pass(&mut desktop, [Answer::Unchanged], []);
        assert_eq!(got, Got::Unchanged(None));
        assert!(!desktop.dxgi_due(Instant::now() + DXGI_RETRY));
        assert_eq!(pass(&mut desktop, [Answer::Picture(3)], []), Got::Fresh(3));
        assert!(desktop.dxgi_due(Instant::now()));
        assert_eq!(ways(), [Way::Gdi, Way::Gdi]);
    }

    #[test]
    fn a_duplication_takes_over_once_with_its_first_picture() {
        let mut desktop = on_gdi();
        force_retry(&mut desktop);
        assert!(desktop.try_dxgi(&first()));
        assert_eq!(pass(&mut desktop, [], [Answer::Picture(3)]), Got::Fresh(3));
        // GDI is not read again.
        let got = pass(&mut desktop, [], [Answer::Unchanged]);
        assert_eq!(got, Got::Unchanged(Some(3)));
        assert_eq!(ways(), [Way::Dxgi, Way::Dxgi]);
        assert!(!desktop.dxgi_due(Instant::now() + DXGI_RETRY));
    }

    #[test]
    fn no_read_waits_past_the_deadline() {
        let budget = Duration::from_millis(50);
        let paced = Duration::from_millis(5);
        let mut desktop = open(&first());
        pass(&mut desktop, [Answer::Picture(1)], []);
        assert!(desktop.try_dxgi(&first()));
        asked();

        // The caller's own wait counts against the deadline.
        let deadline = Instant::now() + budget;
        thread::sleep(paced);
        let still = [Answer::Unchanged];
        pass_until(&mut desktop, deadline, still, [Answer::Unchanged]).unwrap();
        let reads = asked();
        let [trial, gdi] = reads.as_slice() else {
            panic!("{reads:?}");
        };
        assert_eq!(trial.wait, Duration::ZERO);
        assert!(gdi.wait <= budget - paced);

        // So do the reads before and after an invalidation.
        pass(&mut desktop, [], [Answer::Picture(2)]);
        asked();
        let instead = [Answer::Picture(3)];
        pass_until(&mut desktop, deadline, instead, [Answer::Failed]).unwrap();
        assert!(asked().iter().all(|read| read.wait <= budget - paced));

        // A deadline that passed leaves no wait.
        pass(&mut desktop, [Answer::Unchanged], []);
        let wait = Duration::ZERO;
        assert_eq!(
            asked(),
            [Asked {
                way: Way::Gdi,
                wait
            }]
        );
    }
}
