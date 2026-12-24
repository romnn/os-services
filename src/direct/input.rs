//! Enters the keyboard and mouse input of a viewer into the X server, with
//! XTEST, on a thread that waits for the server in place of the network.
//!
//! The messages are the HID messages that a viewer sends to a JetKVM. Keys
//! go by their position, as over USB, so the layout of the desktop applies.
//! The thread knows what a viewer holds, and releases it when the viewer is
//! gone.

use crate::services::accessibility::on_x11;
use crate::video::display::Area;
use keycode::KeyMap;
use std::{
    collections::BTreeSet,
    error::Error,
    sync::mpsc,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{
            Window, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
            MOTION_NOTIFY_EVENT,
        },
        xtest::ConnectionExt as _,
        Event,
    },
    rust_connection::RustConnection,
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
/// The X buttons for the bits of a pointer report: left, right, middle, back
/// and forward.
const BUTTONS: [u8; 5] = [1, 3, 2, 8, 9];
/// The X buttons that turn the wheel: up, down, right and left.
const WHEEL: [[u8; 2]; 2] = [[4, 5], [7, 6]];

/// How long a key stays down without a word about the keyboard, which the
/// viewer sends every 50 ms while a key is held. One lost packet arrives
/// again within this time. The X server repeats a held key by itself, so a
/// longer time would type on for longer when the connection fails.
const KEY_TIMEOUT: Duration = Duration::from_millis(250);
/// How many messages can wait. The X server is stuck when there are more.
const MOST_WAITING: usize = 64;

/// The network's end of a viewer's input. What the viewer holds is released
/// once it is dropped.
pub struct Input(mpsc::SyncSender<Order>);

/// The thread's end of a viewer's input.
pub struct Session(mpsc::Receiver<Order>);

enum Order {
    /// Enter what this HID message says.
    Enter(Vec<u8>),
    /// The viewer sees this part of the X screen, if it is known.
    Show(Option<Area>),
    ReleaseAll,
}

impl Input {
    pub fn new() -> (Self, Session) {
        let (sender, receiver) = mpsc::sync_channel(MOST_WAITING);
        (Self(sender), Session(receiver))
    }

    pub fn enter(&self, message: Vec<u8>) -> Result<(), Box<dyn Error>> {
        self.send(Order::Enter(message))
    }

    pub fn show(&self, area: Option<Area>) -> Result<(), Box<dyn Error>> {
        self.send(Order::Show(area))
    }

    pub fn release_all(&self) -> Result<(), Box<dyn Error>> {
        self.send(Order::ReleaseAll)
    }

    fn send(&self, order: Order) -> Result<(), Box<dyn Error>> {
        match self.0.try_send(order) {
            Err(mpsc::TrySendError::Full(_)) => Err("the X server takes no input".into()),
            // The thread said why the desktop takes no input. The viewer
            // still sees the screen.
            Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => Ok(()),
        }
    }
}

/// Serves the sessions one after the other.
pub fn run(sessions: mpsc::Receiver<Session>) {
    for session in sessions {
        if let Err(error) = session.serve() {
            eprintln!("direct: the viewer cannot control the desktop: {error}");
        }
    }
}

impl Session {
    /// Enters the viewer's input until the viewer is gone.
    fn serve(&self) -> Result<(), Box<dyn Error>> {
        if !on_x11() {
            return Err("only an X11 session takes input".into());
        }
        let mut desktop = Desktop::open(None)?;
        loop {
            let order = match desktop.keys_expire() {
                Some(at) => self
                    .0
                    .recv_timeout(at.saturating_duration_since(Instant::now())),
                None => self.0.recv().map_err(Into::into),
            };
            match order {
                Ok(Order::Enter(message)) => desktop.enter(&message)?,
                Ok(Order::Show(area)) => desktop.area = area,
                Ok(Order::ReleaseAll) => desktop.release_all()?,
                Err(mpsc::RecvTimeoutError::Timeout) => desktop.release_keys()?,
                Err(mpsc::RecvTimeoutError::Disconnected) => return desktop.release_all(),
            }
        }
    }
}

/// The X server and what the viewer holds on it.
struct Desktop {
    connection: RustConnection,
    root: Window,
    /// The part of the X screen that the viewer sees.
    area: Option<Area>,
    /// The USB usages of the keys that are down.
    keys: BTreeSet<u8>,
    /// The bits of the buttons that are down.
    buttons: u8,
    /// When the viewer last said something about the keyboard.
    keyboard_heard: Instant,
}

