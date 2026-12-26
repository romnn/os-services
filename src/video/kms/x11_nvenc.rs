//! The capture under NVIDIA's X server: copies of the X screen
//! (`video::x11`), encoded with NVENC on the GPU that drew them.

use super::capture::{trampoline, Backend, CallbackState, KmsFailure, PacketCallback, Pull};
use super::target::{AccessUnit, Capture};
use crate::protocol::VideoCodec;
use crate::video::{display::Area, fit_advertised, schedule::Slot, x11::Screen};
use std::{
    ffi::{c_void, CString},
    os::raw::c_char,
    ptr, thread,
    time::{Duration, Instant},
};

/// `X11Cursor` in the native pipeline: a cursor to draw on a copy.
#[repr(C)]
struct RawCursor {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    pixels: *const u32,
}

extern "C" {
    fn x11_nvenc_new_encoder(
        pixmap: u32,
        pixmap_width: i32,
        pixmap_height: i32,
        width: i32,
        height: i32,
        encoder_name: *const c_char,
        framerate: i32,
        kbs: i32,
        gop: i32,
        failure: *mut i32,
    ) -> *mut c_void;
    fn x11_nvenc_set_rate(handle: *mut c_void, framerate: i32, kbs: i32) -> i32;
    fn x11_nvenc_next(
        handle: *mut c_void,
        cursor: *const RawCursor,
        pts_us: u64,
        callback: PacketCallback,
        obj: *const c_void,
        force_idr: i32,
    ) -> i32;
    fn x11_nvenc_snapshot(handle: *mut c_void, cursor: *const RawCursor, out: *mut u8) -> i32;
    fn x11_nvenc_destroy(handle: *mut c_void);
}

/// An open capture of one output of the X screen, and its encoder.
pub struct X11Encoder {
    screen: Screen,
    /// The size of the stream.
    size: (usize, usize),
    handle: *mut c_void,
    encoder: &'static str,
    pace: Pace,
}

impl X11Encoder {
    /// Opens the output with this RandR name.
    pub fn new(
        output: &str,
        codec: VideoCodec,
        framerate: i32,
        kbps: i32,
        gop: i32,
    ) -> Result<Self, KmsFailure> {
        let screen = Screen::open(output)
            .map_err(|error| {
                eprintln!("X11 capture of {output} would not open: {error}");
                KmsFailure::PipelineFailed
            })?
            .ok_or(KmsFailure::NoScanout)?;
        let encoder = Backend::Nvenc.encoder(codec);
        let name = CString::new(encoder).expect("encoder name has no NUL");
        let shown = screen.shown();
        let (width, height) = shown.size;
        let size = fit_advertised((width as usize, height as usize));
        let framerate = shown_fps(framerate, shown.refresh_hz);
        let mut failure = 0;
        // SAFETY: the pixmap has the size of the area and lives as long as
        // `screen`, which outlives the handle; the name is a C string.
        let handle = unsafe {
            x11_nvenc_new_encoder(
                screen.pixmap(),
                shown.area.width as i32,
                shown.area.height as i32,
                size.0 as i32,
                size.1 as i32,
                name.as_ptr(),
                framerate,
                kbps,
                gop,
                &mut failure,
            )
        };
        if handle.is_null() {
            return Err(KmsFailure::from_code(failure));
        }
        Ok(Self {
            screen,
            size,
            handle,
            encoder,
            pace: Pace::new(framerate),
        })
    }

    /// Copies the screen, and gives the cursor to draw on the copy: none
    /// unless `pointer` is true.
    fn copy(&mut self, pointer: bool) -> Result<Option<RawCursor>, Pull> {
        match self.screen.copy() {
            Ok(true) => {}
            Ok(false) => return Err(Pull::ScanoutChanged),
            Err(error) => {
                eprintln!("the X screen could not be copied: {error}");
                return Err(Pull::GrabFailed);
            }
        }
        let cursor = self.screen.cursor().filter(|_| pointer);
        Ok(cursor.map(|cursor| RawCursor {
            x: cursor.x,
            y: cursor.y,
            width: cursor.width,
            height: cursor.height,
            pixels: cursor.pixels.as_ptr(),
        }))
    }
}

/// When the stream copies the screen: once in each period of its frame rate,
/// and as soon in the period as the screen changes.
struct Pace {
    /// The time from one copy to the next while nothing changes.
    period: Duration,
    /// From when on a change is copied at once. One that comes sooner after
    /// the last copy is left to the next copy, whenever that comes: a copy of
    /// its own would take the place of the one for the next refresh.
    allowed: Instant,
    /// When the next copy is made without a change.
    due: Instant,
}

impl Pace {
    fn new(framerate: i32) -> Self {
        let now = Instant::now();
        Self {
            period: Duration::from_secs(1) / framerate as u32,
            allowed: now,
            due: now,
        }
    }

