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
//! does not change, and tries DXGI after that one. Both stay open so GDI can
//! supply a picture when DXGI includes a pointer the viewer draws itself.
//! When Windows invalidates the duplication, for example for the lock screen,
//! a UAC prompt or Ctrl+Alt+Del, GDI takes its place at once, and DXGI gets
//! another try once a second.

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

/// GDI compares the desktop with its last bitmap to detect changes.
pub trait Bitmap {
    /// Writes a new picture in `layout` or waits up to `wait` if unchanged.
    fn grab(&mut self, wait: Duration, layout: &Nv12Layout, nv12: &mut Vec<u8>)
        -> io::Result<Grab>;

    /// The next read must give a whole picture, even on a still desktop.
    fn invalidate(&mut self);
}

/// The desktop images and mouse updates of a DXGI output.
pub trait Duplicator {
    /// Calls `accept` for each new image before converting it. None means
    /// the caller declined the image and the duplication stays open.
    fn grab(
        &mut self,
        wait: Duration,
        layout: &Nv12Layout,
        nv12: &mut Vec<u8>,
        accept: impl FnMut(Pointer) -> bool,
    ) -> io::Result<Option<Grab>>;

    /// The next picture is not early: the caller waited for its time.
    fn frame_due(&mut self) {}

    /// The latest mouse update, which can arrive without a new picture.
    fn pointer(&self) -> Pointer;
}

/// A display as Windows lists it, which a capture of it opens from.
pub trait Monitor {
    type Gdi: Bitmap;
    type Dxgi: Duplicator;

    fn target(&self) -> Target;

    /// Where the pointer shows on the desktop, or None when hidden.
    fn cursor() -> io::Result<Option<(i32, i32)>>;

    /// Opens GDI on the display of `target`.
    fn gdi(target: &Target) -> io::Result<Self::Gdi>;

    /// Opens a DXGI duplication of the display.
    fn duplicate(&self) -> io::Result<Self::Dxgi>;
}

enum Dxgi<D> {
    AfterFirst,
    RetryAt(Instant),
    Open(D),
}

