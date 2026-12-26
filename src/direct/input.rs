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
    sync::{mpsc, Arc, Weak},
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
    wrapper::ConnectionExt as _,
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
/// viewer sends every 50 ms while a key is held. The X server repeats a held
/// key by itself, so with a longer time a connection that fails would type on
/// for longer.
const KEY_TIMEOUT: Duration = Duration::from_millis(250);
/// How many messages can wait. The X server is stuck when there are more.
const MOST_WAITING: usize = 64;

/// What a viewer can control.
#[derive(Default)]
pub struct Control {
    pub keyboard: bool,
    pub mouse: bool,
}

/// What a viewer can control while the display with this area is shown. Without
/// the area, nothing tells where the pointer belongs.
pub fn control(area: Option<Area>) -> Control {
    let keyboard = on_x11();
    Control {
        keyboard,
        mouse: keyboard && area.is_some(),
    }
}

/// The network's end of a viewer's input. Once it is dropped, what the
/// viewer holds is released, and what still waits is not entered.
pub struct Input {
    /// Tells the thread that the viewer is there. The channel does not: it
    /// hands out what waits in it before it says that its sender is gone.
    /// This goes first when both are dropped.
    _viewer: Arc<()>,
    orders: mpsc::SyncSender<Order>,
}

/// The thread's end of a viewer's input.
pub struct Session {
    orders: mpsc::Receiver<Order>,
    viewer: Weak<()>,
}

enum Order {
    /// Enter what this HID message says.
    Enter(Vec<u8>),
    /// The viewer sees this part of the X screen. None while it sees none,
    /// or a display whose place is not known: the mouse does nothing then,
    /// since a click could hit anything.
    Show(Option<Area>),
    ReleaseAll,
}

