//! The picture of a Windows computer, through the capture and the encoders for a
//! KVM. The picture includes the pointer unless the viewer draws it.

use super::{
    encoder::{failed, Encoder},
    frame_interval, Capture, Dark, Failure, Limits, Order, Picture,
};
use crate::direct::{
    input::{self, Bounds},
    screen,
};
use crate::protocol::VideoCodec;
use crate::video::{
    clock::now_us,
    desktop::{Monitor, Pass, Target},
    display::{shown_fps, Display},
    fit_size,
    ram::{cursor::CursorCompositor, dxgi::Desktop},
    stream::capture_size,
};
use std::{
    io, thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::POINT,
    Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFOEXW, MONITOR_DEFAULTTOPRIMARY},
    System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    },
};

const NONE: Dark = Dark {
    reason: "no display is connected",
    takes_input: true,
};

/// The part of a display that the pictures show, and its place in the desktop.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub name: String,
    pub origin: (i32, i32),
    pub size: (usize, usize),
}

impl Source {
    /// What the pictures of a capture of `target` show.
    fn of(target: &Target) -> Self {
        Self {
            name: target.name.clone(),
            origin: target.origin,
            size: capture_size(target.size),
        }
    }

    /// Where the mouse has to go for it.
    pub fn bounds(&self) -> Option<Bounds> {
        let (width, height) = self.size;
        Some(Bounds::new(self.origin, (width as i32, height as i32)))
    }

    /// Whether the display is still there, and as it was.
    pub fn is_there(&self) -> bool {
        size_of_display(&self.name, self.origin).map(capture_size) == Some(self.size)
    }

    #[cfg(test)]
    pub fn placed(number: u32, Bounds { x, y, .. }: Bounds) -> Self {
        let length = |(first, last): (i32, i32)| (last - first + 1) as usize;
        Self {
            name: number.to_string(),
            origin: (x.0, y.0),
            size: (length(x), length(y)),
        }
    }
}

/// Opens the capture of the display to show, and its encoder.
pub fn open(
    codec: VideoCodec,
    order: Order,
    limits: Limits,
    target: &super::Target,
    power: &mut Power,
) -> Result<(Display, impl Capture), Failure> {
    if let Some(dark) = screen::hides_the_desktop() {
        return Err(Failure::Dark(dark));
    }
    power.turn_display_on();
    let displays = Display::all().map_err(failed)?;
    let display = super::choose(displays, target, Failure::Dark(NONE))?;
    let native = (display.width(), display.height());
    let size = fit_size(native, limits.max_size);
    let display_hz = display.refresh_hz();
    let fps = display.shown_fps(u64::from(limits.max_fps));
    let encoder = Encoder::open(codec, size, fps, order.kbps)?;
    let desktop = Desktop::open(&display, encoder.layout())
        .map_err(|err| unreadable(err, &display.target()))?;
    let screen = Screen {
        desktop,
        native,
        size,
        display_hz,
        refresh_hz: display.fixed_refresh_hz(),
        cursor: CursorCompositor::new().map_err(failed)?,
        draws_pointer: order.pointer,
        redraw: false,
        encoder,
        due: Instant::now(),
    };
    Ok((display, screen))
}

/// The size of the display with this name, if it is still at this place of the
/// desktop. Windows has these at hand, while to list the displays takes longer than a
/// picture may.
fn size_of_display(name: &str, (left, top): (i32, i32)) -> Option<(usize, usize)> {
    let mut found = MONITORINFOEXW::default();
    found.monitorInfo.cbSize = size_of_val(&found) as u32;
    // SAFETY: `found` has the size that it says, and lives until the call returns.
    let asked = unsafe {
        let monitor = MonitorFromPoint(POINT { x: left, y: top }, MONITOR_DEFAULTTOPRIMARY);
        GetMonitorInfoW(monitor, (&raw mut found).cast())
    };
    let place = found.monitorInfo.rcMonitor;
    let its_name = found.szDevice.iter().copied().take_while(|&unit| unit != 0);
    let is_it = asked.as_bool()
        && (place.left, place.top) == (left, top)
        && its_name.eq(name.encode_utf16());
    is_it.then(|| {
        let (width, height) = (place.right - left, place.bottom - top);
        (width as usize, height as usize)
    })
}

/// Whether the display is still there, and as it was.
fn is_there(target: &Target) -> bool {
    size_of_display(&target.name, target.origin) == Some(target.size)
}

/// The end of a capture whose display is another one now.
fn changed() -> Failure {
    Failure::Changed("the display changed".into())
}

/// Why the display could not be opened or read.
fn unreadable(err: io::Error, target: &Target) -> Failure {
    match screen::hides_the_desktop() {
        Some(dark) => Failure::Dark(dark),
        None if !is_there(target) => changed(),
        None => failed(err),
    }
}