#[derive(Default)]
struct Pixels {
    nv12: Vec<u8>,
    /// None for GDI. A later mouse update cannot remove a pointer from
    /// pixels that DXGI already supplied.
    dxgi: Option<Pointer>,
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
    gdi: M::Gdi,
    dxgi: Dxgi<M::Dxgi>,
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
        let gdi = M::gdi(&target)?;
        Ok(Self {
            target,
            layout,
            gdi,
            dxgi: Dxgi::AfterFirst,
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
        self.gdi = M::gdi(&self.target)?;
        self.dxgi = Dxgi::AfterFirst;
        self.last = None;
        Ok(())
    }

    /// Whether DXGI is due for a try.
    pub fn dxgi_due(&self, now: Instant) -> bool {
        match self.dxgi {
            Dxgi::AfterFirst => self.last.is_some(),
            Dxgi::RetryAt(at) => now >= at,
            Dxgi::Open(_) => false,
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
            self.dxgi = match display.duplicate() {
                Ok(dxgi) => Dxgi::Open(dxgi),
                Err(err) => {
                    if matches!(self.dxgi, Dxgi::AfterFirst) {
                        eprintln!("{err}; capturing through GDI");
                    }
                    Dxgi::RetryAt(now + DXGI_RETRY)
                }
            };
        }
        true
    }

    /// The caller already waited for the next image.
    pub fn frame_due(&mut self) {
        if let Dxgi::Open(dxgi) = &mut self.dxgi {
            dxgi.frame_due();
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
        let (grab, source) = self.read(deadline, with_pointer)?;
        let frame = |nv12| Frame {
            target: &self.target,
            layout: self.layout,
            nv12,
            pointer: source.unwrap_or(Pointer::Separate),
        };
        match grab {
            Grab::Frame { shown_us, convert } => {
                let pixels = self.last.get_or_insert_default();
                mem::swap(&mut pixels.nv12, &mut self.scratch);
                pixels.dxgi = source;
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

    fn read(
        &mut self,
        deadline: Instant,
        with_pointer: bool,
    ) -> io::Result<(Grab, Option<Pointer>)> {
        let left = || deadline.saturating_duration_since(Instant::now());
        let (layout, nv12) = (&self.layout, &mut self.scratch);
        if let Dxgi::Open(dxgi) = &mut self.dxgi {
            let cached = self.last.as_ref().and_then(|pixels| pixels.dxgi);
            // While GDI supplies the pictures it also does the waiting.
            let wait = if cached.is_some() {
                left()
            } else {
                Duration::ZERO
            };
            let wanted = |pointer| with_pointer || pointer == Pointer::Separate;
            let mut source = None;
            let grab = dxgi.grab(wait, layout, nv12, |pointer| {
                let pointer = self.target.pointer::<M>(pointer);
                source = Some(pointer);
                wanted(pointer)
            });
            match grab {
                Ok(Some(grab @ Grab::Frame { .. })) => {
                    // GDI can see the same bitmap next time, even though
                    // the cached picture has changed in between.
                    self.gdi.invalidate();
                    return Ok((grab, source));
                }
                Ok(Some(Grab::Unchanged)) if cached.is_some_and(wanted) => {
                    return Ok((Grab::Unchanged, Some(dxgi.pointer())));
                }
                Ok(Some(Grab::Resized)) if cached.is_some() => return Ok((Grab::Resized, None)),
                Ok(None | Some(Grab::Unchanged)) => {}
                Ok(Some(Grab::Resized)) | Err(_) => {
                    if let (Err(err), Some(_)) = (grab, cached) {
                        eprintln!("DXGI capture ended ({err}); capturing through GDI");
                    }
                    self.dxgi = Dxgi::RetryAt(Instant::now() + DXGI_RETRY);
                }
            }
        }
        Ok((self.gdi.grab(left(), layout, nv12)?, None))
    }
}

impl Target {
    /// A hidden pointer and one on another display both look like a
    /// pointer in the image to DXGI. Check its position when the image
    /// arrives, since it can move before the picture is used again.
    fn pointer<M: Monitor>(&self, reported: Pointer) -> Pointer {
        if reported == Pointer::Separate {
            return reported;
        }
        let (x, y) = match M::cursor() {
            Ok(Some(position)) => position,
            Ok(None) => return Pointer::Separate,
            // A failed query cannot rule out a pointer in this picture.
            Err(_) => return reported,
        };
        let (left, top) = self.origin;
        let (width, height) = self.size;
        if (0..width as i32).contains(&(x - left)) && (0..height as i32).contains(&(y - top)) {
            reported
        } else {
            Pointer::Separate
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
        cursor: Option<(i32, i32)>,
        opened: Vec<Way>,
        converted: Vec<u8>,
    }

    thread_local!(static SCRIPT: RefCell<Script> = RefCell::default());

    impl Way {
        fn answer(self, wait: Duration) -> Answer {
            SCRIPT.with_borrow_mut(|script| {
                script.asked.push(Asked { way: self, wait });
                let answers = match self {
                    Way::Gdi => &mut script.gdi,
                    Way::Dxgi => &mut script.dxgi,
                };
                answers.pop_front().expect("an answer for each read")
            })
        }
    }

    impl Answer {
        fn write(self, layout: &Nv12Layout, nv12: &mut Vec<u8>) -> io::Result<Grab> {
            // Every read can leave a part of a picture behind.
            nv12.clear();
            nv12.resize(layout.buffer_len(), 0xff);
            match self {
                Answer::Picture(shade) => {
                    SCRIPT.with_borrow_mut(|script| script.converted.push(shade));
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
        }
    }

    struct Gdi {
        last: Option<u8>,
    }

    impl Bitmap for Gdi {
        fn grab(
            &mut self,
            wait: Duration,
            layout: &Nv12Layout,
            nv12: &mut Vec<u8>,
        ) -> io::Result<Grab> {
            let answer = Way::Gdi.answer(wait);
            if let Answer::Picture(shade) = answer {
                if self.last.replace(shade) == Some(shade) {
                    return Ok(Grab::Unchanged);
                }
            }
            answer.write(layout, nv12)
        }

        fn invalidate(&mut self) {
            self.last = None;
        }
    }

    impl Duplicator for Way {
        fn pointer(&self) -> Pointer {
            SCRIPT.with_borrow(|script| script.pointer)
        }

        fn grab(
            &mut self,
            wait: Duration,
            layout: &Nv12Layout,
            nv12: &mut Vec<u8>,
            mut accept: impl FnMut(Pointer) -> bool,
        ) -> io::Result<Option<Grab>> {
            let answer = self.answer(wait);
            if matches!(answer, Answer::Picture(_)) && !accept(self.pointer()) {
                return Ok(None);
            }
            answer.write(layout, nv12).map(Some)
        }
    }

    struct Display {
        target: Target,
        /// Whether DXGI opens for it.
        duplicates: bool,
    }

    impl Monitor for Display {
        type Gdi = Gdi;
        type Dxgi = Way;

        fn target(&self) -> Target {
            self.target.clone()
        }

        fn cursor() -> io::Result<Option<(i32, i32)>> {
            Ok(SCRIPT.with_borrow(|script| script.cursor))
        }

        fn gdi(_: &Target) -> io::Result<Gdi> {
            SCRIPT.with_borrow_mut(|script| script.opened.push(Way::Gdi));
            Ok(Gdi { last: None })
        }

        fn duplicate(&self) -> io::Result<Way> {
            if self.duplicates {
                SCRIPT.with_borrow_mut(|script| script.opened.push(Way::Dxgi));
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
        desktop.dxgi = Dxgi::RetryAt(Instant::now());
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
    fn a_pointer_in_the_picture_never_reopens_capture() {
        let mut desktop = open(&first());
        pass(&mut desktop, [Answer::Picture(1)], []);
        assert!(desktop.try_dxgi(&first()));
        asked();
        SCRIPT.with_borrow_mut(|script| script.cursor = Some((0, 0)));

        // GDI sees the same bitmap each time it takes over. The DXGI
        // picture between the two reads must still be replaced.
        for pointer in [Pointer::Unknown, Pointer::InFrame] {
            let from_gdi = without_pointer(&mut desktop, pointer, Answer::Picture(2), Some(3));
            assert_eq!(from_gdi, 3);
            assert_eq!(ways(), [Way::Dxgi, Way::Gdi]);
            assert!(!desktop.dxgi_due(Instant::now() + DXGI_RETRY));

            // The same duplication is polled on the next pass, even
            // while GDI still has the same picture.
            SCRIPT.with_borrow_mut(|script| {
                script.dxgi.push_back(Answer::Picture(2));
                script.gdi.push_back(Answer::Picture(3));
            });
            let Pass::Unchanged(Some(frame)) = desktop.next(Instant::now(), false).unwrap() else {
                panic!("expected the cached GDI picture");
            };
            assert_eq!(frame.nv12()[0], 3);
            assert_eq!(ways(), [Way::Dxgi, Way::Gdi]);

            let clean = Answer::Picture(4);
            assert_eq!(
                without_pointer(&mut desktop, Pointer::Separate, clean, None),
                4
            );
            assert_eq!(ways(), [Way::Dxgi]);
        }
        SCRIPT.with_borrow(|script| {
            assert_eq!(script.opened, [Way::Gdi, Way::Dxgi]);
            assert_eq!(script.converted, [1, 3, 4, 3, 4]);
        });
    }

    #[test]
    fn a_hidden_pointer_or_one_on_another_display_keeps_dxgi() {
        let second = display("DISPLAY2", (-32, 16), (32, 16));
        let mut desktop = open(&second);
        pass(&mut desktop, [Answer::Picture(1)], []);
        assert!(desktop.try_dxgi(&second));
        asked();
        for cursor in [
            None,
            Some((0, 16)),
            Some((-33, 16)),
            Some((-1, 15)),
            Some((-1, 32)),
        ] {
            SCRIPT.with_borrow_mut(|script| script.cursor = cursor);
            for pointer in [Pointer::InFrame, Pointer::Unknown] {
                assert_eq!(
                    without_pointer(&mut desktop, pointer, Answer::Picture(2), None),
                    2
                );
                assert_eq!(ways(), [Way::Dxgi]);
            }
        }
        SCRIPT.with_borrow_mut(|script| script.cursor = Some((-1, 31)));
        assert_eq!(
            without_pointer(&mut desktop, Pointer::InFrame, Answer::Picture(3), Some(4)),
            4
        );
        assert_eq!(ways(), [Way::Dxgi, Way::Gdi]);
    }

    #[test]
    fn a_mouse_update_cannot_clear_the_pointer_from_cached_pixels() {
        let mut desktop = open(&first());
        pass(&mut desktop, [Answer::Picture(1)], []);
        assert!(desktop.try_dxgi(&first()));
        SCRIPT.with_borrow_mut(|script| {
            script.cursor = Some((0, 0));
            script.pointer = Pointer::InFrame;
        });
        assert_eq!(pass(&mut desktop, [], [Answer::Picture(2)]), Got::Fresh(2));
        asked();

        // The viewer takes over on a still desktop, after the pointer left.
        SCRIPT.with_borrow_mut(|script| script.cursor = None);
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