impl Input {
    pub fn new() -> (Self, Session) {
        let (sender, orders) = mpsc::sync_channel(MOST_WAITING);
        let viewer = Arc::new(());
        let session = Session {
            orders,
            viewer: Arc::downgrade(&viewer),
        };
        let input = Self {
            _viewer: viewer,
            orders: sender,
        };
        (input, session)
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
        match self.orders.try_send(order) {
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
    fn serve(&self) -> Result<(), Box<dyn Error>> {
        if self.abandoned() {
            return Ok(());
        }
        if !on_x11() {
            return Err("only an X11 session takes input".into());
        }
        self.control(Desktop::open(None)?)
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
                desktop.release_all()?;
                // A server that sees the connection end does not read what
                // is left in it, so the thread waits for an answer.
                return Ok(desktop.connection.sync()?);
            }
            match order {
                Ok(Order::Enter(message)) => desktop.enter(&message)?,
                Ok(Order::Show(area)) => desktop.show(area)?,
                Ok(Order::ReleaseAll) => desktop.release_all()?,
                // Either the keys are due, or the viewer has just left.
                Err(_) => {}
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

    fn show(&mut self, area: Option<Area>) -> Result<(), Box<dyn Error>> {
        self.area = area;
        if area.is_none() {
            self.hold_buttons(0)?;
        }
        self.finish()
    }

    /// Enters what a HID message says; a message of another type is ignored.
    fn enter(&mut self, message: &[u8]) -> Result<(), Box<dyn Error>> {
        match (message, self.area) {
            (&[KEYBOARD_REPORT, modifiers, ref keys @ ..], _) => {
                self.keyboard_heard = Instant::now();
                let modifiers = (0..8).filter(|bit| modifiers & (1 << bit) != 0);
                let held = modifiers.map(|bit| FIRST_MODIFIER + bit);
                self.hold_keys(held.chain(keys.iter().copied()).collect())?;
            }
            (&[KEYPRESS_REPORT, usage, pressed], _) => {
                self.keyboard_heard = Instant::now();
                if pressed != 0 {
                    self.press(usage)?;
                } else {
                    self.release(usage)?;
                }
            }
            (&[KEYPRESS_KEEP_ALIVE], _) => {
                self.keyboard_heard = Instant::now();
                return Ok(());
            }
            (&[POINTER_REPORT, x0, x1, x2, x3, y0, y1, y2, y3, buttons], Some(area)) => {
                let x = u32::from_be_bytes([x0, x1, x2, x3]);
                let y = u32::from_be_bytes([y0, y1, y2, y3]);
                let (x, y) = place(area, x, y);
                self.fake(MOTION_NOTIFY_EVENT, 0, x, y)?;
                self.hold_buttons(buttons)?;
            }
            (&[WHEEL_REPORT, vertical, horizontal], Some(_)) => {
                for (notches, buttons) in [vertical, horizontal].into_iter().zip(WHEEL) {
                    let notches = notches as i8;
                    let button = buttons[usize::from(notches < 0)];
                    for _ in 0..notches.unsigned_abs() {
                        self.fake(BUTTON_PRESS_EVENT, button, 0, 0)?;
                        self.fake(BUTTON_RELEASE_EVENT, button, 0, 0)?;
                    }
                }
            }
            _ => return Ok(()),
        }
        self.finish()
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
        for usage in &self.keys - &held {
            self.release(usage)?;
        }
        for &usage in held.iter().rev() {
            self.press(usage)?;
        }
        Ok(())
    }

    /// Presses a key that is up, if X has it.
    fn press(&mut self, usage: u8) -> Result<(), Box<dyn Error>> {
        match self.keycode(usage) {
            Some(keycode) if self.keys.insert(usage) => self.fake(KEY_PRESS_EVENT, keycode, 0, 0),
            _ => Ok(()),
        }
    }

    /// Releases a key that is down.
    fn release(&mut self, usage: u8) -> Result<(), Box<dyn Error>> {
        match self.keycode(usage) {
            Some(keycode) if self.keys.remove(&usage) => {
                self.fake(KEY_RELEASE_EVENT, keycode, 0, 0)
            }
            _ => Ok(()),
        }
    }

    /// The X keycode of a key. The table has the keycodes of the evdev
    /// driver, which X servers on Linux use, and 0 for a key without one.
    fn keycode(&self, usage: u8) -> Option<u8> {
        let key = KeyMap::from_usb_code(KEYBOARD_PAGE, usage.into()).ok()?;
        let setup = self.connection.setup();
        let known = setup.min_keycode..=setup.max_keycode;
        let keycode = u8::try_from(key.xkb).ok()?;
        known.contains(&keycode).then_some(keycode)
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
    use x11rb::protocol::xproto::{
        ConnectionExt as _, CreateWindowAux, EventMask, InputFocus, WindowClass,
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

        /// Checks what arrives, such as "+38" for the press of a key and
        /// "-b1" for the release of a button, and that nothing else does.
        #[track_caller]
        fn expect(&self, expected: &str) {
            let deadline = Instant::now() + Duration::from_secs(1);
            let mut seen = self.arrived();
            while seen.len() < expected.len() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
                seen += &self.arrived();
            }
            thread::sleep(Duration::from_millis(20));
            seen += &self.arrived();
            assert_eq!(seen.trim_end(), expected);
        }

        fn arrived(&self) -> String {
            let mut seen = String::new();
            while let Some(event) = self.connection.poll_for_event().unwrap() {
                seen += &match event {
                    Event::KeyPress(key) => format!("+{} ", key.detail),
                    Event::KeyRelease(key) => format!("-{} ", key.detail),
                    Event::ButtonPress(button) => format!("+b{} ", button.detail),
                    Event::ButtonRelease(button) => format!("-b{} ", button.detail),
                    _ => continue,
                };
            }
            seen
        }

        fn pointer(&self) -> (i16, i16) {
            let at = self.connection.query_pointer(self.root).unwrap();
            let at = at.reply().unwrap();
            (at.root_x, at.root_y)
        }
    }

    const A: u8 = 0x04;
    const B: u8 = 0x05;
    const SHIFT: u8 = 0xE1;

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
        check_keys(&observer, &mut desktop);
        check_mouse(&observer, &mut desktop);
        check_ends(&observer, &name);
    }

    fn check_keys(observer: &Observer, desktop: &mut Desktop) {
        let mut sends = |message: &[u8], seen| {
            desktop.enter(message).unwrap();
            observer.expect(seen);
        };

        // A key goes down once, however often the viewer says so.
        sends(&[KEYPRESS_REPORT, A, 1], "+38");
        sends(&[KEYPRESS_REPORT, A, 1], "");
        sends(&[KEYPRESS_REPORT, A, 0], "-38");

        // A report replaces what is held, and keeps what stays held. Shift
        // goes down before the key and up after it.
        sends(&[KEYBOARD_REPORT, 0b10, A], "+50 +38");
        sends(&[KEYBOARD_REPORT, 0b10, B], "-38 +56");
        sends(&[KEYBOARD_REPORT, 0], "-56 -50");

        // Input goes on while another program holds the server.
        observer.connection.grab_server().unwrap().check().unwrap();
        sends(&[KEYPRESS_REPORT, A, 1], "+38");
        sends(&[KEYPRESS_REPORT, A, 0], "-38");
        let released = observer.connection.ungrab_server().unwrap();
        released.check().unwrap();

        // The mouse and messages cut short say nothing about the keyboard.
        let heard = desktop.keyboard_heard;
        desktop.enter(&pointer_report(0, 0, 0)).unwrap();
        desktop.enter(&[KEYPRESS_REPORT, A]).unwrap();
        desktop.enter(&[]).unwrap();
        assert_eq!(desktop.keyboard_heard, heard);
        desktop.enter(&[KEYPRESS_KEEP_ALIVE]).unwrap();
        assert!(desktop.keyboard_heard > heard);

        // Keys that X does not have, of which the table knows the first.
        desktop.enter(&[KEYPRESS_REPORT, 0x32, 1]).unwrap();
        desktop.enter(&[KEYPRESS_REPORT, 0xFF, 1]).unwrap();
        observer.expect("");
        assert!(desktop.keys.is_empty());
    }

    fn check_mouse(observer: &Observer, desktop: &mut Desktop) {
        let area = Area {
            x: 100,
            y: 50,
            width: 400,
            height: 300,
        };
        let left = (-1_i8).to_be_bytes()[0];

        // Without a place in the X screen, the mouse does nothing.
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        desktop.enter(&[WHEEL_REPORT, 2, left]).unwrap();
        observer.expect("");

        desktop.show(Some(area)).unwrap();
        desktop.enter(&pointer_report(0, 32_767, 0b101)).unwrap();
        observer.expect("+b1 +b2");
        assert_eq!(observer.pointer(), (100, 349));
        desktop.enter(&pointer_report(32_767, 0, 0b100)).unwrap();
        observer.expect("-b1");
        assert_eq!(observer.pointer(), (499, 50));
        desktop.enter(&[WHEEL_REPORT, 2, left]).unwrap();
        observer.expect("+b4 -b4 +b4 -b4 +b6 -b6");

        // The display is gone while a button is held.
        desktop.show(None).unwrap();
        observer.expect("-b2");
    }

    fn check_ends(observer: &Observer, name: &str) {
        // The viewer goes silent: the key goes up by itself, Shift does not.
        // Then it leaves.
        let (input, session) = Input::new();
        let desktop = Desktop::open(Some(name)).unwrap();
        thread::scope(|scope| {
            scope.spawn(move || session.control(desktop).unwrap());
            input.enter(vec![KEYPRESS_REPORT, SHIFT, 1]).unwrap();
            input.enter(vec![KEYPRESS_REPORT, A, 1]).unwrap();
            observer.expect("+50 +38 -38");
            drop(input);
            observer.expect("-50");
        });

        // The last releases arrive although the connection ends after them.
        // The server can see either first, so one time proves nothing.
        for _ in 0..50 {
            let (input, session) = Input::new();
            let desktop = Desktop::open(Some(name)).unwrap();
            thread::scope(|scope| {
                scope.spawn(move || session.control(desktop).unwrap());
                input.enter(vec![KEYPRESS_REPORT, SHIFT, 1]).unwrap();
                observer.expect("+50");
                drop(input);
                observer.expect("-50");
            });
        }

        // What a viewer sent before it left is not entered afterwards.
        let (input, session) = Input::new();
        input.enter(vec![KEYPRESS_REPORT, A, 1]).unwrap();
        input.enter(vec![KEYPRESS_REPORT, A, 0]).unwrap();
        drop(input);
        let desktop = Desktop::open(Some(name)).unwrap();
        session.control(desktop).unwrap();
        observer.expect("");
    }
}
