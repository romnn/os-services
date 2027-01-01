//! Enters the keyboard and mouse input of a viewer into the desktop, on a
//! thread that waits for the desktop in place of the network.
//!
//! The messages are HID reports. Ordinary keys go by their position, as
//! over USB, so the layout of the desktop applies.
//! The thread knows what a viewer holds, and releases it when the viewer is
//! gone. What Windows refuses to release then, it releases later.
//!
//! The mouse needs the place that the shown display has in the desktop. The
//! thread takes the changes that have arrived before each report of the
//! pointer and the wheel. While the viewer sees no picture, as when the
//! display sleeps, its keys and the moves of its mouse still arrive, which
//! wakes the display. It clicks and scrolls nothing that it does not see.
//!
//! When another display takes over, or the same one moves, turns or changes size, the
//! viewer still sees the old picture for a moment. So the pictures of each name
//! positions of their own (`video::message`), which the viewer spreads its pointer
//! over, and a report tells by its position which picture it was made on. It counts
//! only for the newest, and only while the display is still where it was then,
//! which is looked up right before. Any other report just lets go.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::Place;
#[cfg(target_os = "macos")]
pub use macos::{bounds, Activity};

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
pub use windows::{run, turn_display_on};

use super::video::Source;
use crate::video::message::Reach;
use keycode::KeyMap;
use mio::Waker;
use serde::Serialize;
use std::{
    collections::{BTreeSet, VecDeque},
    error::Error,
    sync::{mpsc, Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// The types of the messages.
const KEYBOARD_REPORT: u8 = 0x02;
const POINTER_REPORT: u8 = 0x03;
const WHEEL_REPORT: u8 = 0x04;
const KEYPRESS_REPORT: u8 = 0x05;
const KEYPRESS_KEEP_ALIVE: u8 = 0x09;
/// One that a KVM does not have, for a wheel or a touchpad that scrolls by less than
/// a notch. It has the distance up and to the right, each a signed number of two bytes
/// in parts of a notch.
const SCROLL_REPORT: u8 = 0x80;
/// A direct-only tap with a two-byte, big-endian USB consumer usage.
const MEDIA_KEY: u8 = 0x81;
/// Direct-only relative mouse movement: big-endian i16 dx, dy and button bits.
const MOVE_REPORT: u8 = 0x82;

/// The USB usage page of the keys.
const KEYBOARD_PAGE: u16 = 0x07;

#[derive(Clone, Copy)]
#[repr(u16)]
enum MediaKey {
    BrightnessUp = 0x6F,
    BrightnessDown = 0x70,
    NextTrack = 0xB5,
    PreviousTrack = 0xB6,
    Stop = 0xB7,
    PlayPause = 0xCD,
}

impl MediaKey {
    const ALL: [Self; 6] = [
        Self::BrightnessUp,
        Self::BrightnessDown,
        Self::NextTrack,
        Self::PreviousTrack,
        Self::Stop,
        Self::PlayPause,
    ];

    #[cfg(not(target_os = "macos"))]
    fn key_map(self) -> Option<KeyMap> {
        const CONSUMER_PAGE: u16 = 0x0C;
        KeyMap::from_usb_code(CONSUMER_PAGE, self as u16).ok()
    }
}

/// The USB usage of the first modifier. The eight have a bit each in a
/// keyboard report, in the order of their usages.
const FIRST_MODIFIER: u8 = 0xE0;
/// The buttons that a pointer report has a bit for: left, right, middle, back
/// and forward.
const BUTTONS: usize = 5;
/// The parts of a notch, as Linux and Windows count them.
const NOTCH: i32 = 120;

/// The positions that one display after the other gets. The fifth one gets those of the
/// first again.
const QUARTERS: [Reach; 4] = {
    let (first, second) = ((0, 0x3fff), (0x4000, 0x7fff));
    [
        Reach { x: first, y: first },
        Reach {
            x: second,
            y: first,
        },
        Reach {
            x: first,
            y: second,
        },
        Reach {
            x: second,
            y: second,
        },
    ]
};

/// How long a key stays down without a word about the keyboard, which the
/// viewer sends every 50 ms while a key is held. The desktop repeats a held
/// key by itself, so with a longer time a connection that fails would type on
/// for longer.
const KEY_TIMEOUT: Duration = Duration::from_millis(250);
/// How often to look for the display while nothing comes from the viewer. One
/// that knows it has no mouse sends nothing that would ask for the place.
const LOOK: Duration = Duration::from_millis(250);
/// How often to look for the first answer about a display, and how long to
/// wait for it. A compositor answers in a few milliseconds unless it hangs.
const ANSWER_LOOK: Duration = Duration::from_millis(2);
const ANSWER_TIMEOUT: Duration = Duration::from_millis(500);
/// The desktop is stuck when an order waits for this long. How many wait says nothing
/// about it: after a gap in the network, all that the viewer sent meanwhile arrives at
/// once.
const STUCK: Duration = Duration::from_secs(5);

/// The network's end of a viewer's input. Once it is dropped, what the
/// viewer holds is released, and what still waits is not entered.
pub struct Input {
    /// What the pictures show, or showed last.
    source: Option<Source>,
    /// How often one took the place of another.
    changes: usize,
    orders: Orders,
    reports: mpsc::Receiver<Report>,
    caught: bool,
}

/// The thread's end of a viewer's input.
pub struct Session {
    orders: Orders,
    reports: mpsc::Sender<Report>,
    /// Wakes the network thread that the viewer talks to.
    waker: Arc<Waker>,
}

/// What the viewer sees.
#[derive(Clone, PartialEq)]
struct Shown {
    source: Source,
    /// The positions that its pictures name.
    reach: Reach,
}

/// What the viewer can control.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Control {
    pub keyboard: bool,
    pub mouse: bool,
    /// Whether it can scroll by less than a notch.
    pub fine_wheel: bool,
}

impl Control {
    pub const NONE: Self = Self {
        keyboard: false,
        mouse: false,
        fine_wheel: false,
    };
}

/// What the viewer can control from now on, or why that ended.
type Report = Result<Control, String>;

/// One end of the queue of orders, the viewer's or the thread's.
struct Orders(Arc<Queue>);

struct Queue {
    /// None once one of the two ends is gone.
    waiting: Mutex<Option<Waiting>>,
    changed: Condvar,
}

struct Waiting {
    /// Those that are not done yet, each with the time when it arrived.
    orders: VecDeque<(Instant, Order)>,
    /// When the viewer last said something about the keyboard, which can still wait.
    keyboard_heard: Instant,
}

impl Waiting {
    /// Whether the last one is a move that `next` makes needless, so that a desktop
    /// that takes its time does not fall behind the mouse. The one before it holds
    /// the same buttons then, or the last one would press or release one.
    fn last_is_outdone_by(&self, next: &Order) -> bool {
        let held = next.held_buttons();
        let mut before = self.orders.iter().rev().take(2);
        held.is_some() && before.len() == 2 && before.all(|(_, order)| order.held_buttons() == held)
    }
}

impl Orders {
    fn lock(&self) -> MutexGuard<'_, Option<Waiting>> {
        self.0.waiting.lock().unwrap()
    }

    fn add(&self, order: Order) {
        if let Some(waiting) = &mut *self.lock() {
            let now = Instant::now();
            if order.is_about_the_keyboard() {
                waiting.keyboard_heard = now;
            }
            if waiting.last_is_outdone_by(&order) {
                waiting.orders.pop_back();
            }
            waiting.orders.push_back((now, order));
        }
        self.0.changed.notify_one();
    }

    /// The oldest one. It stays there until it is done.
    fn first(&self) -> Option<Order> {
        let (_arrived, order) = self.lock().as_ref()?.orders.front()?.clone();
        Some(order)
    }

    fn keyboard_heard(&self) -> Option<Instant> {
        Some(self.lock().as_ref()?.keyboard_heard)
    }

    fn first_is_done(&self) {
        if let Some(waiting) = &mut *self.lock() {
            waiting.orders.pop_front();
        }
    }

    /// Waits for the next one, or until the other end is gone.
    fn wait(&self, at_most: Duration) {
        let changed = &self.0.changed;
        let waited = changed.wait_timeout_while(self.lock(), at_most, |waiting| {
            waiting
                .as_ref()
                .is_some_and(|waiting| waiting.orders.is_empty())
        });
        drop(waited.unwrap());
    }
}

