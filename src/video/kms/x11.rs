//! The captures under X11: copies of the X screen (`video::x11`), encoded on the
//! GPU that drew them, or on the CPU.

use super::capture::{Backend, CallbackState, KmsFailure, Pull};
use super::pace::{Pace, REST_AFTER, REST_PERIOD};
use super::refresh::DisplayWatch;
use super::software::{Pixels, SoftwareEncoder};
use super::target::{cpu_replaces_gpu, AccessUnit, Capture};
use super::{x11_nvenc::Nvenc, x11_vaapi::Vaapi};
use crate::protocol::VideoCodec;
use crate::video::{
    clock::now_us,
    display::Area,
    fit_size,
    message::Reach,
    openh264::{self, MOST_FPS},
    scene::{Scene, Scenes},
    schedule::Slot,
    x11::{Cursor, Memory, Pixmap, Screen},
};
use std::{
    cell::RefCell,
    error::Error,
    mem, ptr,
    time::{Duration, Instant},
};

/// `X11Cursor` in the native pipeline: a cursor to draw on a picture.
#[repr(C)]
pub(super) struct RawCursor {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    pixels: *const u32,
}

impl From<&Cursor<'_>> for RawCursor {
    fn from(cursor: &Cursor<'_>) -> Self {
        Self {
            x: cursor.x,
            y: cursor.y,
            width: cursor.width,
            height: cursor.height,
            pixels: cursor.pixels.as_ptr(),
        }
    }
}

extern "C" {
    fn x11_draw_cursor(pixels: *mut u8, width: i32, height: i32, cursor: *const RawCursor);
}

/// The stream that an encoder is opened for.
#[derive(Clone, Copy)]
pub(super) struct Wanted {
    pub codec: VideoCodec,
    pub framerate: i32,
    pub kbps: i32,
    pub gop: i32,
    pub max_size: (usize, usize),
}

/// An encoder on the GPU, of what a pixmap holds.
pub(super) trait PixmapEncoder {
    /// `Capture::encoder_name`.
    fn name(&self) -> String;
    /// Changes the frame rate and the bitrate and keeps the stream. False when it
    /// cannot.
    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool;
    /// Encodes the pixmap as it was copied at `captured_us`, with `cursor` on top.
    fn encode(
        &mut self,
        cursor: Option<&RawCursor>,
        captured_us: u64,
        force_idr: bool,
        state: &mut CallbackState,
    ) -> Pull;
}

/// Opens the capture of the output with this RandR name, with the encoder of the
/// GPU that draws the screen, or on the CPU if the GPU cannot encode it.
pub(super) fn open(
    output: &str,
    backend: Backend,
    wanted: Wanted,
) -> Result<Box<dyn Capture>, KmsFailure> {
    match X11Encoder::open(output, backend, wanted) {
        Ok(encoder) => return Ok(Box::new(encoder)),
        Err(failure) => cpu_replaces_gpu(failure, wanted.codec)?,
    }
    let picture = Reads::open(output, wanted.max_size)?;
    let cpu = SoftwareEncoder::new(picture, wanted.framerate, wanted.kbps)?;
    Ok(Box::new(cpu))
}

/// Opens the output, and gives the size of a stream of it.
fn open_screen(output: &str, max: (usize, usize)) -> Result<(Screen, (usize, usize)), KmsFailure> {
    let screen = made(Screen::open(None, output))?.ok_or(KmsFailure::NoScanout)?;
    let (width, height) = screen.shown().size;
    Ok((screen, fit_size((width as usize, height as usize), max)))
}

/// What opens the capture, or its failure once the log has the reason.
fn made<T>(result: Result<T, Box<dyn Error>>) -> Result<T, KmsFailure> {
    logged(result, "open").ok_or(KmsFailure::PipelineFailed)
}

/// The result, or None for an error, which the log has.
fn logged<T>(result: Result<T, Box<dyn Error>>, action: &str) -> Option<T> {
    result
        .inspect_err(|error| eprintln!("could not {action} a copy of the X screen: {error}"))
        .ok()
}

/// What a pull comes to without a copy, or None when there is one.
fn without_copy(copied: Result<bool, Box<dyn Error>>) -> Option<Pull> {
    match logged(copied, "make") {
        Some(true) => None,
        Some(false) => Some(Pull::ScanoutChanged),
        None => Some(Pull::GrabFailed),
    }
}