impl Desktop {
    /// Connects to the X server of this name, or else to the one that
    /// DISPLAY names.
    fn open(name: Option<&str>) -> Result<Self, Box<dyn Error>> {
        let (connection, screen) = x11rb::connect(name)?;
        // A window manager can hold the server for itself while it moves a
        // window. Input goes on all the same, or the move would never end.
        connection.xtest_grab_control(true)?.check()?;
        Ok(Self {
            root: connection.setup().roots[screen].root,
            connection,
            area: None,
            keys: BTreeSet::new(),
            buttons: 0,
            keyboard_heard: Instant::now(),
        })
    }

    /// Enters what a HID message says; a message of another type is ignored.
    fn enter(&mut self, message: &[u8]) -> Result<(), Box<dyn Error>> {
        if let [KEYBOARD_REPORT | KEYPRESS_REPORT | KEYPRESS_KEEP_ALIVE, ..] = message {
            self.keyboard_heard = Instant::now();
        }
        match *message {
            [KEYBOARD_REPORT, modifiers, ref keys @ ..] => {
                let modifiers = (0..8).filter(|bit| modifiers & (1 << bit) != 0);
                let keys = keys.iter().copied().filter(|&usage| usage != 0);
                let held = modifiers.map(|bit| FIRST_MODIFIER + bit).chain(keys);
                self.hold_keys(held.collect())?;
            }
            [KEYPRESS_REPORT, usage, pressed] => {
                let mut held = self.keys.clone();
                if pressed != 0 {
                    held.insert(usage);
                } else {
                    held.remove(&usage);
                }
                self.hold_keys(held)?;
            }
            [POINTER_REPORT, x0, x1, x2, x3, y0, y1, y2, y3, buttons] => {
                // Without a place for the pointer, a click could hit anything.
                let Some(area) = self.area else {
                    return Ok(());
                };
                let x = u32::from_be_bytes([x0, x1, x2, x3]);
                let y = u32::from_be_bytes([y0, y1, y2, y3]);
                let (x, y) = place(area, x, y);
                self.fake(MOTION_NOTIFY_EVENT, 0, x, y)?;
                self.hold_buttons(buttons)?;
            }
            [WHEEL_REPORT, vertical, horizontal] => {
                for (notches, buttons) in [vertical, horizontal].into_iter().zip(WHEEL) {
                    let notches = notches as i8;
                    let button = buttons[usize::from(notches < 0)];
                    for _ in 0..notches.unsigned_abs() {
                        self.fake(BUTTON_PRESS_EVENT, button, 0, 0)?;
                        self.fake(BUTTON_RELEASE_EVENT, button, 0, 0)?;
                    }
                }
            }
            _ => {}
        }
        self.finish()
    }

    /// When the keys that are down are released unless the viewer says
    /// something about the keyboard. It is silent about modifiers, so these
    /// alone stay.
    fn keys_expire(&self) -> Option<Instant> {
        let mut keys = self.keys.range(..FIRST_MODIFIER);
        keys.next().map(|_| self.keyboard_heard + KEY_TIMEOUT)
    }

    /// Releases every key but the modifiers.
    fn release_keys(&mut self) -> Result<(), Box<dyn Error>> {
        self.hold_keys(self.keys.range(FIRST_MODIFIER..).copied().collect())?;
        self.finish()
    }

    fn release_all(&mut self) -> Result<(), Box<dyn Error>> {
        self.hold_keys(BTreeSet::new())?;
        self.hold_buttons(0)?;
        self.finish()
    }

    /// Makes `held` the keys that are down. The modifiers, which have the
    /// last usages, go down before the other keys and up after them.
    fn hold_keys(&mut self, held: BTreeSet<u8>) -> Result<(), Box<dyn Error>> {
        for &usage in self.keys.difference(&held) {
            self.fake_key(KEY_RELEASE_EVENT, usage)?;
        }
        for &usage in held
            .iter()
            .rev()
            .filter(|&usage| !self.keys.contains(usage))
        {
            self.fake_key(KEY_PRESS_EVENT, usage)?;
        }
        self.keys = held;
        Ok(())
    }