impl Drop for Orders {
    fn drop(&mut self) {
        *self.lock() = None;
        self.0.changed.notify_one();
    }
}

#[derive(Clone)]
enum Order {
    /// Enter what this HID message says.
    Enter(Vec<u8>),
    /// Remember the buttons without sending an event to another user's desktop.
    ObserveButtons(u8),
    /// The viewer gets pictures of this from now on, or none.
    Show(Option<Shown>),
    /// Whether a program on this computer holds the pointer.
    Caught(bool),
    ReleaseAll,
}

impl Order {
    fn is_about_the_keyboard(&self) -> bool {
        let Self::Enter(message) = self else {
            return false;
        };
        matches!(
            message[..],
            [KEYBOARD_REPORT, _, ..] | [KEYPRESS_REPORT, _, _] | [KEYPRESS_KEEP_ALIVE]
        )
    }

    /// The buttons that a report of the pointer holds.
    fn held_buttons(&self) -> Option<u8> {
        match self {
            Self::Enter(message) => pointer_buttons(message),
            _ => None,
        }
    }
}

fn pointer_buttons(message: &[u8]) -> Option<u8> {
    match *message {
        [POINTER_REPORT, _, _, _, _, _, _, _, _, buttons] => Some(buttons),
        _ => None,
    }
}

impl Input {
    pub fn new(waker: Arc<Waker>) -> (Self, Session) {
        let queue = Arc::new(Queue {
            waiting: Mutex::new(Some(Waiting {
                orders: VecDeque::new(),
                keyboard_heard: Instant::now(),
            })),
            changed: Condvar::new(),
        });
        let (reporter, reports) = mpsc::channel();
        let session = Session {
            orders: Orders(queue.clone()),
            reports: reporter,
            waker,
        };
        let orders = Orders(queue);
        let input = Self {
            source: None,
            changes: 0,
            orders,
            reports,
            caught: false,
        };
        (input, session)
    }

    pub fn set_caught(&mut self, caught: bool) {
        if std::mem::replace(&mut self.caught, caught) != caught {
            self.orders.add(Order::Caught(caught));
        }
    }

    pub fn enter(&self, message: Vec<u8>) {
        self.orders.add(Order::Enter(message));
    }

    /// A press or release while input is forbidden still counts when deciding
    /// whether the next report is a new press.
    pub fn observe_buttons(&self, message: &[u8]) {
        if let Some(buttons) = pointer_buttons(message).or(match *message {
            [MOVE_REPORT, _, _, _, _, buttons] => Some(buttons),
            _ => None,
        }) {
            self.orders.add(Order::ObserveButtons(buttons));
        }
    }

    /// What the viewer can control from now on, if that is new; an error once
    /// the desktop is gone or stuck.
    pub fn next(&self) -> Result<Option<Control>, String> {
        let is_late = |waiting: &Waiting| {
            let oldest = waiting.orders.front();
            oldest.is_some_and(|(arrived, _)| arrived.elapsed() >= STUCK)
        };
        if self.orders.lock().as_ref().is_some_and(is_late) {
            return Err("the desktop takes no input".into());
        }
        self.reports.try_recv().ok().transpose()
    }

    /// The viewer gets pictures of this display from now on.
    pub fn show(&mut self, source: Source) {
        if self.source.as_ref().is_some_and(|last| *last != source) {
            self.changes += 1;
        }
        self.source = Some(source.clone());
        let reach = self.reach();
        self.orders.add(Order::Show(Some(Shown { source, reach })));
    }

    /// The positions that these pictures name.
    pub fn reach(&self) -> Reach {
        QUARTERS[self.changes % QUARTERS.len()]
    }

    /// The viewer gets no pictures until the next `show`.
    pub fn show_nothing(&self) {
        self.orders.add(Order::Show(None));
    }

    pub fn release_all(&self) {
        self.orders.add(Order::ReleaseAll);
    }
}

/// Serves the sessions one after the other, each with a device of its own.
#[cfg(not(windows))]
pub fn run(sessions: mpsc::Receiver<Session>, #[cfg(target_os = "linux")] stage: &super::Stage) {
    #[cfg(target_os = "linux")]
    platform::release_leftovers(stage);
    for session in sessions {
        if session.abandoned() {
            continue;
        }
        match platform::open(
            #[cfg(target_os = "linux")]
            stage.clone(),
        ) {
            Ok(mut device) => session.serve(&mut *device),
            Err(error) => session.refuse(&*error),
        }
    }
}

impl Session {
    /// The HID messages that wait to be entered, which this takes.
    #[cfg(test)]
    pub fn entered(&self) -> Vec<Vec<u8>> {
        let mut waiting = self.orders.lock();
        let orders = waiting
            .iter_mut()
            .flat_map(|waiting| waiting.orders.drain(..));
        orders
            .filter_map(|(_, order)| match order {
                Order::Enter(message) => Some(message),
                _ => None,
            })
            .collect()
    }

    fn serve(&self, device: &mut dyn Device) {
        if let Err(error) = self.control(Desktop::new(device)) {
            self.report(Err(format!("the desktop takes no more input: {error}")));
        }
    }

    /// The viewer cannot control the desktop, but still sees it.
    fn refuse(&self, error: &dyn Error) {
        eprintln!("direct: the viewer cannot control the desktop: {error}");
        self.report(Ok(Control::NONE));
    }

    /// Tells the network, unless the viewer is gone.
    pub(super) fn report(&self, report: Report) {
        if self.reports.send(report).is_ok() {
            let _ = self.waker.wake();
        }
    }

    fn abandoned(&self) -> bool {
        self.orders.lock().is_none()
    }

    /// Enters the viewer's input until the viewer is gone, and reports what it
    /// can control: once the place of a display is known, and each change.
    fn control(&self, mut desktop: Desktop<'_>) -> Result<(), Box<dyn Error>> {
        let mut wait = Duration::ZERO;
        let mut reported = None;
        loop {
            self.orders.wait(wait);
            let order = self.orders.first();
            match &order {
                Some(Order::Enter(message)) => desktop.enter(message)?,
                Some(Order::ObserveButtons(buttons)) => desktop.reported = *buttons,
                Some(Order::Show(shown)) => desktop.show(shown.clone())?,
                Some(Order::Caught(caught)) => desktop.caught = *caught,
                Some(Order::ReleaseAll) => desktop.release_all()?,
                None => {}
            }
            let Some(keyboard_heard) = self.orders.keyboard_heard() else {
                return Ok(());
            };
            wait = desktop.do_what_is_due(keyboard_heard)?;
            if order.is_some() {
                self.orders.first_is_done();
            }
            let current = desktop.control();
            if let Some(control) = current.filter(|_| current != reported) {
                self.report(Ok(control));
                reported = current;
            }
        }
    }
}

/// The device positions at the ends of each axis of the picture, from left
/// to right and from top to bottom. Either range can run backwards.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    pub x: (i32, i32),
    pub y: (i32, i32),
    /// The horizontal axis of the picture runs along the device's Y axis.
    pub(super) transposed: bool,
    /// The size of the display in the desktop. The numbers of a device do not always
    /// have it: with Wayland, a display that is alone is the whole range in any size.
    pub size: (i32, i32),
}

impl Bounds {
    /// The pixels or points from `x`,`y` on.
    pub const fn new((x, y): (i32, i32), (width, height): (i32, i32)) -> Self {
        Self {
            x: (x, x + width - 1),
            y: (y, y + height - 1),
            transposed: false,
            size: (width, height),
        }
    }

    fn position(&self, reach: Reach, x: u32, y: u32) -> (i32, i32) {
        let x = spread(x, reach.x, self.x);
        let y = spread(y, reach.y, self.y);
        if self.transposed {
            (y, x)
        } else {
            (x, y)
        }
    }
}

