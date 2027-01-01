//! Input for a Mac: events that macOS takes from programs, at the point where
//! those of remote control enter the session of the user. No hardware is behind
//! them, so each event says itself what the system adds to those of a keyboard
//! and a mouse: the modifiers that are down, how many clicks came in a row, and
//! that a key repeats.

use super::{key_map, whole_steps, Bounds, Device, MediaKey, Repeat, Source, FIRST_MODIFIER};
use crate::direct::permissions;
use core_foundation::{
    base::TCFType as _,
    string::{CFString, CFStringRef},
};
use core_graphics::{
    display::CGDisplay,
    event::{
        CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGKeyCode, CGMouseButton,
        CGScrollEventUnit, EventField, KeyCode, ScrollEventUnit,
    },
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::{CGPoint, CGRect},
    sys::CGEventSourceRef,
};
use dispatch2::run_on_main;
use foreign_types::ForeignType;
use objc2_app_kit::NSEvent;
use std::{
    error::Error,
    time::{Duration, Instant},
};

/// The USB usages of the keys that need more than a look into the table.
const NON_US_HASH: u8 = 0x32;
const GRAVE: u8 = 0x35;
const CAPS_LOCK: u8 = 0x39;
const PRINT_SCREEN: u8 = 0x46;
const SCROLL_LOCK: u8 = 0x47;
const PAUSE: u8 = 0x48;
const NUM_LOCK: u8 = 0x53;
const NON_US_BACKSLASH: u8 = 0x64;
const POWER: u8 = 0x66;
const MUTE: u8 = 0x7F;
const LANG_1: u8 = 0x90;
const LANG_2: u8 = 0x91;
/// What the table has for a key that macOS has no code for.
const NO_KEY: CGKeyCode = 0xFFFF;

/// What an event says while a modifier is down, in the order of their USB
/// usages: which one it is, and in Apple's IOLLEvent.h, which of the two keys.
const MODIFIERS: [(CGEventFlags, u64); 8] = [
    (CGEventFlags::CGEventFlagControl, 0x0001),
    (CGEventFlags::CGEventFlagShift, 0x0002),
    (CGEventFlags::CGEventFlagAlternate, 0x0020),
    (CGEventFlags::CGEventFlagCommand, 0x0008),
    (CGEventFlags::CGEventFlagControl, 0x2000),
    (CGEventFlags::CGEventFlagShift, 0x0004),
    (CGEventFlags::CGEventFlagAlternate, 0x0040),
    (CGEventFlags::CGEventFlagCommand, 0x0010),
];

/// How far apart two clicks can be to belong together, in points.
const SAME_PLACE: f64 = 4.0;
/// The lines that a notch of the wheel scrolls.
const LINES: i32 = 3;
/// The parts of a notch that a viewer sends for each point that a touchpad scrolls.
const POINT: i32 = 3;

/// kKeyboardISO, a keyboard with a key between the left Shift and Z.
const ISO_KEYBOARD: u32 = u32::from_be_bytes(*b"ISO ");

/// Quartz gives no reason.
const NO_EVENT: &str = "could not create a Quartz event";

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    /// The type of the keyboard that was used last.
    fn LMGetKbdType() -> u8;
    /// The layout of the keyboards of a type, as four characters.
    fn KBGetLayoutType(keyboard_type: i16) -> u32;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    /// The modifiers that are down, and Caps Lock while it is on.
    fn CGEventSourceFlagsState(state: CGEventSourceStateID) -> CGEventFlags;
}

extern "C" {
    fn guest_tap_media_key(source: CGEventSourceRef, usage: u16) -> bool;
}

pub fn open() -> Result<Box<dyn Device>, Box<dyn Error>> {
    permissions::input()?;
    let post = |event: &CGEvent| event.post(CGEventTapLocation::Session);
    let quartz = Quartz::new(Settings::read(), Box::new(post))?;
    Ok(Box::new(quartz))
}

/// kIOPMUserActiveRemote
const USER_ACTIVE_REMOTE: u32 = 1;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMAssertionDeclareUserActivity(
        name: CFStringRef,
        user: u32,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
}

