//! Enters the keyboard and mouse input of a viewer into the desktop, on a
//! thread that waits for the desktop in place of the network.
//!
//! The messages are the HID messages that a viewer sends to a JetKVM. Keys
//! go by their position, as over USB, so the layout of the desktop applies.
//! The thread knows what a viewer holds, and releases it when the viewer is
//! gone.
//!
//! An X server takes input from every program (`x11`). A Wayland compositor
//! does not, but it takes that of every input device, so there the thread
//! makes one of its own (`uinput`).

mod uinput;
mod x11;

use crate::services::accessibility::on_x11;
use crate::video::pointer::Reach;
use keycode::KeyMap;
use mio::Waker;
use std::{
    collections::BTreeSet,
    error::Error,
    sync::{mpsc, Arc, Weak},
    time::{Duration, Instant},
};

/// The types of the messages.
const KEYBOARD_REPORT: u8 = 0x02;
const POINTER_REPORT: u8 = 0x03;
const WHEEL_REPORT: u8 = 0x04;
const KEYPRESS_REPORT: u8 = 0x05;
const KEYPRESS_KEEP_ALIVE: u8 = 0x09;

/// The USB usage page of the keys.
const KEYBOARD_PAGE: u16 = 0x07;
/// The USB usage of the first modifier. The eight have a bit each in a
/// keyboard report, in the order of their usages.
const FIRST_MODIFIER: u8 = 0xE0;
/// The end of the pointer's range, in both directions.
const POINTER_RANGE: i64 = 32_767;
/// The buttons that a pointer report has a bit for: left, right, middle, back
/// and forward.
const BUTTONS: usize = 5;

/// How long a key stays down without a word about the keyboard, which the
/// viewer sends every 50 ms while a key is held. The desktop repeats a held
/// key by itself, so with a longer time a connection that fails would type on
/// for longer.
const KEY_TIMEOUT: Duration = Duration::from_millis(250);
/// How many messages can wait. The desktop is stuck when there are more.
const MOST_WAITING: usize = 64;

/// The network's end of a viewer's input. Once it is dropped, what the
/// viewer holds is released, and what still waits is not entered.
pub struct Input {
    /// Tells the thread that the viewer is there. The channel does not: it
    /// hands out what waits in it before it says that its sender is gone.
    /// This goes first when both are dropped.
    _viewer: Arc<()>,
    orders: mpsc::SyncSender<Order>,
    opened: mpsc::Receiver<bool>,
    /// What the thread knows of the display's place.
    reach: Option<Reach>,
}

/// The thread's end of a viewer's input.
pub struct Session {
    orders: mpsc::Receiver<Order>,
    /// Tells the network once whether the desktop takes input.
    opened: mpsc::Sender<bool>,
    viewer: Weak<()>,
}

enum Order {
    /// Enter what this HID message says.
    Enter(Vec<u8>),
    /// The viewer sees the display at this place. None while it sees none, or
    /// one whose place is not known: the mouse does nothing then, since a
    /// click could hit anything.
    Show(Option<Reach>),
    ReleaseAll,
}

impl Input {
    pub fn new() -> (Self, Session) {
        let (sender, orders) = mpsc::sync_channel(MOST_WAITING);
        let (answer, opened) = mpsc::channel();
        let viewer = Arc::new(());
        let session = Session {
            orders,
            opened: answer,
            viewer: Arc::downgrade(&viewer),
        };
        let input = Self {
            _viewer: viewer,
            orders: sender,
            opened,
            reach: None,
        };
        (input, session)
    }

    pub fn enter(&self, message: Vec<u8>) -> Result<(), Box<dyn Error>> {
        self.send(Order::Enter(message))
    }

    /// Whether the desktop takes input. It says so once.
    pub fn opened(&self) -> Option<bool> {
        self.opened.try_recv().ok()
    }

    /// The viewer sees the display at this place from now on.
    pub fn show(&mut self, reach: Option<Reach>) -> Result<(), Box<dyn Error>> {
        if self.reach == reach {
            return Ok(());
        }
        self.reach = reach;
        self.send(Order::Show(reach))
    }