/// What takes the keys, the pointer and the buttons.
trait Device {
    /// The viewer sees this display from now on.
    fn show(&mut self, source: &Source) -> Result<(), Box<dyn Error>>;
    /// Where the display is now, if the pointer can reach it.
    fn bounds(&mut self) -> Result<Option<Bounds>, Box<dyn Error>>;
    /// Checks whether the desktop takes input when there is no event to enter.
    fn check_input(&mut self) {}
    /// What the last event or check said. Only Windows refuses input for a while.
    fn takes_input(&self) -> bool {
        true
    }
    /// Whether the desktop has said where the display is, or that the pointer
    /// cannot reach it. An X server does so at once.
    fn answered(&self) -> bool {
        true
    }
    /// The whole desktop, for a pointer that has no display to move on and is
    /// to wake one. None where the capture wakes the display, or keeps it on.
    fn whole(&self) -> Option<Bounds> {
        None
    }
    /// Presses or releases the key with this USB usage, if there is one.
    fn key(&mut self, usage: u8, down: bool) -> Result<(), Box<dyn Error>>;
    /// Presses and releases a consumer key if the desktop has it.
    fn tap_media_key(&mut self, key: MediaKey) -> Result<(), Box<dyn Error>>;
    /// Repeats the key that is held, when it is time to. Returns how long that
    /// can wait the next time; None while there is nothing to repeat, and
    /// always on a desktop that repeats keys itself.
    fn repeat_key(&mut self) -> Result<Option<Duration>, Box<dyn Error>> {
        Ok(None)
    }
    /// Moves the pointer to a position within the bounds. False when the desktop did not
    /// take that.
    fn point(&mut self, x: i32, y: i32) -> Result<bool, Box<dyn Error>>;
    /// Moves the pointer relatively by mouse counts. False when refused.
    fn move_by(&mut self, dx: i16, dy: i16) -> Result<bool, Box<dyn Error>>;
    /// Presses or releases the button with this bit in a pointer report.
    fn button(&mut self, bit: usize, down: bool) -> Result<(), Box<dyn Error>>;
    /// Turns the wheel by these notches, up and to the right.
    fn turn_wheel(&mut self, up: i8, right: i8) -> Result<(), Box<dyn Error>> {
        self.scroll(i32::from(up) * NOTCH, i32::from(right) * NOTCH)
    }
    /// Whether the viewer can send parts of a notch.
    fn fine_wheel(&self) -> bool {
        true
    }
    /// Scrolls by these parts of a notch, up and to the right.
    fn scroll(&mut self, up: i32, right: i32) -> Result<(), Box<dyn Error>>;
}

/// The desktop and what the viewer holds on it, which is released when this
/// is dropped.
struct Desktop<'a> {
    device: &'a mut dyn Device,
    /// Whether the pointer reached the display at the last look, once known.
    mouse: Option<bool>,
    /// What the viewer sees, and since when; None while it gets no picture.
    shown: Option<Shown>,
    since: Instant,
    /// Whether the viewer has moved the pointer onto that display. Until then the
    /// wheel would turn somewhere else.
    is_pointer_there: bool,
    next_look: Instant,
    /// The USB usages of the keys that are down.
    keys: BTreeSet<u8>,
    /// The bits of the buttons that are down.
    buttons: u8,
    /// The bits of those that the viewer last said are down. Only one that was
    /// not among them is a press.
    reported: u8,
    /// While true, absolute positions move nothing.
    caught: bool,
}

impl Drop for Desktop<'_> {
    fn drop(&mut self) {
        // A desktop that is gone holds nothing.
        let _ = self.release_all();
    }
}

impl<'a> Desktop<'a> {
    fn new(device: &'a mut dyn Device) -> Self {
        Self {
            device,
            mouse: None,
            shown: None,
            since: Instant::now(),
            is_pointer_there: false,
            next_look: Instant::now(),
            keys: BTreeSet::new(),
            buttons: 0,
            reported: 0,
            caught: false,
        }
    }

    fn show(&mut self, shown: Option<Shown>) -> Result<(), Box<dyn Error>> {
        if self.shown != shown {
            // What the viewer drags stays on the display where it began.
            self.hold_buttons(0)?;
            self.is_pointer_there = false;
        } else if self.look()?.is_some() {
            // The encoder began anew.
            return Ok(());
        }
        if let Some(shown) = &shown {
            self.device.show(&shown.source)?;
        }
        self.shown = shown;
        self.since = Instant::now();
        self.look()?;
        Ok(())
    }

    fn look(&mut self) -> Result<Option<Bounds>, Box<dyn Error>> {
        self.device.check_input();
        self.bounds()
    }

    fn control(&self) -> Option<Control> {
        let reachable = self.mouse?;
        let keyboard = self.device.takes_input();
        let mouse = keyboard && reachable;
        Some(Control {
            keyboard,
            mouse,
            fine_wheel: mouse && self.device.fine_wheel(),
        })
    }

    /// Looks where the display is. While that is not known the mouse clicks and
    /// scrolls nothing, since it could hit anything.
    fn bounds(&mut self) -> Result<Option<Bounds>, Box<dyn Error>> {
        let bounds = self.device.bounds()?;
        let known = self.device.answered() || self.since.elapsed() > ANSWER_TIMEOUT;
        if let Some(Shown { source, .. }) = &self.shown {
            // A picture whose place is not known gets no clicks.
            if known {
                self.mouse = Some(bounds.is_some() && source.bounds().is_some());
            }
            // The desktop can move the pointer when it moves a display.
            self.is_pointer_there &= source.bounds() == bounds;
        }
        self.next_look = Instant::now() + if known { LOOK } else { ANSWER_LOOK };
        Ok(bounds)
    }

    /// Releases the keys, repeats one and looks for the display when it is
    /// time to. Returns how long that can wait the next time.
    fn do_what_is_due(&mut self, keyboard_heard: Instant) -> Result<Duration, Box<dyn Error>> {
        if self.keys_left(keyboard_heard) == Some(Duration::ZERO) {
            self.release_keys()?;
        }
        if self.next_look <= Instant::now() {
            self.look()?;
        }
        let repeat = self.device.repeat_key()?;
        let look = self.next_look.saturating_duration_since(Instant::now());
        let waits = [self.keys_left(keyboard_heard), repeat]
            .into_iter()
            .flatten();
        Ok(waits.fold(look, Duration::min))
    }

    /// The positions of the viewer's mouse that count now, and what they are spread over.
    /// None while the display is not where it was for the pictures that the viewer gets.
    fn place(&mut self) -> Result<Option<(Reach, Bounds)>, Box<dyn Error>> {
        let now = self.bounds()?;
        Ok(match &self.shown {
            Some(Shown { source, reach }) => {
                let place = now.filter(|_| source.bounds() == now);
                place.map(|place| (*reach, place))
            }
            // Any move wakes the display, wherever it goes. Nothing is held then.
            None => now
                .or_else(|| self.device.whole())
                .map(|place| (Reach::ALL, place)),
        })
    }

    /// Enters what a HID message says; a message of another type is ignored.
    fn enter(&mut self, message: &[u8]) -> Result<(), Box<dyn Error>> {
        match *message {
            [KEYBOARD_REPORT, modifiers, ref keys @ ..] => {
                let modifiers = (0..8).filter(|bit| modifiers & (1 << bit) != 0);
                let held = modifiers.map(|bit| FIRST_MODIFIER + bit);
                self.hold_keys(held.chain(keys.iter().copied()).collect())
            }
            [KEYPRESS_REPORT, usage, pressed] => {
                if pressed != 0 {
                    self.press(usage)
                } else {
                    self.release(usage)
                }
            }
            [MEDIA_KEY, high, low] => {
                let usage = u16::from_be_bytes([high, low]);
                if let Some(key) = MediaKey::ALL.into_iter().find(|key| *key as u16 == usage) {
                    self.device.tap_media_key(key)?;
                }
                Ok(())
            }
            [POINTER_REPORT, x0, x1, x2, x3, y0, y1, y2, y3, buttons] => {
                let (x, y) = (
                    u32::from_be_bytes([x0, x1, x2, x3]),
                    u32::from_be_bytes([y0, y1, y2, y3]),
                );
                let mut held = buttons & self.buttons;
                let place = self
                    .place()?
                    .filter(|(reach, _)| !self.caught && reach.has(x, y));
                if let Some((reach, bounds)) = place {
                    let (x, y) = bounds.position(reach, x, y);
                    let moved = self.device.point(x, y)?;
                    self.is_pointer_there = moved && self.shown.is_some();
                    if self.is_pointer_there {
                        held |= buttons & !self.reported;
                    }
                }
                self.reported = buttons;
                self.hold_buttons(held)
            }
            [MOVE_REPORT, x0, x1, y0, y1, buttons] => self.enter_move([x0, x1], [y0, y1], buttons),
            [WHEEL_REPORT, vertical, horizontal] => match self.place()? {
                Some(_) if self.is_pointer_there => {
                    self.device.turn_wheel(vertical as i8, horizontal as i8)
                }
                _ => Ok(()),
            },
            [SCROLL_REPORT, y0, y1, x0, x1] => match self.place()? {
                Some(_) if self.is_pointer_there => self.device.scroll(
                    i16::from_be_bytes([y0, y1]).into(),
                    i16::from_be_bytes([x0, x1]).into(),
                ),
                _ => Ok(()),
            },
            _ => Ok(()),
        }
    }