/// An open capture of a display, and its encoder.
struct Screen {
    desktop: Desktop,
    native: (usize, usize),
    size: (usize, usize),
    display_hz: u32,
    refresh_hz: u32,
    cursor: CursorCompositor,
    draws_pointer: bool,
    /// The last picture has the pointer and should not, or the other way around.
    redraw: bool,
    encoder: Encoder,
    /// When the next picture is taken at the earliest.
    due: Instant,
}

impl Capture for Screen {
    fn size(&self) -> (usize, usize) {
        self.size
    }

    fn refresh_hz(&self) -> u32 {
        self.refresh_hz
    }

    fn source(&self) -> Source {
        Source::of(self.desktop.target())
    }

    fn encoder_name(&self) -> String {
        self.encoder.name()
    }

    fn needs_reopen(&self, max_size: (usize, usize)) -> bool {
        fit_size(self.native, max_size) != self.size
    }

    fn set_rate(&mut self, max_fps: u32, kbps: i32) -> bool {
        let fps = shown_fps(u64::from(max_fps), self.display_hz);
        self.encoder.set_rate(fps, kbps)
    }

    fn draw_pointer(&mut self, drawn: bool) {
        self.draws_pointer = drawn;
        self.redraw = true;
    }

    fn next(&mut self, keyframe: bool, pictures: &mut Vec<Picture>) -> Result<(), Failure> {
        let frame_time = frame_interval(self.encoder.fps() as u32);
        let spacing = Duration::from_micros(frame_time.as_micros() as u64 * 19 / 20);
        // All waits of this order end here.
        let deadline = Instant::now() + frame_time;
        // The picture is taken after the wait, so it is the newest.
        let due = self.due.min(deadline);
        thread::sleep(due.saturating_duration_since(Instant::now()));
        self.look()?;
        self.desktop.frame_due();
        // Longer, and the order for a keyframe would wait too.
        let deadline = deadline.min(Instant::now() + self.encoder.due_in(keyframe));
        let (fresh, shown_us, frame) = match self.desktop.next(deadline, self.draws_pointer) {
            Ok(Pass::Fresh {
                frame, shown_us, ..
            }) => (true, shown_us, Some(frame)),
            // The screen shows the last one still.
            Ok(Pass::Unchanged(frame)) => (false, now_us(), frame),
            Ok(Pass::Changed) => return Err(changed()),
            Err(err) => return Err(unreadable(err, self.desktop.target())),
        };
        // No picture yet.
        let Some(mut frame) = frame else {
            return Ok(());
        };
        // The display can have changed while it was read.
        if !is_there(frame.target()) {
            return Err(changed());
        }
        let taken = Instant::now();
        let still_due = self.encoder.due_in(keyframe).is_zero();
        let from_pixels = fresh || self.redraw || (still_due && !self.encoder.keeps_picture());
        // A move alone needs a picture only when we draw the pointer.
        let encoder = &mut self.encoder;
        let drawn = frame.draw(&mut self.cursor, from_pixels, |picture, pointer| {
            encoder.encode(Some((picture, pointer)), Some(shown_us), keyframe, pictures)
        });
        let mut encoded = drawn.transpose()?.is_some();
        self.redraw = false;
        if !encoded && still_due {
            self.encoder
                .encode(None, Some(shown_us), keyframe, pictures)?;
            encoded = true;
        }
        if encoded {
            self.due = (self.due + frame_time).clamp(taken, taken + spacing);
        }
        Ok(())
    }
}

impl Screen {
    /// Ends the capture when the display is no longer as it was, or the desktop
    /// is hidden, and gives DXGI another try when that is due. Another refresh rate
    /// ends DXGI, so it is asked for with that try.
    fn look(&mut self) -> Result<(), Failure> {
        if let Some(dark) = screen::hides_the_desktop() {
            return Err(Failure::Dark(dark));
        }
        if !is_there(self.desktop.target()) {
            return Err(changed());
        }
        if self.desktop.dxgi_due(Instant::now()) {
            let pool = self.encoder.texture_pool();
            let display = Display::all()
                .map_err(failed)?
                .into_iter()
                .find(|display| self.desktop.try_dxgi(display, pool.clone()))
                .ok_or_else(changed)?;
            self.refresh_hz = display.fixed_refresh_hz();
        }
        Ok(())
    }
}

/// Keeps the computer awake for a viewer, and its display on once the viewer may see
/// it, for as long as this lives. It holds for the thread that made it.
pub struct Power {
    /// Whether both may sleep. The viewer's input turns the display on then.
    allow_idle_sleep: bool,
    woke: bool,
}

impl Power {
    pub fn new(allow_idle_sleep: bool) -> Self {
        if !allow_idle_sleep {
            // SAFETY: this only sets a flag of the thread.
            unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
        }
        Self {
            allow_idle_sleep,
            woke: false,
        }
    }

    fn turn_display_on(&mut self) {
        if self.woke && self.allow_idle_sleep {
            return;
        }
        if !self.allow_idle_sleep {
            // SAFETY: as above.
            unsafe {
                SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)
            };
        }
        input::turn_display_on();
        self.woke = true;
    }
}

impl Drop for Power {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    }
}