    fn hold_buttons(&mut self, held: u8) -> Result<(), Box<dyn Error>> {
        for (bit, button) in BUTTONS.into_iter().enumerate() {
            let (was, is) = (self.buttons >> bit & 1, held >> bit & 1);
            if was != is {
                let event = [BUTTON_RELEASE_EVENT, BUTTON_PRESS_EVENT][usize::from(is)];
                self.fake(event, button, 0, 0)?;
            }
        }
        self.buttons = held;
        Ok(())
    }

    /// Presses or releases a key, unless X has no keycode for it. The table
    /// has the keycodes of the evdev driver, which X servers on Linux use.
    fn fake_key(&self, event: u8, usage: u8) -> Result<(), Box<dyn Error>> {
        let keycode = KeyMap::from_usb_code(KEYBOARD_PAGE, usage.into())
            .ok()
            .and_then(|key| u8::try_from(key.xkb).ok());
        match keycode {
            Some(keycode) => self.fake(event, keycode, 0, 0),
            None => Ok(()),
        }
    }

    fn fake(&self, event: u8, detail: u8, x: i16, y: i16) -> Result<(), Box<dyn Error>> {
        self.connection
            .xtest_fake_input(event, detail, 0, self.root, x, y, 0)?;
        Ok(())
    }

    /// Hands the input to the server, and takes what it sent: errors, and
    /// the events that every client gets.
    fn finish(&self) -> Result<(), Box<dyn Error>> {
        self.connection.flush()?;
        while let Some(event) = self.connection.poll_for_event()? {
            if let Event::Error(error) = event {
                eprintln!("direct: the X server refused input: {error:?}");
            }
        }
        Ok(())
    }
}