    pub fn release_all(&self) -> Result<(), Box<dyn Error>> {
        self.send(Order::ReleaseAll)
    }

    fn send(&self, order: Order) -> Result<(), Box<dyn Error>> {
        match self.orders.try_send(order) {
            Err(mpsc::TrySendError::Full(_)) => Err("the desktop takes no input".into()),
            // The thread said why the desktop takes no input. The viewer
            // still sees the screen.
            Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => Ok(()),
        }
    }
}

/// Serves the sessions one after the other. `waker` tells the network that
/// one knows whether the desktop takes input.
pub fn run(sessions: mpsc::Receiver<Session>, waker: &Waker) {
    for session in sessions {
        if let Err(error) = session.serve(waker) {
            eprintln!("direct: the viewer cannot control the desktop: {error}");
        }
    }
}

impl Session {
    fn serve(&self, waker: &Waker) -> Result<(), Box<dyn Error>> {
        if self.abandoned() {
            return Ok(());
        }
        let device = open();
        if self.opened.send(device.is_ok()).is_ok() {
            let _ = waker.wake();
        }
        self.control(Desktop::new(device?))
    }

    fn abandoned(&self) -> bool {
        self.viewer.strong_count() == 0
    }

    /// Enters the viewer's input until the viewer is gone.
    fn control(&self, mut desktop: Desktop) -> Result<(), Box<dyn Error>> {
        loop {
            let order = match desktop.keys_left() {
                Some(Duration::ZERO) => {
                    desktop.release_keys()?;
                    continue;
                }
                Some(left) => self.orders.recv_timeout(left),
                None => self.orders.recv().map_err(Into::into),
            };
            if self.abandoned() {
                return Ok(());
            }
            match order {
                Ok(Order::Enter(message)) => desktop.enter(&message)?,
                Ok(Order::Show(reach)) => desktop.show(reach)?,
                Ok(Order::ReleaseAll) => desktop.release_all()?,
                // Either the keys are due, or the viewer has just left.
                Err(_) => {}
            }
        }
    }
}

fn open() -> Result<Box<dyn Device>, Box<dyn Error>> {
    Ok(if on_x11() {
        Box::new(x11::XServer::open(None)?)
    } else {
        Box::new(uinput::Uinput::open()?)
    })
}

/// What takes the keys, the pointer and the buttons.
trait Device: Send {
    /// Presses or releases the key with this USB usage, if there is one.
    fn key(&mut self, usage: u8, down: bool) -> Result<(), Box<dyn Error>>;
    /// Moves the pointer to a position of the viewer's in the display at this
    /// place.
    fn point(&mut self, reach: Reach, x: u32, y: u32) -> Result<(), Box<dyn Error>>;
    /// Presses or releases the button with this bit in a pointer report.
    fn button(&mut self, bit: usize, down: bool) -> Result<(), Box<dyn Error>>;
    /// Turns the wheel by these notches, up and to the right.
    fn turn_wheel(&mut self, up: i8, right: i8) -> Result<(), Box<dyn Error>>;
}

/// The desktop and what the viewer holds on it, which is released when this
/// is dropped.
struct Desktop {
    device: Box<dyn Device>,
    /// The place of the display that the viewer sees.
    reach: Option<Reach>,
    /// The USB usages of the keys that are down.
    keys: BTreeSet<u8>,
    /// The bits of the buttons that are down.
    buttons: u8,
    /// When the viewer last said something about the keyboard.
    keyboard_heard: Instant,
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // A desktop that is gone holds nothing.
        let _ = self.release_all();
    }
}

impl Desktop {
    fn new(device: Box<dyn Device>) -> Self {
        Self {
            device,
            reach: None,
            keys: BTreeSet::new(),
            buttons: 0,
            keyboard_heard: Instant::now(),
        }
    }

    fn show(&mut self, reach: Option<Reach>) -> Result<(), Box<dyn Error>> {
        self.reach = reach;
        if reach.is_none() {
            self.hold_buttons(0)?;
        }
        Ok(())
    }