/// Tells macOS that somebody uses the Mac, which turns its display on and puts its
/// sleep off by as long as the user set. The events of a program do not do that. It
/// is one activity for as long as this lives, since macOS writes each new one into
/// its log.
#[derive(Default)]
pub struct Activity {
    /// What macOS calls this activity; 0 before there is one.
    assertion_id: u32,
    last: Option<Instant>,
}

impl Activity {
    pub fn is_declared(&self) -> bool {
        self.assertion_id != 0
    }

    /// Any number of calls costs one a second.
    pub fn declare(&mut self) {
        if self.last.is_some_and(|last| last.elapsed().as_secs() < 1) {
            return;
        }
        self.last = Some(Instant::now());
        let name = CFString::from_static_string("IP-KVM OS Services shows the screen");
        // When it fails, the display sleeps as it does without a viewer.
        //
        // SAFETY: the name lives until the call returns, and the ID is the one
        // of the last call, which this one can write to.
        unsafe {
            IOPMAssertionDeclareUserActivity(
                name.as_concrete_TypeRef(),
                USER_ACTIVE_REMOTE,
                &mut self.assertion_id,
            );
        }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        // SAFETY: the ID is this activity's own, or 0, which macOS refuses.
        unsafe { IOPMAssertionRelease(self.assertion_id) };
    }
}

/// How the keyboard and the mouse of the Mac are set, when a viewer comes.
#[derive(Clone, Copy)]
struct Settings {
    /// Whether the keyboard is an ISO one.
    iso: bool,
    /// Whether Caps Lock is on.
    caps_lock: bool,
    /// The seconds until a held key repeats, and then between two times.
    repeat_delay: f64,
    repeat_interval: f64,
    /// The seconds between the clicks of a double click at most.
    double_click: f64,
}

impl Settings {
    /// Reads them on the main thread, which runs AppKit.
    fn read() -> Self {
        // That of the hardware: the one of the session counts what programs
        // post too, and so the viewer before.
        // SAFETY: it only looks something up, in any of the states.
        let flags = unsafe { CGEventSourceFlagsState(CGEventSourceStateID::HIDSystemState) };
        run_on_main(|_| {
            // SAFETY: Carbon wants one thread only, which is the main one as
            // for AppKit. Both look something up, for any type of keyboard.
            let layout = unsafe { KBGetLayoutType(LMGetKbdType().into()) };
            Self {
                iso: layout == ISO_KEYBOARD,
                caps_lock: flags.contains(CGEventFlags::CGEventFlagAlphaShift),
                repeat_delay: NSEvent::keyRepeatDelay(),
                repeat_interval: NSEvent::keyRepeatInterval(),
                double_click: NSEvent::doubleClickInterval(),
            }
        })
    }
}

/// Quartz, which passes events on in the session of the user who is signed in.
struct Quartz {
    source: CGEventSource,
    /// What takes the events.
    post: Box<dyn Fn(&CGEvent)>,
    settings: Settings,
    /// The display that the viewer sees.
    display: Option<CGDisplay>,
    /// The modifiers that are down, as a keyboard report has them.
    modifiers: u8,
    /// Whether it is on for what the viewer types: at first as on the Mac, and
    /// then as the viewer presses it. macOS has no event that turns that of the
    /// Mac on or off.
    caps_lock: bool,
    /// The key that was pressed last of those that repeat, while it is down.
    repeat: Option<Repeat<Key>>,
    /// Where the pointer is.
    at: CGPoint,
    /// The buttons that are down, as a pointer report has them.
    buttons: u8,
    click: Option<Click>,
    /// What was scrolled of the next point, up and to the right.
    left: [i32; 2],
}

/// The last press of a button.
#[derive(Clone, Copy)]
struct Click {
    button: usize,
    at: CGPoint,
    time: Instant,
    /// How many came in a row: 2 for a double click.
    count: i64,
}