    /// Sets the times of the next copy, as one is made now, because the screen
    /// `changed` or because it was due.
    fn copied(&mut self, now: Instant, changed: bool) {
        let Self { period, due, .. } = *self;
        if changed {
            // The next refresh is a period away. A copy without a change waits
            // an eighth longer, so that it does not keep the thread busy when
            // the refresh comes. `due` moves on by 31/32 of a period at least,
            // which keeps the stream within 1/32 of its frame rate.
            self.due = (now + period * 9 / 8).max(due + period * 31 / 32);
            self.allowed = (self.due - period).max(now + period * 3 / 4);
        } else {
            // A late copy does not make the next ones follow faster.
            self.due = (due + period).max(now);
            self.allowed = now;
        }
    }

    /// Sleeps until `slot` begins. The next copy shows the changes until then
    /// at once, or else waits for one until the slot ends.
    fn wait_for(&mut self, slot: Slot) {
        thread::sleep(slot.at.saturating_duration_since(Instant::now()));
        let now = Instant::now();
        self.allowed = now;
        self.due = now + slot.window(now);
    }
}

/// The frame rate of a stream: a display shows no more pictures than its
/// refresh rate, and copies between two of them would be the same.
fn shown_fps(wanted: i32, refresh_hz: u32) -> i32 {
    match refresh_hz {
        0 => wanted,
        refresh_hz => wanted.min(refresh_hz as i32),
    }
}

/// The time of the capture on the clock of the native captures, which is
/// CLOCK_MONOTONIC.
pub(super) fn now_us() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1_000
}

impl Capture for X11Encoder {
    fn size(&self) -> (usize, usize) {
        self.size
    }

    fn encoder_name(&self) -> String {
        self.encoder.into()
    }

    fn area(&self) -> Option<Area> {
        Some(self.screen.shown().area)
    }

    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool {
        let framerate = shown_fps(framerate, self.screen.shown().refresh_hz);
        // SAFETY: the handle is live until drop.
        unsafe { x11_nvenc_set_rate(self.handle, framerate, kbps) == 0 }
    }

    fn set_slot(&mut self, slot: Slot) {
        self.pace.wait_for(slot);
    }

    fn next(&mut self, force_idr: bool, callback: &mut dyn FnMut(AccessUnit<'_>)) -> Pull {
        match self.screen.change_between(self.pace.allowed, self.pace.due) {
            Ok(changed) => self.pace.copied(Instant::now(), changed),
            Err(error) => {
                eprintln!("the X screen could not be watched: {error}");
                return Pull::GrabFailed;
            }
        }
        let captured_us = now_us();
        let cursor = match self.copy(true) {
            Ok(cursor) => cursor,
            Err(pull) => return pull,
        };
        let reach = self.screen.reach();
        let mut state = CallbackState { callback, reach };
        // SAFETY: the handle is live until drop; the cursor's pixels, width *
        // height of them, and the callback's state outlive the call.
        let code = unsafe {
            x11_nvenc_next(
                self.handle,
                cursor.as_ref().map_or(ptr::null(), ptr::from_ref),
                captured_us,
                trampoline,
                &mut state as *mut CallbackState as *const c_void,
                force_idr.into(),
            )
        };
        Pull::from_code(code)
    }

    fn snapshot_size(&self) -> (usize, usize) {
        self.size
    }

    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>> {
        let cursor = self.copy(pointer).ok()?;
        let mut pixels = vec![0; self.size.0 * self.size.1 * 4];
        // SAFETY: the handle is live until drop; the cursor's pixels, width *
        // height of them, outlive the call, and `pixels` holds 4 bytes for
        // each pixel of the stream.
        let code = unsafe {
            x11_nvenc_snapshot(
                self.handle,
                cursor.as_ref().map_or(ptr::null(), ptr::from_ref),
                pixels.as_mut_ptr(),
            )
        };
        (code == 0).then_some(pixels)
    }
}

impl Drop for X11Encoder {
    fn drop(&mut self) {
        // SAFETY: the handle came from x11_nvenc_new_encoder and is used no
        // more.
        unsafe { x11_nvenc_destroy(self.handle) }
    }
}

#[cfg(test)]
mod tests {
    use super::{shown_fps, Pace};
    use crate::protocol::VideoSchedule;
    use crate::video::schedule::Schedule;
    use std::time::{Duration, Instant};

    const PERIOD: Duration = Duration::from_micros(16_667);

    #[test]
    fn a_stream_has_no_more_frames_than_its_display() {
        assert_eq!(shown_fps(120, 60), 60);
        assert_eq!(shown_fps(30, 60), 30);
        // A mode that names no refresh rate limits nothing.
        assert_eq!(shown_fps(120, 0), 120);
    }