/// Where a pointer position is on the X screen.
fn place(area: Area, x: u32, y: u32) -> (i16, i16) {
    let along = |start: i32, length: u32, at: u32| {
        let last = i64::from(length.max(1) - 1);
        let at = i64::from(at).min(POINTER_RANGE);
        (i64::from(start) + (at * last + POINTER_RANGE / 2) / POINTER_RANGE) as i16
    };
    (along(area.x, area.width, x), along(area.y, area.height, y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use x11rb::{
        protocol::xproto::{
            ConnectionExt as _, CreateWindowAux, EventMask, InputFocus, WindowClass,
        },
        wrapper::ConnectionExt as _,
    };

    #[test]
    fn the_pointer_reaches_every_edge_of_the_display() {
        let area = Area {
            x: 1920,
            y: -10,
            width: 3840,
            height: 2160,
        };
        assert_eq!(place(area, 0, 0), (1920, -10));
        assert_eq!(place(area, 32_767, 32_767), (1920 + 3839, -10 + 2159));
        assert_eq!(place(area, 16_384, u32::MAX), (1920 + 1920, -10 + 2159));
    }

    /// A window over the whole screen that tells what input reaches it.
    struct Observer {
        connection: RustConnection,
        root: Window,
    }

    impl Observer {
        fn open(name: &str) -> Self {
            let (connection, screen) = x11rb::connect(Some(name)).unwrap();
            let screen = &connection.setup().roots[screen];
            let (root, visual) = (screen.root, screen.root_visual);
            let (width, height) = (screen.width_in_pixels, screen.height_in_pixels);
            let window = connection.generate_id().unwrap();
            let events = EventMask::KEY_PRESS
                | EventMask::KEY_RELEASE
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE;
            let options = CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(events);
            let class = WindowClass::INPUT_OUTPUT;
            connection
                .create_window(
                    0, window, root, 0, 0, width, height, 0, class, visual, &options,
                )
                .unwrap();
            connection.map_window(window).unwrap();
            connection.sync().unwrap();
            let focus = InputFocus::POINTER_ROOT;
            connection
                .set_input_focus(focus, window, x11rb::CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
            Self { connection, root }
        }

        /// Gives the server the time to handle the input of the other
        /// connection.
        fn wait(&self) {
            thread::sleep(Duration::from_millis(50));
            self.connection.sync().unwrap();
        }

        /// What arrived since the last call, such as "+38" for the press of
        /// a key and "-b1" for the release of a button.
        fn seen(&self) -> String {
            self.wait();
            let mut seen = Vec::new();
            while let Some(event) = self.connection.poll_for_event().unwrap() {
                match event {
                    Event::KeyPress(key) => seen.push(format!("+{}", key.detail)),
                    Event::KeyRelease(key) => seen.push(format!("-{}", key.detail)),
                    Event::ButtonPress(button) => seen.push(format!("+b{}", button.detail)),
                    Event::ButtonRelease(button) => seen.push(format!("-b{}", button.detail)),
                    _ => {}
                }
            }
            seen.join(" ")
        }

        fn pointer(&self) -> (i16, i16) {
            self.wait();
            let at = self.connection.query_pointer(self.root).unwrap();
            let at = at.reply().unwrap();
            (at.root_x, at.root_y)
        }
    }

    fn pointer_report(x: u32, y: u32, buttons: u8) -> Vec<u8> {
        let mut report = vec![POINTER_REPORT];
        report.extend(x.to_be_bytes());
        report.extend(y.to_be_bytes());
        report.push(buttons);
        report
    }

    #[test]
    #[ignore = "takes over the X server that IPKVM_TEST_DISPLAY names"]
    fn the_desktop_gets_what_the_viewer_does() {
        let name = std::env::var("IPKVM_TEST_DISPLAY").unwrap();
        let observer = Observer::open(&name);
        let mut desktop = Desktop::open(Some(&name)).unwrap();
        let (a, b, shift) = (0x04, 0x05, 0xE1);
        let mut sends = |message: &[u8], seen: &str| {
            desktop.enter(message).unwrap();
            assert_eq!(observer.seen(), seen, "after {message:?}");
        };

        // A key goes down once, however often the viewer says so.
        sends(&[KEYPRESS_REPORT, a, 1], "+38");
        sends(&[KEYPRESS_REPORT, a, 1], "");
        sends(&[KEYPRESS_REPORT, a, 0], "-38");

        // A report replaces what is held, and keeps what stays held. Shift
        // goes down before the key and up after it.
        sends(&[KEYBOARD_REPORT, 0b10, a], "+50 +38");
        sends(&[KEYBOARD_REPORT, 0b10, b], "-38 +56");
        sends(&[KEYBOARD_REPORT, 0], "-56 -50");

        // Keys that X does not have, and messages cut short, do nothing.
        sends(&[KEYPRESS_REPORT, 0xFF, 1], "");
        sends(&[KEYPRESS_REPORT, a], "");
        sends(&[], "");

        // Two notches up and one to the left.
        let left = (-1_i8).to_be_bytes()[0];
        sends(&[WHEEL_REPORT, 2, left], "+b4 -b4 +b4 -b4 +b6 -b6");

        // Input goes on while another program holds the server.
        observer.connection.grab_server().unwrap();
        sends(&[KEYPRESS_REPORT, a, 1], "+38");
        observer.connection.ungrab_server().unwrap();

        // Only the keyboard keeps a key down, and a modifier stays.
        sends(&[KEYPRESS_REPORT, shift, 1], "+50");
        let expire = desktop.keys_expire();
        desktop.enter(&pointer_report(0, 0, 0)).unwrap();
        assert_eq!(desktop.keys_expire(), expire);
        desktop.enter(&[KEYPRESS_KEEP_ALIVE]).unwrap();
        assert!(desktop.keys_expire() > expire);
        desktop.release_keys().unwrap();
        assert_eq!(observer.seen(), "-38");
        assert_eq!(desktop.keys_expire(), None);

        check_pointer(&observer, &mut desktop);

        // The viewer is gone while it holds Shift and a button.
        desktop.release_all().unwrap();
        assert_eq!(observer.seen(), "-50 -b2");
    }

    fn check_pointer(observer: &Observer, desktop: &mut Desktop) {
        // Nobody knows where a click goes until the display has a place.
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        assert_eq!(observer.seen(), "");

        desktop.area = Some(Area {
            x: 100,
            y: 50,
            width: 400,
            height: 300,
        });
        desktop.enter(&pointer_report(0, 32_767, 0b101)).unwrap();
        assert_eq!(observer.pointer(), (100, 349));
        assert_eq!(observer.seen(), "+b1 +b2");
        desktop.enter(&pointer_report(32_767, 0, 0b100)).unwrap();
        assert_eq!(observer.pointer(), (499, 50));
        assert_eq!(observer.seen(), "-b1");
    }
}