impl Quartz {
    fn new(settings: Settings, post: Box<dyn Fn(&CGEvent)>) -> Result<Self, &'static str> {
        // Apple has the private state for programs that control a computer from
        // afar: what somebody holds on the Mac's own keyboard is not in it.
        let source = CGEventSource::new(CGEventSourceStateID::Private);
        let source = source.map_err(|()| "could not create a Quartz event source")?;
        // A new event is where the pointer is.
        let event = CGEvent::new(source.clone()).map_err(|()| NO_EVENT)?;
        Ok(Self {
            source,
            post,
            settings,
            display: None,
            modifiers: 0,
            caps_lock: settings.caps_lock,
            repeat: None,
            at: event.location(),
            buttons: 0,
            click: None,
            left: [0; 2],
        })
    }

    /// The modifiers that an event says are down.
    fn flags(&self) -> CGEventFlags {
        let mut flags = CGEventFlags::empty();
        flags.set(CGEventFlags::CGEventFlagAlphaShift, self.caps_lock);
        for (bit, (modifier, key)) in MODIFIERS.into_iter().enumerate() {
            if self.modifiers >> bit & 1 != 0 {
                flags |= modifier | CGEventFlags::from_bits_retain(key);
            }
        }
        flags
    }

    fn post_key(&self, key: Key, down: bool, again: bool) -> Result<(), Box<dyn Error>> {
        // For the key of a modifier, macOS makes it a change of the flags.
        let event = CGEvent::new_keyboard_event(self.source.clone(), key.code, down);
        let event = event.map_err(|()| NO_EVENT)?;
        event.set_flags(self.flags() | key.flags);
        event.set_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT, again.into());
        (self.post)(&event);
        Ok(())
    }

    /// Posts an event of the mouse where the pointer is, which `moved` by this
    /// much. macOS counts the buttons in the order of a pointer report.
    fn post_mouse(
        &self,
        kind: CGEventType,
        button: usize,
        moved: CGPoint,
    ) -> Result<(), Box<dyn Error>> {
        // The number below replaces the button, of which this has three.
        let any = CGMouseButton::Center;
        let event = CGEvent::new_mouse_event(self.source.clone(), kind, self.at, any);
        let event = event.map_err(|()| NO_EVENT)?;
        event.set_flags(self.flags());
        let clicks = self.click.map_or(0, |click| click.count);
        let moves = matches!(kind, CGEventType::MouseMoved);
        for (field, value) in [
            (EventField::MOUSE_EVENT_BUTTON_NUMBER, button as i64),
            (
                EventField::MOUSE_EVENT_CLICK_STATE,
                if moves { 0 } else { clicks },
            ),
            (EventField::MOUSE_EVENT_DELTA_X, moved.x as i64),
            (EventField::MOUSE_EVENT_DELTA_Y, moved.y as i64),
        ] {
            event.set_integer_value_field(field, value);
        }
        (self.post)(&event);
        Ok(())
    }

    fn post_motion(&self, moved: CGPoint) -> Result<bool, Box<dyn Error>> {
        if (moved.x, moved.y) == (0.0, 0.0) {
            return Ok(true);
        }
        let (kind, button) = match self.buttons.trailing_zeros() {
            0 => (CGEventType::LeftMouseDragged, 0),
            1 => (CGEventType::RightMouseDragged, 1),
            held @ 2..=7 => (CGEventType::OtherMouseDragged, held as usize),
            _ => (CGEventType::MouseMoved, 0),
        };
        self.post_mouse(kind, button, moved)?;
        Ok(true)
    }

    /// Posts that the content moves up and to the left, which is how macOS counts.
    fn post_scroll(
        &self,
        unit: CGScrollEventUnit,
        up: i32,
        left: i32,
    ) -> Result<(), Box<dyn Error>> {
        let event = CGEvent::new_scroll_event(self.source.clone(), unit, 2, up, left, 0);
        let event = event.map_err(|()| NO_EVENT)?;
        event.set_location(self.at);
        event.set_flags(self.flags());
        (self.post)(&event);
        Ok(())
    }
}

/// Where a display is now, in points, which events count in, and not in the
/// pixels of the picture. One that is gone has no place.
pub fn bounds(display: CGDisplay) -> Option<Bounds> {
    let CGRect { origin, size } = display.bounds();
    let is_there = size.width >= 1.0 && size.height >= 1.0;
    is_there.then(|| {
        let start = (origin.x as i32, origin.y as i32);
        Bounds::new(start, (size.width as i32, size.height as i32))
    })
}