    fn enter_move(&mut self, x: [u8; 2], y: [u8; 2], buttons: u8) -> Result<(), Box<dyn Error>> {
        let mut held = buttons & self.buttons;
        let (dx, dy) = (i16::from_be_bytes(x), i16::from_be_bytes(y));
        if self.shown.is_some() && self.device.move_by(dx, dy)? {
            self.is_pointer_there = true;
            held |= buttons & !self.reported;
        }
        self.reported = buttons;
        self.hold_buttons(held)
    }

    /// How long the keys that are down stay down unless the viewer says
    /// something about the keyboard. It is silent about modifiers, so these
    /// alone stay.
    fn keys_left(&self, keyboard_heard: Instant) -> Option<Duration> {
        self.keys.range(..FIRST_MODIFIER).next()?;
        Some(KEY_TIMEOUT.saturating_sub(keyboard_heard.elapsed()))
    }

    /// Releases every key but the modifiers.
    fn release_keys(&mut self) -> Result<(), Box<dyn Error>> {
        self.hold_keys(self.keys.range(FIRST_MODIFIER..).copied().collect())
    }

    fn release_all(&mut self) -> Result<(), Box<dyn Error>> {
        self.hold_keys(BTreeSet::new())?;
        self.hold_buttons(0)
    }

    /// Makes `held` the keys that are down. The modifiers, which have the
    /// last usages, go down before the other keys and up after them.
    fn hold_keys(&mut self, held: BTreeSet<u8>) -> Result<(), Box<dyn Error>> {
        for usage in &self.keys - &held {
            self.release(usage)?;
        }
        for &usage in held.iter().rev() {
            self.press(usage)?;
        }
        Ok(())
    }

    /// Presses a key that is up.
    fn press(&mut self, usage: u8) -> Result<(), Box<dyn Error>> {
        if self.keys.insert(usage) {
            self.device.key(usage, true)?;
        }
        Ok(())
    }

    /// Releases a key that is down.
    fn release(&mut self, usage: u8) -> Result<(), Box<dyn Error>> {
        if self.keys.remove(&usage) {
            self.device.key(usage, false)?;
        }
        Ok(())
    }

    fn hold_buttons(&mut self, held: u8) -> Result<(), Box<dyn Error>> {
        let changed = std::mem::replace(&mut self.buttons, held) ^ held;
        for bit in (0..BUTTONS).filter(|bit| changed >> bit & 1 != 0) {
            self.device.button(bit, held >> bit & 1 != 0)?;
        }
        Ok(())
    }
}

/// Takes whole steps and keeps the signed fraction for the next scroll.
/// Even on a reversal the positions differ by less than one step.
#[cfg(not(windows))]
fn whole_steps(left: &mut i32, more: i32, size: i32) -> i32 {
    *left += more;
    let steps = *left / size;
    *left %= size;
    steps
}

/// A key that repeats while it is held, on a system that leaves the repeats to
/// the keyboard.
#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy)]
struct Repeat<Key> {
    key: Key,
    due: Instant,
}

#[cfg(not(target_os = "linux"))]
impl<Key> Repeat<Key> {
    /// None when that is never: a user of a Mac can turn the repeats off.
    fn after(seconds: f64, key: Key) -> Option<Self> {
        let wait = Duration::try_from_secs_f64(seconds).ok()?;
        let due = Instant::now().checked_add(wait)?;
        Some(Self { key, due })
    }
}

/// What the systems call the key with this USB usage.
fn key_map(usage: u8) -> Option<KeyMap> {
    KeyMap::from_usb_code(KEYBOARD_PAGE, usage.into()).ok()
}