/// An open capture of one output of the X screen, and its encoder on the GPU.
struct X11Encoder {
    // Dropped first: it uses the pixmap.
    encoder: Box<dyn PixmapEncoder>,
    screen: Screen,
    pixmap: Pixmap,
    /// The size of the stream.
    size: (usize, usize),
    /// Where the snapshots go. None before the first one.
    memory: Option<Memory>,
    pace: Pace,
    /// When the X server last reported a change, for OpenH264 only.
    last_change: Option<Instant>,
    /// Strictly increasing timestamp of the last submitted frame.
    last_us: u64,
    scenes: RefCell<Scenes>,
}

impl X11Encoder {
    fn open(output: &str, backend: Backend, wanted: Wanted) -> Result<Self, KmsFailure> {
        let (mut screen, size) = open_screen(output, wanted.max_size)?;
        let (pixmap, encoder): (_, Box<dyn PixmapEncoder>) = match backend {
            Backend::Nvenc => {
                let pixmap = made(Pixmap::new(&screen))?;
                let encoder = Nvenc::open(&screen, &pixmap, size, wanted)?;
                screen.follow_pointer();
                (pixmap, Box::new(encoder))
            }
            Backend::Vaapi => {
                let shared = logged(Pixmap::shared(&screen), "share").flatten();
                let (pixmap, buffer) = shared.ok_or(KmsFailure::EncoderUnavailable)?;
                if !made(pixmap.copy(&mut screen))? {
                    return Err(KmsFailure::NoScanout);
                }
                screen.follow_pointer();
                (pixmap, Box::new(Vaapi::open(buffer, size, wanted)?))
            }
        };
        let name = encoder.name();
        let framerate = paced(&name, wanted.framerate);
        let last_change = (name == openh264::NAME && screen.watches_changes()).then(Instant::now);
        Ok(Self {
            encoder,
            screen,
            pixmap,
            size,
            memory: None,
            pace: Pace::new(framerate),
            last_change,
            last_us: 0,
            scenes: RefCell::default(),
        })
    }
}

/// The frame rate to copy at, which OpenH264 limits.
fn paced(name: &str, framerate: i32) -> i32 {
    if name == openh264::NAME {
        framerate.min(MOST_FPS)
    } else {
        framerate
    }
}

impl Capture for X11Encoder {
    fn size(&self) -> (usize, usize) {
        self.size
    }

    fn area(&self) -> Option<Area> {
        Some(self.screen.shown().area)
    }

    /// A change of RandR mode ends the capture. The mode cannot tell us
    /// whether the driver waits for each picture, as with G-SYNC.
    fn watch_display(&self) -> DisplayWatch {
        DisplayWatch::fixed(self.screen.shown().refresh_hz)
    }

    fn encoder_name(&self) -> String {
        self.encoder.name()
    }

    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool {
        let set = self.encoder.set_rate(framerate, kbps);
        if set {
            let framerate = paced(&self.encoder.name(), framerate);
            self.pace.set_framerate(framerate, Instant::now());
        }
        set
    }

    fn set_slot(&mut self, slot: Slot) {
        self.pace.set_slot(slot);
    }

    fn draw_pointer(&mut self, drawn: bool) {
        self.screen.set_draws_pointer(drawn);
    }