impl Device for Quartz {
    fn show(&mut self, source: &Source) -> Result<(), Box<dyn Error>> {
        self.display = Some(CGDisplay::new(source.id));
        Ok(())
    }

    fn bounds(&mut self) -> Result<Option<Bounds>, Box<dyn Error>> {
        Ok(self.display.and_then(bounds))
    }

    fn key(&mut self, usage: u8, down: bool) -> Result<(), Box<dyn Error>> {
        let Some(key) = Key::new(usage, self.settings.iso) else {
            return Ok(());
        };
        if usage == CAPS_LOCK {
            // A Mac's own keyboard says nothing when it comes up again.
            if !down {
                return Ok(());
            }
            self.caps_lock = !self.caps_lock;
        } else if let Some(modifier) = usage.checked_sub(FIRST_MODIFIER) {
            self.modifiers = hold(self.modifiers, 1 << modifier, down);
        } else if down && key.repeats {
            self.repeat = Repeat::after(self.settings.repeat_delay, key);
        } else if self
            .repeat
            .is_some_and(|repeat| repeat.key.code == key.code)
        {
            self.repeat = None;
        }
        self.post_key(key, down, false)
    }

    fn tap_media_key(&mut self, key: MediaKey) -> Result<(), Box<dyn Error>> {
        // SAFETY: the source stays live while the helper creates and posts both
        // events on this thread.
        if unsafe { guest_tap_media_key(self.source.as_ptr(), key as u16) } {
            Ok(())
        } else {
            Err(NO_EVENT.into())
        }
    }

    fn repeat_key(&mut self) -> Result<Option<Duration>, Box<dyn Error>> {
        if let Some(Repeat { key, due }) = self.repeat {
            if due <= Instant::now() {
                self.post_key(key, true, true)?;
                self.repeat = Repeat::after(self.settings.repeat_interval, key);
            }
        }
        let due = self.repeat.map(|repeat| repeat.due);
        Ok(due.map(|due| due.saturating_duration_since(Instant::now())))
    }

    fn point(&mut self, x: i32, y: i32) -> Result<bool, Box<dyn Error>> {
        let from = std::mem::replace(&mut self.at, CGPoint::new(x.into(), y.into()));
        // A report that only presses a button is no move. An application
        // would take it for the start of a drag.
        self.post_motion(CGPoint::new(self.at.x - from.x, self.at.y - from.y))
    }

    fn move_by(&mut self, dx: i16, dy: i16) -> Result<bool, Box<dyn Error>> {
        self.post_motion(CGPoint::new(dx.into(), dy.into()))
    }

    fn button(&mut self, bit: usize, down: bool) -> Result<(), Box<dyn Error>> {
        self.buttons = hold(self.buttons, 1 << bit, down);
        if down {
            let interval = self.settings.double_click;
            let (at, now) = (self.at, Instant::now());
            self.click = Some(Click::after(self.click, bit, at, now, interval));
        }
        let kind = match (bit, down) {
            (0, true) => CGEventType::LeftMouseDown,
            (0, false) => CGEventType::LeftMouseUp,
            (1, true) => CGEventType::RightMouseDown,
            (1, false) => CGEventType::RightMouseUp,
            (_, true) => CGEventType::OtherMouseDown,
            (_, false) => CGEventType::OtherMouseUp,
        };
        self.post_mouse(kind, bit, CGPoint::new(0.0, 0.0))
    }

    fn turn_wheel(&mut self, up: i8, right: i8) -> Result<(), Box<dyn Error>> {
        // As a wheel does, whose lines applications bring in smoothly themselves.
        for (notches, [up, left]) in [(up, [LINES, 0]), (right, [0, -LINES])] {
            let sign = i32::from(notches.signum());
            let (up, left) = (sign * up, sign * left);
            // Apple warns of large steps, so each notch is an event.
            for _ in 0..notches.unsigned_abs() {
                self.post_scroll(ScrollEventUnit::LINE, up, left)?;
            }
        }
        Ok(())
    }

