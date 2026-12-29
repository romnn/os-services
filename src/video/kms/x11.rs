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
    fit_advertised,
    message::Reach,
    openh264::{self, MOST_FPS},
    schedule::Slot,
    x11::{Cursor, Memory, Pixmap, Screen},
};
use std::{
    error::Error,
    mem, ptr, thread,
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
    let picture = Reads::open(output)?;
    let cpu = SoftwareEncoder::new(picture, wanted.framerate, wanted.kbps)?;
    if backend == Backend::Nvenc {
        Ok(Box::new(Nvidia {
            capture: Box::new(cpu),
            output: output.into(),
            wanted,
            retry: Some(Instant::now() + NVENC_RETRY),
        }))
    } else {
        Ok(Box::new(cpu))
    }
}

/// A busy NVENC and a missing one can give the same error. Opening a CUDA
/// context costs time, so try only occasionally while the CPU encodes.
const NVENC_RETRY: Duration = Duration::from_secs(30);

struct Nvidia {
    capture: Box<dyn Capture>,
    output: String,
    wanted: Wanted,
    /// None once NVENC has delivered a keyframe.
    retry: Option<Instant>,
}

impl Nvidia {
    /// Keep the CPU stream until the new encoder can start a picture sequence
    /// of the same output, in the same place and at the current rate.
    fn try_nvenc<G: Capture + 'static>(
        &mut self,
        open: impl FnOnce(&str, Wanted) -> Result<G, KmsFailure>,
        callback: &mut dyn FnMut(AccessUnit<'_>),
    ) -> Option<Pull> {
        if Instant::now() < self.retry? {
            return None;
        }
        let opened = open(&self.output, self.wanted);
        self.retry = Some(Instant::now() + NVENC_RETRY);
        let mut gpu = opened.ok()?;
        if gpu.area() != self.area()
            || gpu.size() != self.size()
            || gpu.watch_display().hz() != self.watch_display().hz()
        {
            return Some(Pull::ScanoutChanged);
        }
        let mut switched = false;
        gpu.next(true, Duration::ZERO, &mut |unit| {
            if unit.keyframe {
                callback(unit);
                switched = true;
            }
        });
        if !switched {
            return None;
        }
        eprintln!(
            "NVENC is available again, switching to {}",
            gpu.encoder_name()
        );
        self.capture = Box::new(gpu);
        self.retry = None;
        Some(Pull::Encoded)
    }
}

impl Capture for Nvidia {
    fn size(&self) -> (usize, usize) {
        self.capture.size()
    }

    fn area(&self) -> Option<Area> {
        self.capture.area()
    }

    fn watch_display(&self) -> DisplayWatch {
        self.capture.watch_display()
    }

    fn encoder_name(&self) -> String {
        self.capture.encoder_name()
    }

    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool {
        self.wanted.framerate = framerate;
        self.wanted.kbps = kbps;
        self.capture.set_rate(framerate, kbps)
    }

    fn set_slot(&mut self, slot: Slot) {
        self.capture.set_slot(slot);
    }