    /// When a stream at 60 fps makes its first `count` copies of a screen that
    /// changes at `changes`, on a thread that each copy and its encoding keep
    /// busy for `busy`. All times are from the start of the stream.
    fn copies(changes: &[Duration], busy: Duration, count: usize) -> Vec<Duration> {
        let mut pace = Pace::new(60);
        let start = pace.due;
        let mut now = start;
        let mut changes = changes.iter().map(|&change| start + change).peekable();
        let mut copy = || {
            if now < pace.allowed {
                now = pace.allowed;
                while changes.next_if(|&change| change <= now).is_some() {}
            }
            let change = changes.next_if(|&change| change < now.max(pace.due));
            now = now.max(change.unwrap_or(pace.due));
            // The X server tells of the first change only.
            while changes.next_if(|&change| change <= now).is_some() {}
            pace.copied(now, change.is_some());
            let copy = now - start;
            now += busy;
            copy
        };
        (0..count).map(|_| copy()).collect()
    }

    /// How long each of `changes` waits for the first of `copies` that shows
    /// it.
    fn waits(changes: &[Duration], copies: &[Duration]) -> Vec<Duration> {
        let wait = |&change: &Duration| {
            let copy = copies.iter().find(|&&copy| copy >= change)?;
            Some(*copy - change)
        };
        changes.iter().filter_map(wait).collect()
    }

    #[test]
    fn a_screen_that_tells_of_no_change_is_copied_at_the_frame_rate() {
        let copies = copies(&[], Duration::from_millis(3), 60);
        let timer: Vec<_> = (0..60).map(|n| Duration::from_secs(1) / 60 * n).collect();
        assert_eq!(copies, timer);
    }

    #[test]
    fn a_change_soon_after_another_costs_the_next_refresh_nothing() {
        // The time for a copy and its encoding at 1080p, and at 4K
        for busy in [3_000, 11_500].map(Duration::from_micros) {
            // Each refresh of a display at 60 Hz draws twice.
            let refreshes: Vec<_> = (0..90)
                .map(|n| Duration::from_millis(5) + PERIOD * n)
                .collect();
            let second = Duration::from_millis(1);
            let changes: Vec<_> = refreshes.iter().flat_map(|&at| [at, at + second]).collect();

            let waits = waits(&refreshes, &copies(&changes, busy, 95));

            // Until the copies have moved, the thread can be busy when a
            // refresh comes.
            assert_eq!(waits[8..], [Duration::ZERO; 82], "{busy:?}");
        }
    }

    #[test]
    fn copies_without_a_change_get_out_of_the_way_of_the_changes() {
        // A video at 30 fps, each picture of which comes just after the stream
        // has started a copy without a change, which takes 11.5 ms at 4K.
        // Every other picture is half a millisecond late.
        let late = Duration::from_micros(500);
        let picture = |n| Duration::from_millis(1) + late * (n % 2) + PERIOD * 2 * n;
        let changes: Vec<_> = (0..60).map(picture).collect();

        let copies = copies(&changes, Duration::from_micros(11_500), 122);
        let waits = waits(&changes, &copies);

        // The first pictures wait for the thread, and none after a second.
        assert!(waits[0] > Duration::from_millis(10));
        assert_eq!(waits[30..], [Duration::ZERO; 30]);
        // The stream keeps its frame rate meanwhile.
        assert!(copies[120] > PERIOD * 118 && copies[120] < PERIOD * 122);
    }

    #[test]
    fn a_screen_that_never_rests_gets_no_more_copies_than_the_rate_allows() {
        // A change every quarter of a millisecond, for three seconds.
        let changes: Vec<_> = (0..12_000)
            .map(|n| Duration::from_micros(250) * n)
            .collect();

        let copies = copies(&changes, Duration::from_millis(3), 180);

        // 62 copies in a second are 1/32 more than 60. One more fits in, as a
        // copy can come a quarter of a period early.
        let second = Duration::from_secs(1);
        assert!(copies
            .windows(64)
            .all(|copies| copies[63] - copies[0] > second));
    }

    #[test]
    fn a_slot_gets_the_changes_before_it_at_once() {
        let mut pace = Pace::new(60);
        pace.copied(pace.due, true);
        let mut schedule = Schedule::default();
        let wanted = VideoSchedule {
            period_us: 8_000,
            shift_us: 0,
        };
        schedule.set(wanted, Instant::now());
        let slot = schedule.take(Instant::now()).unwrap();

        pace.wait_for(slot);

        // A start that has passed discards no change (`Screen::change_between`).
        assert!(pace.allowed >= slot.at && pace.allowed <= Instant::now());
        let end = slot.at + Duration::from_millis(2);
        assert_eq!(pace.due, end.max(pace.allowed));
    }
}