    /// As a touchpad does, whose points applications follow one to one.
    fn scroll(&mut self, up: i32, right: i32) -> Result<(), Box<dyn Error>> {
        let [up_left, right_left] = &mut self.left;
        let up = whole_steps(up_left, up, POINT);
        let right = whole_steps(right_left, right, POINT);
        if (up, right) == (0, 0) {
            return Ok(());
        }
        self.post_scroll(ScrollEventUnit::PIXEL, up, -right)
    }
}

/// `held` with this bit in it, or without it.
fn hold(held: u8, bit: u8, down: bool) -> u8 {
    if down {
        held | bit
    } else {
        held & !bit
    }
}

impl Click {
    /// A press of `button` at `time`, which is one more of a row when it comes
    /// within `interval` seconds of the `last` one, at the same place.
    fn after(last: Option<Self>, button: usize, at: CGPoint, time: Instant, interval: f64) -> Self {
        let follows = |last: &Self| {
            let far = (at.x - last.at.x).abs().max((at.y - last.at.y).abs());
            let late = time.duration_since(last.time).as_secs_f64();
            button == last.button && far <= SAME_PLACE && late <= interval
        };
        Self {
            button,
            at,
            time,
            count: last.filter(follows).map_or(1, |last| last.count + 1),
        }
    }
}

/// A key as macOS knows it.
#[derive(Clone, Copy, Debug)]
struct Key {
    code: CGKeyCode,
    /// What its events say beside the modifiers: that it is one of the keypad,
    /// or a function key, which those that move the cursor are too.
    flags: CGEventFlags,
    /// Whether it repeats while it is held.
    repeats: bool,
}

impl Key {
    /// The key with this USB usage, if macOS has it.
    fn new(usage: u8, iso: bool) -> Option<Self> {
        let keypad = CGEventFlags::CGEventFlagNumericPad;
        let function = CGEventFlags::CGEventFlagSecondaryFn;
        let flags = match usage {
            // F1 to Page Down, and F13 to F20
            0x3A..=0x4E | 0x68..=0x6F => function,
            // The arrows
            0x4F..=0x52 => function | keypad,
            0x53..=0x63 | 0x67 => keypad,
            _ => CGEventFlags::empty(),
        };
        Some(Self {
            code: virtual_key(usage, iso)?,
            flags,
            // As for a keyboard of the Mac's own.
            repeats: !matches!(
                usage,
                CAPS_LOCK | NUM_LOCK | POWER | MUTE | FIRST_MODIFIER..
            ),
        })
    }
}