    fn next(
        &mut self,
        force_idr: bool,
        longest_wait: Duration,
        callback: &mut dyn FnMut(AccessUnit<'_>),
    ) -> Pull {
        let wait = |from, until| {
            logged(self.screen.change_between(from, until), "wait for").ok_or(Pull::GrabFailed)
        };
        let changed = match self
            .pace
            .wait(force_idr, longest_wait, self.last_change, wait)
        {
            Ok(changed) => changed,
            Err(pull) => return pull,
        };
        // At rest OpenH264 would download and encode the same picture in every slot.
        if let Some(last) = &mut self.last_change {
            let now = Instant::now();
            if changed || force_idr {
                *last = now;
            } else if now >= *last + REST_AFTER {
                self.pace.rest_until(now + REST_PERIOD);
            }
        }
        let captured_us = now_us().max(self.last_us + 1);
        if let Some(pull) = without_copy(self.pixmap.copy(&mut self.screen)) {
            return pull;
        }
        self.last_us = captured_us;
        self.screen.clear_redraw();
        let pointer = self.screen.draws_pointer();
        let seen_us = self.screen.take_change();
        let scenes = self.scenes.get_mut();
        let scene = Scene {
            changed_us: seen_us.or(scenes.last().changed_us),
            pointer,
        };
        scenes.record(captured_us, scene);
        let area = self.screen.shown().area;
        let cursor = pointer
            .then(|| self.screen.cursor((area.width, area.height)))
            .flatten();
        let cursor = cursor.as_ref().map(RawCursor::from);
        let reach = self.screen.reach();
        let mut state = CallbackState {
            callback,
            reach,
            scenes: &self.scenes,
        };
        self.encoder
            .encode(cursor.as_ref(), captured_us, force_idr, &mut state)
    }

    fn snapshot_size(&self) -> (usize, usize) {
        self.size
    }

    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>> {
        let memory = match &mut self.memory {
            Some(memory) => memory,
            none => none.insert(made(Memory::new(&self.screen, as_u32(self.size))).ok()?),
        };
        snapshot(memory, &mut self.screen, pointer)
    }
}

/// What an output shows, read into memory for the encoder on the CPU.
struct Reads {
    screen: Screen,
    memory: Memory,
    /// The last picture sent, with its cursor. Snapshots use the other buffer.
    last: Memory,
    /// The positions of the KVM's mouse that went with it.
    reach: Option<Reach>,
    /// Whether `last` was captured with the pointer; None before the first copy.
    pointer: Option<bool>,
}

impl Reads {
    fn open(output: &str, max_size: (usize, usize)) -> Result<Self, KmsFailure> {
        let (mut screen, size) = open_screen(output, max_size)?;
        screen.follow_pointer();
        let (memory, last) = made(Memory::pair(&screen, as_u32(size)))?;
        Ok(Self {
            screen,
            memory,
            last,
            reach: None,
            pointer: None,
        })
    }
}

impl Pixels for Reads {
    fn size(&self) -> (usize, usize) {
        let (width, height) = self.memory.size();
        (width as usize, height as usize)
    }

    fn area(&self) -> Option<Area> {
        Some(self.screen.shown().area)
    }

    fn watch_display(&self) -> DisplayWatch {
        DisplayWatch::fixed(self.screen.shown().refresh_hz)
    }

    fn reach(&self) -> Option<Reach> {
        self.screen.reach()
    }

    fn pointer(&self) -> bool {
        self.pointer.unwrap_or(true)
    }

    fn draw_pointer(&mut self, drawn: bool) {
        self.screen.set_draws_pointer(drawn);
    }

    fn change_between(&mut self, start: Instant, deadline: Instant) -> Result<bool, Pull> {
        logged(self.screen.change_between(start, deadline), "wait for").ok_or(Pull::GrabFailed)
    }

    fn read(&mut self) -> (Pull, &[u8]) {
        let pointer = self.screen.draws_pointer();
        if let Some(pull) = without_copy(self.memory.copy(&mut self.screen, pointer)) {
            return (pull, &[]);
        }
        self.screen.clear_redraw();
        let size = self.memory.size();
        if pointer {
            let cursor = self.screen.cursor(size);
            draw(cursor.as_ref(), self.memory.pixels(), size);
        }
        // Another monitor beside this one changes where the mouse goes, and a
        // pointer switch changes who draws it; only a picture tells the viewer.
        // The first copy has a reach even on a black screen.
        let reach = self.screen.reach();
        if self.reach == reach
            && self.pointer == Some(pointer)
            && self.last.pixels() == self.memory.pixels()
        {
            return (Pull::Idle, &[]);
        }
        self.reach = reach;
        self.pointer = Some(pointer);
        mem::swap(&mut self.memory, &mut self.last);
        (Pull::Encoded, self.last.pixels())
    }