    fn next(
        &mut self,
        force_idr: bool,
        longest_wait: Duration,
        callback: &mut dyn FnMut(AccessUnit<'_>),
    ) -> Pull {
        let open = |output: &str, wanted| X11Encoder::open(output, Backend::Nvenc, wanted);
        self.try_nvenc(open, callback)
            .unwrap_or_else(|| self.capture.next(force_idr, longest_wait, callback))
    }

    fn snapshot_size(&self) -> (usize, usize) {
        self.capture.snapshot_size()
    }

    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>> {
        self.capture.snapshot(pointer)
    }
}

/// Opens the output, and gives the size of a stream of it.
fn open_screen(output: &str) -> Result<(Screen, (usize, usize)), KmsFailure> {
    let screen = made(Screen::open(None, output))?.ok_or(KmsFailure::NoScanout)?;
    let (width, height) = screen.shown().size;
    Ok((screen, fit_advertised((width as usize, height as usize))))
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
}

impl X11Encoder {
    fn open(output: &str, backend: Backend, wanted: Wanted) -> Result<Self, KmsFailure> {
        let (mut screen, size) = open_screen(output)?;
        let (pixmap, encoder): (_, Box<dyn PixmapEncoder>) = match backend {
            Backend::Nvenc => {
                let pixmap = made(Pixmap::new(&screen))?;
                let encoder = Nvenc::open(&screen, &pixmap, size, wanted)?;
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

    fn next(
        &mut self,
        force_idr: bool,
        longest_wait: Duration,
        callback: &mut dyn FnMut(AccessUnit<'_>),
    ) -> Pull {
        let refresh_hz = self.screen.shown().refresh_hz;
        // On displays above 60 Hz, discarding damage up to `from` drops
        // refreshes whenever the target frame rate is below the display rate,
        // quantizing or timing out intermediate steps.
        let keep_early = refresh_hz > 60 && refresh_hz > self.pace.framerate() as u32;
        let wait = |from: Instant, until| {
            let changed = if keep_early {
                thread::sleep(from.saturating_duration_since(Instant::now()));
                self.screen.change_by(until)
            } else {
                self.screen.change_between(from, until)
            };
            logged(changed, "wait for").ok_or(Pull::GrabFailed)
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
        let captured_us = now_us();
        if let Some(pull) = without_copy(self.pixmap.copy(&mut self.screen)) {
            return pull;
        }
        let area = self.screen.shown().area;
        let cursor = self.screen.cursor((area.width, area.height));
        let cursor = cursor.as_ref().map(RawCursor::from);
        let reach = self.screen.reach();
        let mut state = CallbackState {
            callback,
            reach,
            moving: Some(changed),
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
}

impl Reads {
    fn open(output: &str) -> Result<Self, KmsFailure> {
        let (screen, size) = open_screen(output)?;
        screen.follow_pointer();
        let (memory, last) = made(Memory::pair(&screen, as_u32(size)))?;
        Ok(Self {
            screen,
            memory,
            last,
            reach: None,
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

    fn change_between(&mut self, start: Instant, deadline: Instant) -> Result<bool, Pull> {
        logged(self.screen.change_between(start, deadline), "wait for").ok_or(Pull::GrabFailed)
    }

    fn read(&mut self) -> (Pull, &[u8]) {
        if let Some(pull) = without_copy(self.memory.copy(&mut self.screen)) {
            return (pull, &[]);
        }
        let size = self.memory.size();
        let cursor = self.screen.cursor(size);
        draw(cursor.as_ref(), self.memory.pixels(), size);
        // Another monitor beside this one changes where the mouse goes, and only a
        // picture tells the KVM. The first copy has a reach even on a black screen.
        let reach = self.screen.reach();
        if self.reach == reach && self.last.pixels() == self.memory.pixels() {
            return (Pull::Idle, &[]);
        }
        self.reach = reach;
        mem::swap(&mut self.memory, &mut self.last);
        (Pull::Encoded, self.last.pixels())
    }

    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>> {
        snapshot(&mut self.memory, &mut self.screen, pointer)
    }
}

/// Reads what the output shows now, with the cursor on top when `pointer` is true.
fn snapshot(memory: &mut Memory, screen: &mut Screen, pointer: bool) -> Option<Vec<u8>> {
    if without_copy(memory.copy(screen)).is_some() {
        return None;
    }
    let size = memory.size();
    let cursor = screen.cursor(size).filter(|_| pointer);
    draw(cursor.as_ref(), memory.pixels(), size);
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

    /// One frame in memory, so a change of encoder needs no X server or GPU.
    struct Frame {
        x: i32,
        hz: u32,
    }

    impl Pixels for Frame {
        fn size(&self) -> (usize, usize) {
            (320, 240)
        }

        fn watch_display(&self) -> DisplayWatch {
            DisplayWatch::fixed(self.hz)
        }

        fn area(&self) -> Option<Area> {
            Some(Area {
                x: self.x,
                y: 0,
                width: 320,
                height: 240,
            })
        }

        fn change_between(&mut self, _: Instant, _: Instant) -> Result<bool, Pull> {
            Ok(false)
        }

        fn read(&mut self) -> (Pull, &[u8]) {
            (Pull::Encoded, &[0; 320 * 240 * 4])
        }

        fn snapshot(&mut self, _: bool) -> Option<Vec<u8>> {
            unreachable!()
        }
    }

    #[test]
    fn a_busy_encoder_can_take_over_only_with_a_keyframe_of_the_same_monitor() {
        let wanted = Wanted {
            codec: VideoCodec::H264,
            framerate: 60,
            kbps: 5000,
            gop: 600,
        };
        let encoder = |x, hz| SoftwareEncoder::new(Frame { x, hz }, 30, 2000);
        let mut stream = Nvidia {
            capture: Box::new(encoder(0, 60).unwrap()),
            output: "DP-1".into(),
            wanted,
            retry: Some(Instant::now()),
        };
        let busy = |_: &str, _| Err::<SoftwareEncoder<Frame>, _>(KmsFailure::EncoderUnavailable);
        let unexpected = &mut |_: AccessUnit<'_>| panic!("unexpected picture");
        assert_eq!(stream.try_nvenc(busy, unexpected), None);
        assert!(stream.retry.unwrap() > Instant::now());
        assert_eq!(stream.try_nvenc(|_, _| encoder(0, 60), unexpected), None);

        // A new mode can keep the same size and place.
        for (x, hz) in [(320, 60), (0, 120)] {
            stream.retry = Some(Instant::now());
            let changed = stream.try_nvenc(|_, _| encoder(x, hz), unexpected);
            assert_eq!(changed, Some(Pull::ScanoutChanged));
        }

        stream.retry = Some(Instant::now());
        assert!(stream.set_rate(30, 2000));
        let available = |output: &str, wanted: Wanted| {
            assert_eq!(output, "DP-1");
            assert_eq!(
                (wanted.codec, wanted.framerate, wanted.kbps),
                (VideoCodec::H264, 30, 2000)
            );
            encoder(0, 60)
        };
        let mut frames = Vec::new();
        let pull = stream.try_nvenc(available, &mut |unit| frames.push(unit.keyframe));
        assert_eq!(pull, Some(Pull::Encoded));
        assert_eq!(frames, [true]);
        assert_eq!(stream.retry, None);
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
        let open = |codec| target.open(codec, 60, 5_000, 600);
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