/// Spreads the positions of the viewer's pointer over what is from `first` to
/// `last`.
fn spread(at: u32, (least, most): (u16, u16), (first, last): (i32, i32)) -> i32 {
    let range = i64::from(most - least);
    let at = i64::from(at) - i64::from(least);
    first + (at * i64::from(last - first) + range / 2).div_euclid(range) as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    const A: u8 = 0x04;
    const B: u8 = 0x05;
    const SHIFT: u8 = 0xE1;

    /// Writes down what it gets, such as "+4" for the press of a key and
    /// "-b0" for the release of a button.
    struct Paper {
        lines: mpsc::Sender<String>,
        shows: bool,
        answered: bool,
        fine_wheel: bool,
        screen: Arc<Mutex<Screen>>,
        checks: VecDeque<bool>,
        takes_input: bool,
    }

    /// The screen of the computer, which a test can change.
    struct Screen {
        place: Option<Bounds>,
        /// As Windows does while it asks for a permission.
        refuses_moves: bool,
    }

    /// Where every display is that a test does not put somewhere else.
    const PLACE: Bounds = Bounds::new((100, 0), (200, 100));
    /// The last position that the pictures of the first display name.
    pub const LAST: u32 = QUARTERS[0].x.1 as u32;

    impl Source {
        /// The tests only tell one display from another.
        pub fn numbered(number: u32) -> Self {
            Self::placed(number, PLACE)
        }
    }

    impl Paper {
        fn write(&self, line: String) -> Result<(), Box<dyn Error>> {
            Ok(self.lines.send(line)?)
        }
    }

    /// The first display that the viewer sees.
    pub fn first(source: Source) -> Shown {
        let reach = QUARTERS[0];
        Shown { source, reach }
    }

    /// What was written since the last time.
    fn read(lines: &mpsc::Receiver<String>) -> String {
        lines.try_iter().collect::<Vec<_>>().join(" ")
    }

    /// Of the moves that wait, only the newest counts, and each button changes where
    /// the viewer changed it.
    #[test]
    fn a_slow_desktop_gets_the_newest_position() {
        let waker =
            Arc::new(Waker::new(mio::Poll::new().unwrap().registry(), mio::Token(0)).unwrap());
        let (input, session) = Input::new(waker);
        let report = |x, buttons| vec![POINTER_REPORT, 0, 0, 0, x, 0, 0, 0, 0, buttons];
        for (x, buttons) in [
            (1, 0),
            (2, 0),
            (3, 0),
            (3, 1),
            (4, 1),
            (5, 1),
            (5, 0),
            (6, 0),
            (7, 0),
        ] {
            input.enter(report(x, buttons));
        }
        input.enter(vec![KEYPRESS_REPORT, A, 1]);
        input.enter(report(8, 0));
        input.enter(report(9, 0));
        let waiting = session.orders.lock().take().unwrap();
        let messages = waiting.orders.into_iter().map(|(_, order)| match order {
            Order::Enter(message) => message,
            _ => unreachable!(),
        });
        // The first can be under way already, so it stays.
        let mut expected: Vec<_> = [(1, 0), (3, 0), (3, 1), (5, 1), (5, 0), (7, 0)]
            .map(|(x, buttons)| report(x, buttons))
            .into();
        expected.extend([vec![KEYPRESS_REPORT, A, 1], report(8, 0), report(9, 0)]);
        assert_eq!(messages.collect::<Vec<_>>(), expected);
    }

    /// Waits for the next `count` lines.
    fn wait_for(count: usize, lines: &mpsc::Receiver<String>) -> String {
        let next = |_| lines.recv_timeout(Duration::from_secs(5)).unwrap();
        (0..count).map(next).collect::<Vec<_>>().join(" ")
    }

    impl Device for Paper {
        fn show(&mut self, _: &Source) -> Result<(), Box<dyn Error>> {
            self.shows = self.answered;
            self.write("display".into())
        }

        fn whole(&self) -> Option<Bounds> {
            Some(Bounds::new((0, 0), (300, 100)))
        }

        fn bounds(&mut self) -> Result<Option<Bounds>, Box<dyn Error>> {
            Ok(self.screen.lock().unwrap().place.filter(|_| self.shows))
        }

        fn check_input(&mut self) {
            self.takes_input = self.checks.pop_front().unwrap_or(true);
        }

        fn takes_input(&self) -> bool {
            self.takes_input
        }

        fn answered(&self) -> bool {
            self.answered
        }

        fn key(&mut self, usage: u8, down: bool) -> Result<(), Box<dyn Error>> {
            self.write(format!("{}{usage}", if down { '+' } else { '-' }))
        }

        fn tap_media_key(&mut self, key: MediaKey) -> Result<(), Box<dyn Error>> {
            self.write(format!("media {}", key as u16))
        }

        fn point(&mut self, x: i32, y: i32) -> Result<bool, Box<dyn Error>> {
            self.check_input();
            if !self.takes_input || self.screen.lock().unwrap().refuses_moves {
                return Ok(false);
            }
            self.write(format!("{x},{y}"))?;
            Ok(true)
        }

        fn move_by(&mut self, dx: i16, dy: i16) -> Result<bool, Box<dyn Error>> {
            self.check_input();
            let ok = self.takes_input && !self.screen.lock().unwrap().refuses_moves;
            if ok && (dx, dy) != (0, 0) {
                self.write(format!("by {dx},{dy}"))?;
            }
            Ok(ok)
        }

        fn button(&mut self, bit: usize, down: bool) -> Result<(), Box<dyn Error>> {
            self.write(format!("{}b{bit}", if down { '+' } else { '-' }))
        }

        fn turn_wheel(&mut self, up: i8, right: i8) -> Result<(), Box<dyn Error>> {
            self.check_input();
            if self.takes_input {
                self.write(format!("up {up} right {right}"))?;
            }
            Ok(())
        }

        fn fine_wheel(&self) -> bool {
            self.fine_wheel
        }

        fn scroll(&mut self, up: i32, right: i32) -> Result<(), Box<dyn Error>> {
            self.write(format!("scroll {up} {right}"))
        }
    }

    fn desktop() -> (Desktop<'static>, mpsc::Receiver<String>) {
        desktop_that_answers(true)
    }

    fn desktop_that_answers(answered: bool) -> (Desktop<'static>, mpsc::Receiver<String>) {
        let (sender, lines) = mpsc::channel();
        (desktop_on(sender, answered), lines)
    }

    /// A desktop is not sent to another thread, so a test that needs one there
    /// makes it there.
    fn desktop_on(lines: mpsc::Sender<String>, answered: bool) -> Desktop<'static> {
        Desktop::new(paper(lines, answered))
    }

    fn paper(lines: mpsc::Sender<String>, answered: bool) -> &'static mut Paper {
        let (paper, _) = paper_and_screen(lines, answered);
        Box::leak(paper)
    }

    fn paper_and_screen(
        lines: mpsc::Sender<String>,
        answered: bool,
    ) -> (Box<Paper>, Arc<Mutex<Screen>>) {
        let screen = Arc::new(Mutex::new(Screen {
            place: Some(PLACE),
            refuses_moves: false,
        }));
        let paper = Paper {
            lines,
            shows: false,
            answered,
            fine_wheel: true,
            screen: screen.clone(),
            checks: VecDeque::new(),
            takes_input: true,
        };
        (Box::new(paper), screen)
    }

    /// A desktop whose screen can change.
    fn desktop_and_screen() -> (Desktop<'static>, mpsc::Receiver<String>, Arc<Mutex<Screen>>) {
        let (sender, lines) = mpsc::channel();
        let (paper, screen) = paper_and_screen(sender, true);
        (Desktop::new(Box::leak(paper)), lines, screen)
    }

    pub fn waker() -> (mio::Poll, Arc<Waker>) {
        let poll = mio::Poll::new().unwrap();
        let waker = Arc::new(Waker::new(poll.registry(), mio::Token(0)).unwrap());
        (poll, waker)
    }

    pub fn pointer_report(x: u32, y: u32, buttons: u8) -> Vec<u8> {
        let mut report = vec![POINTER_REPORT];
        report.extend(x.to_be_bytes());
        report.extend(y.to_be_bytes());
        report.push(buttons);
        report
    }

    /// The report of a scroll by 15 parts up and 300 to the left.
    const SCROLLED: [u8; 5] = [SCROLL_REPORT, 0, 15, 0xFE, 0xD4];

    /// However a scroll is cut into parts, all that is missing after each of them is less
    /// than a step.
    #[cfg(not(windows))]
    #[test]
    fn less_than_a_step_is_left_after_each_scroll() {
        let (mut left, mut scrolled, mut stepped) = (0, 0, 0);
        for part in [30, 30, -20, 80, 1, 700, -119, -1, -1, -500, 15, 0, 240] {
            scrolled += part;
            stepped += whole_steps(&mut left, part, NOTCH) * NOTCH;
            assert_eq!(scrolled, stepped + left, "{part}");
            assert!(left.abs() < NOTCH, "{part}");
        }
        assert_eq!(stepped, 360);
    }

    #[test]
    fn a_position_spreads_from_the_first_to_the_last() {
        let all = (0, 32_767);
        assert_eq!(spread(0, all, (1920, 5759)), 1920);
        assert_eq!(spread(32_767, all, (1920, 5759)), 5759);
        assert_eq!(spread(16_384, all, (-10, 2149)), 1070);
        let right = (16_384, 32_767);
        assert_eq!(spread(16_384, right, (1920, 5759)), 1920);
        assert_eq!(spread(32_767, right, (1920, 5759)), 5759);
    }

    #[test]
    fn keys_go_down_and_up_once() {
        let (mut desktop, lines) = desktop();
        let mut sends = |message: &[u8], seen| {
            desktop.enter(message).unwrap();
            assert_eq!(read(&lines), seen);
        };
        sends(&[KEYPRESS_REPORT, A, 1], "+4");
        sends(&[KEYPRESS_REPORT, A, 1], "");
        sends(&[KEYPRESS_REPORT, A, 0], "-4");
        sends(&[KEYPRESS_REPORT, A, 0], "");

        // A report replaces what is held, and keeps what stays held. Shift
        // goes down before the key and up after it.
        sends(&[KEYBOARD_REPORT, 0b10, A], "+225 +4");
        sends(&[KEYBOARD_REPORT, 0b10, B], "-4 +5");
        sends(&[KEYBOARD_REPORT, 0], "-5 -225");
    }

    #[test]
    fn a_media_key_is_a_tap_between_ordinary_keys() {
        let (mut desktop, lines) = desktop();
        desktop.enter(&[KEYPRESS_REPORT, A, 1]).unwrap();
        for report in [
            &[0x81, 0, 0xCD][..],
            &[0x81, 0, 0xCD],
            &[0x81, 0, 0x30],
            &[0x81, 0xCD, 0],
            &[0x81, 0, 0xCD, 1],
        ] {
            desktop.enter(report).unwrap();
        }
        drop(desktop);
        assert_eq!(read(&lines), "+4 media 205 media 205 -4");
    }

    #[test]
    fn only_a_message_about_the_keyboard_keeps_a_key_down() {
        let (_poll, waker) = waker();
        let (input, _session) = Input::new(waker);
        for (message, is_about_it) in [
            (vec![KEYPRESS_REPORT, A, 1], true),
            (vec![KEYPRESS_KEEP_ALIVE], true),
            (vec![KEYBOARD_REPORT, 0], true),
            (pointer_report(0, 0, 0), false),
            // Cut short
            (vec![KEYPRESS_REPORT, A], false),
            (vec![], false),
        ] {
            pass(KEY_TIMEOUT, &input);
            let before = input.orders.keyboard_heard();
            input.enter(message.clone());
            let is_heard = input.orders.keyboard_heard() != before;
            assert_eq!(is_heard, is_about_it, "{message:?}");
        }
    }

    #[test]
    fn the_mouse_needs_the_place_of_the_display() {
        let (sender, lines) = mpsc::channel();
        let mut desktop = desktop_on(sender.clone(), true);
        let left = (-1_i8).to_be_bytes()[0];
        desktop.show(Some(first(Source::numbered(1)))).unwrap();
        desktop.enter(&SCROLLED).unwrap();
        desktop.enter(&pointer_report(0, 0, 0b101)).unwrap();
        desktop.enter(&pointer_report(LAST, 0, 0b100)).unwrap();
        desktop.enter(&[WHEEL_REPORT, 2, left]).unwrap();
        desktop.enter(&SCROLLED).unwrap();
        let entered = "100,0 +b0 +b2 299,0 -b0 up 2 right -1 scroll 15 -300";
        assert_eq!(read(&lines), format!("display {entered}"));

        // The desktop loses the display.
        desktop.device = paper(sender, true);
        desktop.enter(&pointer_report(0, 0, 0b101)).unwrap();
        desktop.enter(&[WHEEL_REPORT, 2, left]).unwrap();
        desktop.enter(&SCROLLED).unwrap();
        assert_eq!(read(&lines), "");
        let (keyboard, mouse) = (true, false);
        assert_eq!(
            desktop.control(),
            Some(Control {
                keyboard,
                mouse,
                fine_wheel: mouse
            })
        );
        desktop.enter(&pointer_report(0, 0, 0)).unwrap();
        assert_eq!(read(&lines), "-b2");
    }

    /// The middle of the picture whose pictures name these positions.
    fn middle(Reach { x, y }: Reach, buttons: u8) -> Vec<u8> {
        let [x, y] = [x, y].map(|(first, last)| (u32::from(first) + u32::from(last)) / 2);
        pointer_report(x, y, buttons)
    }

    #[test]
    fn a_press_is_for_the_display_whose_picture_the_viewer_sees() {
        let (sender, lines) = mpsc::channel();
        let (_poll, waker) = waker();
        let (mut input, session) = Input::new(waker);
        thread::scope(|scope| {
            scope.spawn(move || session.control(desktop_on(sender, true)).unwrap());
            input.show(Source::numbered(1));
            let before = input.reach();
            input.enter(middle(before, 1));
            assert_eq!(wait_for(3, &lines), "display 199,49 +b0");
            input.show(Source::numbered(2));
            // The viewer still sees the picture from before, where the button is down,
            // lets go, clicks and scrolls.
            for buttons in [1, 0, 1, 0] {
                input.enter(middle(before, buttons));
            }
            input.enter(vec![WHEEL_REPORT, 1, 0]);
            input.enter(middle(input.reach(), 1));
            input.enter(vec![WHEEL_REPORT, 2, 0]);
            let entered = "-b0 display 199,49 +b0 up 2 right 0";
            assert_eq!(wait_for(5, &lines), entered);
            drop(input);
        });
        assert_eq!(read(&lines), "-b0");
    }

    #[test]
    fn only_a_new_press_clicks_when_the_user_returns() {
        let (sender, lines) = mpsc::channel();
        let (_poll, waker) = waker();
        let (mut input, session) = Input::new(waker);
        thread::scope(|scope| {
            scope.spawn(move || session.control(desktop_on(sender, true)).unwrap());
            input.show(Source::numbered(1));
            input.enter(pointer_report(0, 0, 1));
            input.show_nothing();
            input.release_all();

            // While another user has the screen, the viewer releases the left
            // button and holds the right one. Nothing reaches the desktop.
            input.observe_buttons(&pointer_report(LAST, 0, 0));
            input.observe_buttons(&pointer_report(LAST, 0, 2));
            input.observe_buttons(&[KEYPRESS_REPORT, A, 1]);
            input.observe_buttons(&[WHEEL_REPORT, 1, 0]);

            input.show(Source::numbered(1));
            input.enter(pointer_report(0, 0, 3));
            input.enter(pointer_report(0, 0, 0));
            let entered = "display 100,0 +b0 -b0 display 100,0 +b0 100,0 -b0";
            assert_eq!(wait_for(9, &lines), entered);
            drop(input);
        });
        assert_eq!(read(&lines), "");
    }

    /// A desktop can be slow to say where the display is, just when the encoder begins
    /// anew.
    #[test]
    fn a_drag_survives_one_look_that_finds_nothing() {
        let (mut desktop, lines, screen) = desktop_and_screen();
        let shown = first(Source::numbered(1));
        desktop.show(Some(shown.clone())).unwrap();
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        assert_eq!(read(&lines), "display 100,0 +b0");
        screen.lock().unwrap().place = None;
        desktop.show(Some(shown)).unwrap();
        assert_eq!(read(&lines), "display");
        screen.lock().unwrap().place = Some(PLACE);
        desktop.enter(&pointer_report(LAST, 0, 1)).unwrap();
        desktop.enter(&pointer_report(LAST, 0, 0)).unwrap();
        assert_eq!(read(&lines), "299,0 299,0 -b0");
    }

    /// The encoder can begin anew at any time, also when it refuses a bitrate later.
    #[test]
    fn another_capture_of_the_same_display_changes_nothing() {
        let (sender, lines) = mpsc::channel();
        let (_poll, waker) = waker();
        let (mut input, session) = Input::new(waker);
        thread::scope(|scope| {
            scope.spawn(move || session.control(desktop_on(sender, true)).unwrap());
            input.show(Source::numbered(1));
            let before = input.reach();
            input.enter(middle(before, 1));
            input.show(Source::numbered(1));
            input.enter(middle(before, 0));
            input.enter(middle(before, 1));
            input.enter(vec![WHEEL_REPORT, 1, 0]);
            assert_eq!(input.reach(), before);
            let entered = "display 199,49 +b0 199,49 -b0 199,49 +b0 up 1 right 0";
            assert_eq!(wait_for(8, &lines), entered);
            drop(input);
        });
    }

    /// At sign-in, a new capture replaces the mapping under a held button.
    #[cfg(target_os = "linux")]
    #[test]
    fn another_capture_of_the_same_display_keeps_a_drag_at_sign_in() {
        let folder = tempfile::tempdir().unwrap();
        let (panel, capture, _) = Source::sign_in_panel(folder.path());
        let (mut desktop, lines, screen) = desktop_and_screen();
        screen.lock().unwrap().place = panel.sign_in_bounds();
        desktop.show(Some(first(panel.clone()))).unwrap();
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        assert_eq!(read(&lines), "display 100,0 +b0");

        drop(capture);
        screen.lock().unwrap().place = panel.sign_in_bounds();
        let (again, _capture, _) = Source::sign_in_panel(folder.path());
        desktop.show(Some(first(again.clone()))).unwrap();
        // The device gets the new mapping without a button release.
        assert_eq!(read(&lines), "display");
        let control = |mouse| {
            Some(Control {
                keyboard: true,
                mouse,
                fine_wheel: mouse,
            })
        };
        assert_eq!(desktop.control(), control(false));
        screen.lock().unwrap().place = again.sign_in_bounds();
        desktop.enter(&pointer_report(LAST, 0, 0)).unwrap();
        assert_eq!(desktop.control(), control(true));
        assert_eq!(read(&lines), "299,0 -b0");
    }

    #[test]
    fn each_display_and_each_place_of_it_gets_other_positions() {
        let (_poll, waker) = waker();
        let (mut input, _session) = Input::new(waker);
        let elsewhere = Source::placed(2, Bounds::new((0, 0), (200, 100)));
        let mut reaches = Vec::new();
        let displays = [1, 2].map(Source::numbered);
        let [one, two] = displays;
        for source in [one.clone(), two, elsewhere, one] {
            input.show(source.clone());
            let reach = input.reach();
            input.show_nothing();
            input.show(source);
            assert_eq!(input.reach(), reach);
            reaches.push(reach);
        }
        let ends = [0, 0x3fff, 0x4000, 0x7fff];
        for (x, y) in ends.into_iter().flat_map(|x| ends.map(|y| (x, y))) {
            let count = reaches.iter().filter(|reach| reach.has(x, y)).count();
            assert_eq!(count, 1, "{x},{y}");
        }
    }

    /// Alone under Wayland, a display has the whole range of the mouse in any size.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_same_range_of_the_mouse_can_be_another_size() {
        let sized = |size| Bounds { size, ..PLACE };
        let (small, large) = (sized((1920, 1080)), sized((2560, 1440)));
        let (_poll, waker) = waker();
        let (mut input, _session) = Input::new(waker);
        input.show(Source::placed(1, small));
        let before = input.reach();
        input.show(Source::placed(1, large));
        assert_ne!(input.reach(), before);

        let (mut desktop, lines, screen) = desktop_and_screen();
        desktop.show(Some(first(Source::placed(1, small)))).unwrap();
        screen.lock().unwrap().place = Some(large);
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        assert_eq!(read(&lines), "display");
    }

    /// The compositor takes over a half turn from the hardware. Wayland
    /// keeps reporting the same transform and the same desktop rectangle.
    #[cfg(target_os = "linux")]
    #[test]
    fn clicks_on_the_old_picture_stop_counting_after_a_half_turn() {
        use crate::video::{kms::Orientation, wayland::Mapping};
        use wayland_client::protocol::wl_output::Transform;

        let bounds = |transform, rotation| {
            Bounds::on_wayland(
                Mapping {
                    reach: Reach::ALL,
                    size: (1920, 1080),
                    transform,
                },
                Orientation {
                    panel: 0,
                    plane: rotation,
                },
            )
        };
        // DRM_MODE_ROTATE_180 cancels the output transform. An unreadable
        // plane gives us no positions at all.
        let before = bounds(Transform::_180, 4).unwrap();
        assert_eq!(bounds(Transform::Normal, 1), Some(before));
        assert_eq!(bounds(Transform::_180, 0), None);
        let after = bounds(Transform::_180, 1).unwrap();
        let (_poll, waker) = waker();
        let (mut input, _session) = Input::new(waker);
        let (mut desktop, lines, screen) = desktop_and_screen();
        let source = Source::placed(1, before);
        input.show(source.clone());
        screen.lock().unwrap().place = Some(before);
        desktop.show(Some(first(source))).unwrap();
        desktop.enter(&pointer_report(0, 0, 0)).unwrap();
        assert_eq!(read(&lines), "display 0,0");

        // Input sees the turn first. A click and a scroll on the old picture
        // must do nothing, even after the first new picture arrives.
        screen.lock().unwrap().place = Some(after);
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        desktop.enter(&SCROLLED).unwrap();
        assert_eq!(read(&lines), "");
        let source = Source::placed(1, after);
        input.show(source.clone());
        let reach = input.reach();
        desktop.show(Some(Shown { source, reach })).unwrap();
        desktop.enter(&pointer_report(0, 0, 0)).unwrap();
        assert_eq!(read(&lines), "display");
        desktop.enter(&pointer_report(LAST + 1, LAST, 1)).unwrap();
        assert_eq!(read(&lines), "32767,0 +b0");
    }

    /// Its clicks could not count, so the viewer says that.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_picture_without_a_known_place_has_no_mouse() {
        let (mut desktop, _lines, _screen) = desktop_and_screen();
        let mut source = Source::numbered(1);
        source.bounds = None;
        desktop.show(Some(first(source))).unwrap();
        assert_eq!(desktop.mouse, Some(false));
    }

    /// The desktop can change before the capture finds out, and with it what is under
    /// the pointer.
    #[test]
    fn nothing_is_pressed_on_a_display_that_is_not_where_it_was() {
        let bigger = Bounds::new((100, 0), (400, 200));
        for now in [None, Some(bigger)] {
            let (mut desktop, lines, screen) = desktop_and_screen();
            desktop.show(Some(first(Source::numbered(1)))).unwrap();
            desktop.enter(&pointer_report(0, 0, 0b11)).unwrap();
            assert_eq!(read(&lines), "display 100,0 +b0 +b1");

            screen.lock().unwrap().place = now;
            desktop.enter(&pointer_report(LAST, 0, 0b11)).unwrap();
            desktop.enter(&pointer_report(LAST, 0, 0b110)).unwrap();
            desktop.enter(&[WHEEL_REPORT, 1, 0]).unwrap();
            assert_eq!(read(&lines), "-b0");

            // It is back before the capture began anew. The desktop can have moved the
            // pointer meanwhile, and the middle button is still the press from before.
            screen.lock().unwrap().place = Some(PLACE);
            desktop.enter(&[WHEEL_REPORT, 1, 0]).unwrap();
            assert_eq!(read(&lines), "");
            desktop.enter(&pointer_report(LAST, 0, 0b110)).unwrap();
            desktop.enter(&[WHEEL_REPORT, 1, 0]).unwrap();
            assert_eq!(read(&lines), "299,0 up 1 right 0");
        }
    }

    #[test]
    fn nothing_is_pressed_or_scrolled_where_the_pointer_did_not_go() {
        let (mut desktop, lines, screen) = desktop_and_screen();
        desktop.show(Some(first(Source::numbered(1)))).unwrap();
        // The pointer can be on another display since before the viewer came.
        desktop.enter(&[WHEEL_REPORT, 1, 0]).unwrap();
        screen.lock().unwrap().refuses_moves = true;
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        desktop.enter(&[WHEEL_REPORT, 1, 0]).unwrap();
        assert_eq!(read(&lines), "display");

        screen.lock().unwrap().refuses_moves = false;
        desktop.enter(&pointer_report(0, 0, 0)).unwrap();
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        desktop.enter(&[WHEEL_REPORT, 1, 0]).unwrap();
        assert_eq!(read(&lines), "100,0 100,0 +b0 up 1 right 0");

        screen.lock().unwrap().refuses_moves = true;
        desktop.enter(&pointer_report(LAST, 0, 1)).unwrap();
        desktop.enter(&[WHEEL_REPORT, 1, 0]).unwrap();
        assert_eq!(read(&lines), "");
    }

    /// The display sleeps, is locked or goes away while the viewer drags something. The
    /// report that ends the drag has a position of its own, where the pointer must not
    /// go with the button down.
    #[test]
    fn a_drag_ends_when_the_picture_does() {
        for is_gone in [false, true] {
            let (mut desktop, lines, screen) = desktop_and_screen();
            desktop.show(Some(first(Source::numbered(1)))).unwrap();
            desktop.enter(&pointer_report(0, 0, 1)).unwrap();
            assert_eq!(read(&lines), "display 100,0 +b0");
            if is_gone {
                screen.lock().unwrap().place = None;
            }
            desktop.show(None).unwrap();
            assert_eq!(read(&lines), "-b0");
            desktop.enter(&pointer_report(LAST, 0, 1)).unwrap();
            desktop.enter(&pointer_report(LAST, 0, 0)).unwrap();
            let entered = read(&lines);
            assert!(!entered.contains('b'), "{entered}");
        }
    }

    #[test]
    fn a_button_stays_down_on_its_own_display_alone() {
        let (mut desktop, lines) = desktop();
        desktop.show(Some(first(Source::numbered(1)))).unwrap();
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        assert_eq!(read(&lines), "display 100,0 +b0");
        desktop.show(Some(first(Source::numbered(2)))).unwrap();
        assert_eq!(read(&lines), "-b0 display");
        // It is still the press from before.
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        assert_eq!(read(&lines), "100,0");
        desktop.enter(&pointer_report(0, 0, 0)).unwrap();
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        assert_eq!(read(&lines), "100,0 100,0 +b0");
    }

    #[test]
    fn without_a_picture_the_mouse_only_moves() {
        let (mut desktop, lines) = desktop();
        // The viewer comes while the display sleeps, and wakes it with a click.
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        desktop.enter(&[WHEEL_REPORT, 1, 0]).unwrap();
        desktop.enter(&SCROLLED).unwrap();
        assert_eq!(read(&lines), "0,0");
        desktop.show(Some(first(Source::numbered(1)))).unwrap();
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        assert_eq!(read(&lines), "display 100,0");

        // It falls asleep again.
        desktop.show(None).unwrap();
        desktop.enter(&pointer_report(0, 0, 0)).unwrap();
        desktop.enter(&pointer_report(0, 0, 0b11)).unwrap();
        desktop.enter(&[WHEEL_REPORT, 1, 0]).unwrap();
        assert_eq!(read(&lines), "100,0 100,0");
    }

    #[test]
    fn nothing_stays_held_without_the_viewer() {
        let (sender, lines) = mpsc::channel();
        let (_poll, waker) = waker();
        let (mut input, session) = Input::new(waker);
        thread::scope(|scope| {
            scope.spawn(move || session.control(desktop_on(sender, true)).unwrap());
            input.enter(vec![KEYPRESS_REPORT, SHIFT, 1]);
            input.enter(vec![KEYPRESS_REPORT, A, 1]);
            // It goes silent: the key goes up by itself, Shift does not.
            assert_eq!(wait_for(3, &lines), "+225 +4 -4");
            input.show(Source::numbered(1));
            input.enter(pointer_report(0, 0, 1));
            assert_eq!(wait_for(3, &lines), "display 100,0 +b0");
            drop(input);
        });
        assert_eq!(read(&lines), "-225 -b0");
    }

    #[test]
    fn what_waits_when_the_viewer_leaves_is_not_entered() {
        let (desktop, lines) = desktop();
        let (_poll, waker) = waker();
        let (input, session) = Input::new(waker);
        input.enter(vec![KEYPRESS_REPORT, A, 1]);
        drop(input);
        session.control(desktop).unwrap();
        assert_eq!(read(&lines), "");
    }

    /// As after a gap in the network.
    #[test]
    fn much_that_arrives_at_once_is_all_entered() {
        const TIMES: usize = 200;
        let (sender, lines) = mpsc::channel();
        let (_poll, waker) = waker();
        let (input, session) = Input::new(waker);
        for _ in 0..TIMES {
            input.enter(vec![KEYPRESS_REPORT, A, 1]);
            input.enter(vec![KEYPRESS_REPORT, A, 0]);
            assert_eq!(input.next(), Ok(None));
        }
        thread::scope(|scope| {
            scope.spawn(move || session.control(desktop_on(sender, true)).unwrap());
            assert_eq!(wait_for(2 * TIMES, &lines), ["+4 -4"; TIMES].join(" "));
            assert_eq!(input.next(), Ok(None));
            drop(input);
        });
    }

    /// All that arrived did so this much earlier.
    fn pass(time: Duration, input: &Input) {
        let mut waiting = input.orders.lock();
        let Waiting {
            orders,
            keyboard_heard,
        } = waiting.as_mut().unwrap();
        *keyboard_heard -= time;
        for (arrived, _) in orders {
            *arrived -= time;
        }
    }

    #[test]
    fn a_desktop_is_stuck_when_something_waits_for_too_long() {
        let (_poll, waker) = waker();
        let (input, session) = Input::new(waker);
        input.enter(vec![KEYPRESS_REPORT, A, 1]);
        assert_eq!(input.next(), Ok(None));
        pass(STUCK, &input);
        // What comes later does not make up for it.
        input.enter(vec![KEYPRESS_REPORT, A, 0]);
        let stuck = "the desktop takes no input".to_owned();
        assert_eq!(input.next(), Err(stuck));

        // Nothing waits where the viewer cannot control the desktop.
        session.refuse(&*Box::<dyn Error>::from("not allowed"));
        drop(session);
        input.enter(vec![KEYPRESS_REPORT, A, 1]);
        assert_eq!(input.next(), Ok(Some(Control::NONE)));
    }

    /// The desktop stood still meanwhile, so the older ones still wait.
    #[test]
    fn a_key_stays_down_until_the_signs_of_life_stop() {
        for (goes_on, entered, at_the_end) in
            [(true, "+4 display", "-4"), (false, "+4 -4 display", "")]
        {
            let (sender, lines) = mpsc::channel();
            let (_poll, waker) = waker();
            let (mut input, session) = Input::new(waker);
            input.enter(vec![KEYPRESS_REPORT, A, 1]);
            input.enter(vec![KEYPRESS_KEEP_ALIVE]);
            input.show(Source::numbered(1));
            pass(KEY_TIMEOUT, &input);
            if goes_on {
                // The signs of life go on for an hour.
                let mut waiting = input.orders.lock();
                waiting.as_mut().unwrap().keyboard_heard += Duration::from_secs(3_600);
            }
            thread::scope(|scope| {
                scope.spawn(move || session.control(desktop_on(sender, true)).unwrap());
                let count = entered.split(' ').count();
                assert_eq!(wait_for(count, &lines), entered);
                drop(input);
            });
            assert_eq!(read(&lines), at_the_end);
        }
    }

    #[test]
    fn the_network_learns_what_the_viewer_can_control() {
        let (mut poll, waker) = waker();
        let mut events = mio::Events::with_capacity(1);
        let mut next = |input: &Input| loop {
            if let Some(control) = input.next().unwrap() {
                return control;
            }
            let timeout = Some(Duration::from_secs(5));
            poll.poll(&mut events, timeout).unwrap();
            assert!(!events.is_empty(), "nothing is reported");
        };
        for fine_wheel in [false, true] {
            let (sender, _lines) = mpsc::channel();
            let (mut input, session) = Input::new(waker.clone());
            thread::scope(|scope| {
                scope.spawn(move || {
                    let device = paper(sender, true);
                    device.fine_wheel = fine_wheel;
                    session.control(Desktop::new(device)).unwrap();
                });
                // Nothing is said about the mouse before a display is shown.
                input.enter(pointer_report(0, 0, 0));
                input.show(Source::numbered(1));
                assert_eq!(
                    next(&input),
                    Control {
                        keyboard: true,
                        mouse: true,
                        fine_wheel,
                    }
                );
                // The thread ends once the viewer is gone.
                drop(input);
            });
        }
    }

    /// Each move or scroll checks the foreground once. When the viewer switches
    /// to a KVM, only the periodic check can tell it to switch back.
    #[test]
    fn the_viewer_learns_when_the_desktop_refuses_input_and_when_it_takes_it_again() {
        for report in [pointer_report(0, 0, 0), vec![WHEEL_REPORT, 1, 0]] {
            let (sender, lines) = mpsc::channel();
            let (mut paper, _) = paper_and_screen(sender, true);
            paper.checks = [true, true, false, true].into();
            let mut desktop = Desktop::new(&mut *paper);
            let (keyboard, mouse) = (true, true);
            desktop.show(Some(first(Source::numbered(1)))).unwrap();
            // The wheel only turns after a move onto this display.
            desktop.enter(&pointer_report(0, 0, 0)).unwrap();
            assert_eq!(
                desktop.control(),
                Some(Control {
                    keyboard,
                    mouse,
                    fine_wheel: mouse
                })
            );
            desktop.enter(&report).unwrap();
            assert_eq!(desktop.control(), Some(Control::NONE));
            assert_eq!(read(&lines), "display 100,0");
            desktop.next_look = Instant::now();
            desktop.do_what_is_due(Instant::now()).unwrap();
            assert_eq!(
                desktop.control(),
                Some(Control {
                    keyboard,
                    mouse,
                    fine_wheel: mouse
                })
            );
        }
    }

    #[test]
    fn keep_alives_do_not_put_the_look_off() {
        let (mut desktop, _lines) = desktop();
        desktop.enter(&[KEYPRESS_REPORT, A, 1]).unwrap();
        let first = desktop.next_look;
        desktop.enter(&[KEYPRESS_KEEP_ALIVE]).unwrap();
        desktop.do_what_is_due(Instant::now()).unwrap();
        assert!(desktop.next_look > first);
        let later = first + Duration::from_secs(3_600);
        desktop.next_look = later;
        desktop.enter(&[KEYPRESS_KEEP_ALIVE]).unwrap();
        desktop.do_what_is_due(Instant::now()).unwrap();
        assert_eq!(desktop.next_look, later);
    }

    #[test]
    fn a_key_goes_up_although_the_desktop_does_not_answer() {
        let (mut desktop, lines) = desktop_that_answers(false);
        desktop.show(Some(first(Source::numbered(1)))).unwrap();
        // Its time to answer is not over before the test.
        desktop.since += Duration::from_secs(3_600);
        desktop.enter(&[KEYPRESS_REPORT, A, 1]).unwrap();
        let heard = Instant::now() - KEY_TIMEOUT;
        assert!(desktop.do_what_is_due(heard).unwrap() <= ANSWER_LOOK);
        assert_eq!(read(&lines), "display +4 -4");
        assert_eq!(desktop.control(), None);
    }

    #[test]
    fn relative_moves_apply_and_positions_stop_while_caught() -> Result<(), Box<dyn Error>> {
        let (mut desktop, lines) = desktop();
        desktop.show(Some(first(Source::numbered(1))))?;
        desktop.caught = true;
        desktop.enter(&pointer_report(0, 0, 1))?;
        desktop.enter(&[MOVE_REPORT, 0, 12, 0xff, 0xfb, 2])?;
        desktop.enter(&pointer_report(LAST, LAST, 0))?;
        desktop.caught = false;
        desktop.enter(&pointer_report(0, 0, 1))?;
        assert_eq!(read(&lines), "display by 12,-5 +b1 -b1 100,0 +b0");
        let (_poll, waker) = waker();
        let (mut input, session) = Input::new(waker);
        for c in [false, true, true] {
            input.set_caught(c);
        }
        for _ in 0..3 {
            input.enter(vec![MOVE_REPORT, 0, 3, 0, 4, 0]);
        }
        assert_eq!(session.orders.lock().as_ref().unwrap().orders.len(), 4);
        Ok(())
    }
}