    fn take_change(&mut self) -> Option<u64> {
        self.screen.take_change()
    }

    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>> {
        snapshot(&mut self.memory, &mut self.screen, pointer)
    }
}

/// Reads what the output shows now, with the cursor on top when `pointer` is true.
fn snapshot(memory: &mut Memory, screen: &mut Screen, pointer: bool) -> Option<Vec<u8>> {
    if without_copy(memory.copy(screen, pointer)).is_some() {
        return None;
    }
    let size = memory.size();
    if pointer {
        let cursor = screen.cursor(size);
        draw(cursor.as_ref(), memory.pixels(), size);
    }
    Some(memory.pixels().to_vec())
}

fn as_u32((width, height): (usize, usize)) -> (u32, u32) {
    (width as u32, height as u32)
}

/// Draws the cursor over XRGB8888 rows of a picture of `size`.
fn draw(cursor: Option<&Cursor<'_>>, pixels: &mut [u8], (width, height): (u32, u32)) {
    assert_eq!(pixels.len(), width as usize * height as usize * 4);
    let cursor = cursor.map(RawCursor::from);
    let cursor = cursor.as_ref().map_or(ptr::null(), ptr::from_ref);
    // SAFETY: `pixels` has the size of the picture, and the pixels of the cursor
    // outlive the call.
    unsafe { x11_draw_cursor(pixels.as_mut_ptr(), width as i32, height as i32, cursor) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{display::CaptureTarget, x11::outputs};

    /// A screen of one color in memory, which needs no X server or GPU.
    struct Frame {
        draws_pointer: bool,
        pointer: bool,
        pixels: Vec<u8>,
        /// What the next read finds: another color and when that was seen.
        next: Option<(u8, Option<u64>)>,
        seen_us: Option<u64>,
    }

    impl Frame {
        fn new() -> Self {
            Self {
                draws_pointer: true,
                pointer: true,
                pixels: vec![0; 320 * 240 * 4],
                next: None,
                seen_us: None,
            }
        }
    }

    impl Pixels for Frame {
        fn size(&self) -> (usize, usize) {
            (320, 240)
        }

        fn watch_display(&self) -> DisplayWatch {
            DisplayWatch::fixed(60)
        }

        fn pointer(&self) -> bool {
            self.pointer
        }

        fn draw_pointer(&mut self, drawn: bool) {
            self.draws_pointer = drawn;
        }

        fn change_between(&mut self, _: Instant, _: Instant) -> Result<bool, Pull> {
            Ok(false)
        }

        fn read(&mut self) -> (Pull, &[u8]) {
            let switched = self.pointer != self.draws_pointer;
            self.pointer = self.draws_pointer;
            let next = self.next.take();
            if let Some((color, seen_us)) = next {
                self.pixels.fill(color);
                self.seen_us = seen_us;
            }
            let changed = switched || next.is_some();
            let pull = if changed { Pull::Encoded } else { Pull::Idle };
            (pull, &self.pixels)
        }

        fn take_change(&mut self) -> Option<u64> {
            self.seen_us.take()
        }

        fn snapshot(&mut self, _: bool) -> Option<Vec<u8>> {
            unreachable!()
        }
    }

    #[test]
    fn a_pointer_switch_updates_the_flag_even_on_identical_pixels() {
        let mut encoder = SoftwareEncoder::new(Frame::new(), 60, 2000).unwrap();
        for drawn in [false, true, false] {
            encoder.draw_pointer(drawn);
            assert_eq!(keyframe(&mut encoder).pointer, drawn);
        }
    }

    /// The scene of a keyframe, which the encoder never declines.
    fn keyframe<P: Pixels>(encoder: &mut SoftwareEncoder<P>) -> Scene {
        let mut seen = Vec::new();
        let pull = encoder.next(true, Duration::ZERO, &mut |unit| seen.push(unit.scene));
        assert_eq!((pull, seen.len()), (Pull::Encoded, 1));
        seen[0]
    }

    #[test]
    fn only_a_picture_that_differs_has_a_moment_of_its_own() {
        let mut encoder = SoftwareEncoder::new(Frame::new(), 60, 2000).unwrap();
        let mut keyframe = |next| {
            encoder.picture.next = next;
            keyframe(&mut encoder).changed_us.unwrap()
        };
        assert_eq!(keyframe(Some((1, Some(7)))), 7);
        // A keyframe of a still screen.
        assert_eq!(keyframe(None), 7);
        assert_eq!(keyframe(Some((2, Some(9)))), 9);
        // Only the read noticed this change.
        let before = now_us();
        assert!(keyframe(Some((3, None))) >= before);
    }

    /// Ask for NVENC on an X server without it, as on a card without an
    /// encoder or when another program has taken its last session.
    #[test]
    #[ignore = "reads the X screen that DISPLAY names, on a computer without NVENC"]
    fn the_cpu_encodes_a_screen_that_nvenc_cannot() {
        let outputs = outputs().unwrap().expect("no X11 session").outputs;
        let shown = outputs.into_iter().find(|output| output.shown.is_some());
        let target = CaptureTarget::X11 {
            output: shown.expect("no monitor is on").name,
            nvidia: true,
        };
        let open = |codec| target.open(codec, 60, 5_000, 600, (3840, 2160));
        // The caller retries with H.264 only for a missing encoder.
        assert_eq!(
            open(VideoCodec::H265).map(drop),
            Err(KmsFailure::EncoderUnavailable)
        );
        let mut capture = open(VideoCodec::H264).unwrap();
        assert_eq!(capture.encoder_name(), openh264::NAME);
        let mut keyframes = 0;
        let pull = capture.next(true, Duration::ZERO, &mut |unit| {
            keyframes += usize::from(unit.keyframe);
        });
        assert_eq!((pull, keyframes), (Pull::Encoded, 1));
    }
}