/// macOS's code for the key with this USB usage, which goes by the place of the
/// key as the usage does. It is the one that Apple's driver for USB keyboards
/// has for the key, but for the one key that is Hiragana and Katakana, which that
/// leaves out and which is Kana here. The driver has none for F21 to F24, Henkan
/// and Muhenkan, so on a keyboard of the Mac's own they do nothing either.
fn virtual_key(usage: u8, iso: bool) -> Option<CGKeyCode> {
    match usage {
        // The driver swaps these two on an ISO keyboard, and the layouts
        // reckon with that.
        GRAVE if iso => Some(KeyCode::ISO_SECTION),
        NON_US_BACKSLASH if iso => Some(KeyCode::ANSI_GRAVE),
        // The table has none for these.
        NON_US_HASH => Some(KeyCode::ANSI_BACKSLASH),
        PRINT_SCREEN => Some(KeyCode::F13),
        SCROLL_LOCK => Some(KeyCode::F14),
        PAUSE => Some(KeyCode::F15),
        LANG_1 => Some(KeyCode::JIS_KANA),
        LANG_2 => Some(KeyCode::JIS_EISU),
        _ => Some(key_map(usage)?.mac).filter(|&key| key != NO_KEY),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::input::{Desktop, KEYPRESS_REPORT};
    use std::sync::mpsc;

    const A: u8 = 0x04;
    const F1: u8 = 0x3A;
    const F21: u8 = 0x70;
    const LEFT_ARROW: u8 = 0x50;
    const KEYPAD_1: u8 = 0x59;
    const CONTROL: u8 = 0xE0;
    const SHIFT: u8 = 0xE1;
    const COMMAND: u8 = 0xE3;
    const RIGHT_SHIFT: u8 = 0xE5;
    const RIGHT_OPTION: u8 = 0xE6;

    /// One that writes its events down instead of posting them, on a Mac with Caps
    /// Lock on or off.
    fn quartz(caps_lock: bool) -> (Quartz, mpsc::Receiver<String>) {
        let (sender, lines) = mpsc::channel();
        let post = move |event: &CGEvent| sender.send(describe(event)).unwrap();
        let settings = Settings {
            iso: false,
            caps_lock,
            repeat_delay: 0.5,
            repeat_interval: 0.1,
            // However long a test takes between two clicks, they are one.
            double_click: 3_600.0,
        };
        (Quartz::new(settings, Box::new(post)).unwrap(), lines)
    }

    /// The event with what matters for its type.
    fn describe(event: &CGEvent) -> String {
        let field = |field| event.get_integer_value_field(field);
        let kind = event.get_type();
        let details = match kind {
            CGEventType::KeyDown | CGEventType::KeyUp | CGEventType::FlagsChanged => {
                let repeats = field(EventField::KEYBOARD_EVENT_AUTOREPEAT);
                let key = field(EventField::KEYBOARD_EVENT_KEYCODE);
                format!("{key:#x}{}", if repeats != 0 { " again" } else { "" })
            }
            CGEventType::ScrollWheel => format!(
                "up {} left {}",
                field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1),
                field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2)
            ),
            _ => format!(
                "{} at {},{} by {},{} clicks {}",
                field(EventField::MOUSE_EVENT_BUTTON_NUMBER),
                event.location().x,
                event.location().y,
                field(EventField::MOUSE_EVENT_DELTA_X),
                field(EventField::MOUSE_EVENT_DELTA_Y),
                field(EventField::MOUSE_EVENT_CLICK_STATE)
            ),
        };
        // It says how the event was made, not what it means.
        let flags = event.get_flags() - CGEventFlags::CGEventFlagNonCoalesced;
        format!("{kind:?} {details} [{:x}]", flags.bits())
    }

    fn read(lines: &mpsc::Receiver<String>) -> Vec<String> {
        lines.try_iter().collect()
    }

    #[test]
    fn keys_go_by_their_place() {
        for (usage, key) in [
            (A, KeyCode::ANSI_A),
            (0x64, KeyCode::ISO_SECTION),
            (0x35, KeyCode::ANSI_GRAVE),
            // The key beside Return on an ISO keyboard, which has both usages
            (0x31, KeyCode::ANSI_BACKSLASH),
            (0x32, KeyCode::ANSI_BACKSLASH),
            // Insert, Num Lock and Print Screen of a PC
            (0x49, KeyCode::HELP),
            (0x53, KeyCode::ANSI_KEYPAD_CLEAR),
            (0x46, KeyCode::F13),
            // Both Command keys
            (COMMAND, KeyCode::COMMAND),
            (0xE7, KeyCode::RIGHT_COMMAND),
        ] {
            assert_eq!(virtual_key(usage, false), Some(key), "{usage:#x}");
        }
        // F21 to F24, Henkan and Muhenkan, and what is no key
        for none in [0x70, 0x71, 0x72, 0x73, 0x8A, 0x8B, 0x00, 0xDF, 0xE8, 0xFF] {
            assert_eq!(virtual_key(none, false), None, "{none:#x}");
        }
        assert_eq!(virtual_key(0x35, true), Some(KeyCode::ISO_SECTION));
        assert_eq!(virtual_key(0x64, true), Some(KeyCode::ANSI_GRAVE));
        assert_eq!(virtual_key(A, true), Some(KeyCode::ANSI_A));
    }

    #[test]
    fn events_of_keys_name_the_modifiers() {
        let (mut quartz, lines) = quartz(false);
        let mut desktop = Desktop::new(&mut quartz);
        let mut sends = |usage, down, seen: &[&str]| {
            let message = [KEYPRESS_REPORT, usage, u8::from(down)];
            desktop.enter(&message).unwrap();
            assert_eq!(read(&lines), seen);
        };
        // Command and A
        sends(COMMAND, true, &["FlagsChanged 0x37 [100008]"]);
        sends(A, true, &["KeyDown 0x0 [100008]"]);
        sends(A, false, &["KeyUp 0x0 [100008]"]);
        sends(COMMAND, false, &["FlagsChanged 0x37 [0]"]);
        // One Shift goes up while the other is down.
        sends(SHIFT, true, &["FlagsChanged 0x38 [20002]"]);
        sends(RIGHT_SHIFT, true, &["FlagsChanged 0x3c [20006]"]);
        sends(SHIFT, false, &["FlagsChanged 0x38 [20004]"]);
        sends(RIGHT_SHIFT, false, &["FlagsChanged 0x3c [0]"]);
        sends(RIGHT_OPTION, true, &["FlagsChanged 0x3d [80040]"]);
        sends(RIGHT_OPTION, false, &["FlagsChanged 0x3d [0]"]);
        // Control with an arrow, and keys of other kinds
        sends(CONTROL, true, &["FlagsChanged 0x3b [40001]"]);
        sends(LEFT_ARROW, true, &["KeyDown 0x7b [a40001]"]);
        sends(LEFT_ARROW, false, &["KeyUp 0x7b [a40001]"]);
        sends(CONTROL, false, &["FlagsChanged 0x3b [0]"]);
        sends(F1, true, &["KeyDown 0x7a [800000]"]);
        sends(F1, false, &["KeyUp 0x7a [800000]"]);
        sends(KEYPAD_1, true, &["KeyDown 0x53 [200000]"]);
        sends(KEYPAD_1, false, &["KeyUp 0x53 [200000]"]);
        // Caps Lock stays on until it is pressed again.
        sends(CAPS_LOCK, true, &["FlagsChanged 0x39 [10000]"]);
        sends(CAPS_LOCK, false, &[]);
        sends(A, true, &["KeyDown 0x0 [10000]"]);
        sends(A, false, &["KeyUp 0x0 [10000]"]);
        sends(CAPS_LOCK, true, &["FlagsChanged 0x39 [0]"]);
        sends(CAPS_LOCK, false, &[]);
    }

    #[test]
    fn caps_lock_starts_as_on_the_mac() {
        let (mut quartz, lines) = quartz(true);
        quartz.key(A, true).unwrap();
        quartz.key(CAPS_LOCK, true).unwrap();
        quartz.key(A, false).unwrap();
        assert_eq!(
            read(&lines),
            [
                "KeyDown 0x0 [10000]",
                "FlagsChanged 0x39 [0]",
                "KeyUp 0x0 [0]"
            ]
        );
    }

    #[test]
    fn only_the_last_key_repeats() {
        let (mut quartz, lines) = quartz(false);
        assert_eq!(quartz.repeat_key().unwrap(), None);
        quartz.key(A, true).unwrap();
        quartz.key(LEFT_ARROW, true).unwrap();
        quartz.key(SHIFT, true).unwrap();
        // macOS has no F21, and the other two never repeat.
        for other in [F21, NUM_LOCK, MUTE] {
            quartz.key(other, true).unwrap();
            quartz.key(other, false).unwrap();
        }
        read(&lines);
        quartz.repeat.as_mut().unwrap().due = Instant::now();
        let next = quartz.repeat_key().unwrap().unwrap();
        assert!(next <= Duration::from_millis(100), "{next:?}");
        assert_eq!(read(&lines), ["KeyDown 0x7b again [a20002]"]);

        // The first key coming up stops nothing, and the last one does.
        quartz.key(A, false).unwrap();
        assert!(quartz.repeat.is_some());
        quartz.key(LEFT_ARROW, false).unwrap();
        assert_eq!(quartz.repeat_key().unwrap(), None);
    }

    #[test]
    fn events_of_the_mouse_name_the_button_and_the_clicks() {
        let (mut quartz, lines) = quartz(false);
        quartz.at = CGPoint::new(100.0, 50.0);
        // Two clicks at one place
        for _ in 0..2 {
            quartz.point(100, 50).unwrap();
            quartz.button(0, true).unwrap();
            quartz.button(0, false).unwrap();
        }
        assert_eq!(
            read(&lines),
            [
                "LeftMouseDown 0 at 100,50 by 0,0 clicks 1 [0]",
                "LeftMouseUp 0 at 100,50 by 0,0 clicks 1 [0]",
                "LeftMouseDown 0 at 100,50 by 0,0 clicks 2 [0]",
                "LeftMouseUp 0 at 100,50 by 0,0 clicks 2 [0]",
            ]
        );
        // A drag on a display left of the first one, then a move
        quartz.point(-300, 60).unwrap();
        quartz.button(1, true).unwrap();
        quartz.point(-310, 58).unwrap();
        quartz.button(1, false).unwrap();
        quartz.point(-311, 58).unwrap();
        assert_eq!(
            read(&lines),
            [
                "MouseMoved 0 at -300,60 by -400,10 clicks 0 [0]",
                "RightMouseDown 1 at -300,60 by 0,0 clicks 1 [0]",
                "RightMouseDragged 1 at -310,58 by -10,-2 clicks 1 [0]",
                "RightMouseUp 1 at -310,58 by 0,0 clicks 1 [0]",
                "MouseMoved 0 at -311,58 by -1,0 clicks 0 [0]",
            ]
        );
        // The button that goes back, with Command
        quartz.key(COMMAND, true).unwrap();
        quartz.button(3, true).unwrap();
        quartz.point(-301, 58).unwrap();
        quartz.move_by(7, -3).unwrap();
        assert_eq!(
            read(&lines)[1..],
            [
                "OtherMouseDown 3 at -311,58 by 0,0 clicks 1 [100008]",
                "OtherMouseDragged 3 at -301,58 by 10,0 clicks 1 [100008]",
                "OtherMouseDragged 3 at -301,58 by 7,-3 clicks 1 [100008]",
            ]
        );
    }

    #[test]
    fn clicks_count_when_they_are_close() {
        let start = Instant::now();
        let first = Click::after(None, 0, CGPoint::new(100.0, 50.0), start, 0.5);
        let count = |button, x, after_ms| {
            let (at, time) = (
                CGPoint::new(x, 50.0),
                start + Duration::from_millis(after_ms),
            );
            Click::after(Some(first), button, at, time, 0.5).count
        };
        assert_eq!(first.count, 1);
        assert_eq!(count(0, 104.0, 500), 2);
        assert_eq!(count(0, 105.0, 500), 1);
        assert_eq!(count(1, 100.0, 500), 1);
        assert_eq!(count(0, 100.0, 501), 1);
    }

    #[test]
    fn the_wheel_turns_up_and_to_the_right() {
        let (mut quartz, lines) = quartz(false);
        quartz.turn_wheel(2, 0).unwrap();
        quartz.turn_wheel(-1, 1).unwrap();
        assert_eq!(
            read(&lines),
            [
                "ScrollWheel up 3 left 0 [0]",
                "ScrollWheel up 3 left 0 [0]",
                "ScrollWheel up -3 left 0 [0]",
                "ScrollWheel up 0 left -3 [0]",
            ]
        );
    }

    #[test]
    fn a_touchpad_scrolls_by_points() {
        let (sender, lines) = mpsc::channel();
        let post = move |event: &CGEvent| {
            let field = |field| event.get_integer_value_field(field);
            let scrolled = [
                field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS),
                field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1),
                field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2),
            ];
            sender.send(scrolled).unwrap();
        };
        let (mut quartz, _) = quartz(false);
        quartz.post = Box::new(post);
        // Less than a point waits for the rest.
        for (up, right) in [(15, 0), (2, 0), (2, -30), (-1, 0)] {
            quartz.scroll(up, right).unwrap();
        }
        let scrolled: Vec<_> = lines.try_iter().collect();
        assert_eq!(scrolled, [[1, 5, 0], [1, 1, 10]]);
    }
}