    /// Enters what a HID message says; a message of another type is ignored.
    fn enter(&mut self, message: &[u8]) -> Result<(), Box<dyn Error>> {
        match (message, self.reach) {
            (&[KEYBOARD_REPORT, modifiers, ref keys @ ..], _) => {
                self.keyboard_heard = Instant::now();
                let modifiers = (0..8).filter(|bit| modifiers & (1 << bit) != 0);
                let held = modifiers.map(|bit| FIRST_MODIFIER + bit);
                self.hold_keys(held.chain(keys.iter().copied()).collect())
            }
            (&[KEYPRESS_REPORT, usage, pressed], _) => {
                self.keyboard_heard = Instant::now();
                if pressed != 0 {
                    self.press(usage)
                } else {
                    self.release(usage)
                }
            }
            (&[KEYPRESS_KEEP_ALIVE], _) => {
                self.keyboard_heard = Instant::now();
                Ok(())
            }
            (&[POINTER_REPORT, x0, x1, x2, x3, y0, y1, y2, y3, buttons], Some(reach)) => {
                let x = u32::from_be_bytes([x0, x1, x2, x3]);
                let y = u32::from_be_bytes([y0, y1, y2, y3]);
                self.device.point(reach, x, y)?;
                self.hold_buttons(buttons)
            }
            (&[WHEEL_REPORT, vertical, horizontal], Some(_)) => {
                self.device.turn_wheel(vertical as i8, horizontal as i8)
            }
            _ => Ok(()),
        }
    }

    /// How long the keys that are down stay down unless the viewer says
    /// something about the keyboard. It is silent about modifiers, so these
    /// alone stay.
    fn keys_left(&self) -> Option<Duration> {
        self.keys.range(..FIRST_MODIFIER).next()?;
        Some(KEY_TIMEOUT.saturating_sub(self.keyboard_heard.elapsed()))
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

/// What the kernel and X call the key with this USB usage.
fn key_map(usage: u8) -> Option<KeyMap> {
    KeyMap::from_usb_code(KEYBOARD_PAGE, usage.into()).ok()
}

/// Spreads a position of the viewer's pointer over what is from `first` to
/// `last`.
fn spread(at: u32, first: i64, last: i64) -> i64 {
    let at = i64::from(at).min(POINTER_RANGE);
    first + (at * (last - first) + POINTER_RANGE / 2) / POINTER_RANGE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::display::Area;
    use std::{sync::Mutex, thread};

    const A: u8 = 0x04;
    const B: u8 = 0x05;
    const SHIFT: u8 = 0xE1;

    /// Writes down what it gets, such as "+4" for the press of a key and
    /// "-b0" for the release of a button.
    #[derive(Clone, Default)]
    struct Paper {
        lines: Arc<Mutex<Vec<String>>>,
    }

    impl Paper {
        fn write(&self, line: String) -> Result<(), Box<dyn Error>> {
            self.lines.lock().unwrap().push(line);
            Ok(())
        }

        fn take(&self) -> String {
            std::mem::take(&mut *self.lines.lock().unwrap()).join(" ")
        }

        /// Waits until `count` things are written.
        fn wait_for(&self, count: usize) -> String {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.lines.lock().unwrap().len() < count && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            self.take()
        }
    }

    impl Device for Paper {
        fn key(&mut self, usage: u8, down: bool) -> Result<(), Box<dyn Error>> {
            self.write(format!("{}{usage}", if down { '+' } else { '-' }))
        }

        fn point(&mut self, _: Reach, x: u32, y: u32) -> Result<(), Box<dyn Error>> {
            self.write(format!("{x},{y}"))
        }

        fn button(&mut self, bit: usize, down: bool) -> Result<(), Box<dyn Error>> {
            self.write(format!("{}b{bit}", if down { '+' } else { '-' }))
        }

        fn turn_wheel(&mut self, up: i8, right: i8) -> Result<(), Box<dyn Error>> {
            self.write(format!("up {up} right {right}"))
        }
    }

    fn desktop() -> (Desktop, Paper) {
        let paper = Paper::default();
        (Desktop::new(Box::new(paper.clone())), paper)
    }

    fn whole_screen() -> Option<Reach> {
        let screen = Area {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        Reach::new(screen, screen)
    }

    pub fn pointer_report(x: u32, y: u32, buttons: u8) -> Vec<u8> {
        let mut report = vec![POINTER_REPORT];
        report.extend(x.to_be_bytes());
        report.extend(y.to_be_bytes());
        report.push(buttons);
        report
    }

    #[test]
    fn a_position_spreads_from_the_first_to_the_last() {
        assert_eq!(spread(0, 1920, 5759), 1920);
        assert_eq!(spread(32_767, 1920, 5759), 5759);
        assert_eq!(spread(16_384, -10, 2149), 1070);
        assert_eq!(spread(u32::MAX, -10, 2149), 2149);
    }

    #[test]
    fn keys_go_down_and_up_once() {
        let (mut desktop, paper) = desktop();
        let mut sends = |message: &[u8], seen| {
            desktop.enter(message).unwrap();
            assert_eq!(paper.take(), seen);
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
    fn only_a_message_about_the_keyboard_keeps_a_key_down() {
        let (mut desktop, _paper) = desktop();
        assert_eq!(desktop.keys_left(), None);
        desktop.enter(&[KEYPRESS_REPORT, SHIFT, 1]).unwrap();
        assert_eq!(desktop.keys_left(), None);
        desktop.enter(&[KEYPRESS_REPORT, A, 1]).unwrap();
        assert!(desktop.keys_left().is_some());

        let heard = desktop.keyboard_heard;
        desktop.enter(&pointer_report(0, 0, 0)).unwrap();
        // Messages cut short.
        desktop.enter(&[KEYPRESS_REPORT, A]).unwrap();
        desktop.enter(&[]).unwrap();
        assert_eq!(desktop.keyboard_heard, heard);
        desktop.enter(&[KEYPRESS_KEEP_ALIVE]).unwrap();
        assert!(desktop.keyboard_heard > heard);
    }

    #[test]
    fn the_mouse_needs_the_place_of_the_display() {
        let (mut desktop, paper) = desktop();
        let left = (-1_i8).to_be_bytes()[0];
        desktop.enter(&pointer_report(1, 2, 1)).unwrap();
        desktop.enter(&[WHEEL_REPORT, 2, left]).unwrap();
        assert_eq!(paper.take(), "");

        desktop.show(whole_screen()).unwrap();
        desktop.enter(&pointer_report(1, 2, 0b101)).unwrap();
        desktop.enter(&pointer_report(3, 4, 0b100)).unwrap();
        desktop.enter(&[WHEEL_REPORT, 2, left]).unwrap();
        assert_eq!(paper.take(), "1,2 +b0 +b2 3,4 -b0 up 2 right -1");

        // The display is gone while a button is held.
        desktop.show(None).unwrap();
        assert_eq!(paper.take(), "-b2");
    }

    #[test]
    fn nothing_stays_held_without_the_viewer() {
        let (desktop, paper) = desktop();
        let (mut input, session) = Input::new();
        thread::scope(|scope| {
            scope.spawn(move || session.control(desktop).unwrap());
            input.enter(vec![KEYPRESS_REPORT, SHIFT, 1]).unwrap();
            input.enter(vec![KEYPRESS_REPORT, A, 1]).unwrap();
            // It goes silent: the key goes up by itself, Shift does not.
            assert_eq!(paper.wait_for(3), "+225 +4 -4");
            input.show(whole_screen()).unwrap();
            input.enter(pointer_report(1, 2, 1)).unwrap();
            assert_eq!(paper.wait_for(2), "1,2 +b0");
            drop(input);
        });
        assert_eq!(paper.take(), "-225 -b0");
    }

    #[test]
    fn what_waits_when_the_viewer_leaves_is_not_entered() {
        let (desktop, paper) = desktop();
        let (input, session) = Input::new();
        input.enter(vec![KEYPRESS_REPORT, A, 1]).unwrap();
        drop(input);
        session.control(desktop).unwrap();
        assert_eq!(paper.take(), "");
    }
}
