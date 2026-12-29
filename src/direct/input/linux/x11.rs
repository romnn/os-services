//! Input for an X server, through its XTEST extension.

use crate::direct::input::{self, key_map, Bounds, Device, Source};
use crate::video::{display::CaptureTarget, x11};
use std::error::Error;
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

/// The X buttons for the bits of a pointer report.
const BUTTONS: [u8; input::BUTTONS] = [1, 3, 2, 8, 9];
/// The X buttons that turn the wheel: up, down, right and left.
const WHEEL: [[u8; 2]; 2] = [[4, 5], [7, 6]];

pub struct XServer {
    connection: RustConnection,
    root: Window,
    /// The whole X screen, as large as it was when the viewer came.
    whole: Bounds,
    /// The RandR name of the output the viewer sees.
    output: Option<String>,
    /// Where it is now, until the server reports a change.
    bounds: Option<Bounds>,
}

impl XServer {
    /// Connects to the X server of this name, or else to the one that
    /// DISPLAY names.
    pub fn open(name: Option<&str>) -> Result<Self, Box<dyn Error>> {
        let (connection, screen) = x11rb::connect(name)?;
        // A window manager can hold the server for itself while it moves a
        // window. Input goes on all the same, or the move would never end.
        connection.xtest_grab_control(true)?.check()?;
        let screen = &connection.setup().roots[screen];
        x11::watch_outputs(&connection, screen.root)?;
        let size = (screen.width_in_pixels, screen.height_in_pixels);
        let whole = Bounds::new((0, 0), (size.0.into(), size.1.into()));
        Ok(Self {
            root: screen.root,
            whole,
            connection,
            output: None,
            bounds: None,
        })
    }

    /// Hands one event to the server.
    fn fake(&mut self, event: u8, detail: u8, x: i16, y: i16) -> Result<(), Box<dyn Error>> {
        self.connection
            .xtest_fake_input(event, detail, 0, self.root, x, y, 0)?;
        self.connection.flush()?;
        self.take_events()
    }

    /// Takes what the server sent.
    fn take_events(&mut self) -> Result<(), Box<dyn Error>> {
        while let Some(event) = self.connection.poll_for_event()? {
            match event {
                Event::Error(error) => eprintln!("direct: the X server refused input: {error:?}"),
                Event::RandrNotify(_) | Event::RandrScreenChangeNotify(_) => self.bounds = None,
                _ => {}
            }
        }
        Ok(())
    }

    /// The X keycode of a key. The table has the keycodes of the evdev
    /// driver, which X servers on Linux use, and 0 for a key without one.
    fn keycode(&self, usage: u8) -> Option<u8> {
        let setup = self.connection.setup();
        let known = setup.min_keycode..=setup.max_keycode;
        let keycode = u8::try_from(key_map(usage)?.xkb).ok()?;
        known.contains(&keycode).then_some(keycode)
    }
}

impl Drop for XServer {
    fn drop(&mut self) {
        // A server that sees the connection end does not read what is left
        // in it, so this waits for an answer.
        let _ = self.connection.sync();
    }
}

impl Device for XServer {
    fn show(&mut self, source: &Source) -> Result<(), Box<dyn Error>> {
        self.output = match &source.target {
            CaptureTarget::X11 { output, .. } => Some(output.clone()),
            CaptureTarget::Drm { .. } => None,
        };
        self.bounds = None;
        Ok(())
    }

    fn whole(&self) -> Option<Bounds> {
        Some(self.whole)
    }

    fn bounds(&mut self) -> Result<Option<Bounds>, Box<dyn Error>> {
        self.take_events()?;
        let Some(output) = &self.output else {
            return Ok(None);
        };
        if self.bounds.is_none() {
            // The server can lose the output during the lookup.
            let shown = x11::shown_by_name(&self.connection, self.root, output).unwrap_or(None);
            self.bounds = shown.map(|shown| Bounds::on_the_x_screen(shown.area));
            self.take_events()?;
        }
        Ok(self.bounds)
    }

    fn key(&mut self, usage: u8, down: bool) -> Result<(), Box<dyn Error>> {
        let event = [KEY_RELEASE_EVENT, KEY_PRESS_EVENT][usize::from(down)];
        match self.keycode(usage) {
            Some(keycode) => self.fake(event, keycode, 0, 0),
            None => Ok(()),
        }
    }

    fn point(&mut self, x: i32, y: i32) -> Result<bool, Box<dyn Error>> {
        self.fake(MOTION_NOTIFY_EVENT, 0, x as i16, y as i16)?;
        Ok(true)
    }

    fn button(&mut self, bit: usize, down: bool) -> Result<(), Box<dyn Error>> {
        let event = [BUTTON_RELEASE_EVENT, BUTTON_PRESS_EVENT][usize::from(down)];
        self.fake(event, BUTTONS[bit], 0, 0)
    }

    fn turn_wheel(&mut self, up: i8, right: i8) -> Result<(), Box<dyn Error>> {
        for (notches, buttons) in [up, right].into_iter().zip(WHEEL) {
            let button = buttons[usize::from(notches < 0)];
            for _ in 0..notches.unsigned_abs() {
                self.fake(BUTTON_PRESS_EVENT, button, 0, 0)?;
                self.fake(BUTTON_RELEASE_EVENT, button, 0, 0)?;
            }
        }
        Ok(())
    }

    fn fine_wheel(&self) -> bool {
        false
    }

    fn scroll(&mut self, _: i32, _: i32) -> Result<(), Box<dyn Error>> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::input::{
        tests::{first, pointer_report, waker, LAST},
        Desktop, Input, KEYPRESS_REPORT,
    };
    use std::{
        thread,
        time::{Duration, Instant},
    };
    use x11rb::protocol::{
        randr::{ConnectionExt as _, Rotation, SetConfig},
        xproto::{ConnectionExt as _, CreateWindowAux, EventMask, InputFocus, WindowClass},
    };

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
    const SHIFT: u8 = 0xE1;

    #[test]
    #[ignore = "takes over the X server that IPKVM_TEST_DISPLAY names"]
    fn the_x_server_gets_what_the_viewer_does() {
        let name = std::env::var("IPKVM_TEST_DISPLAY").unwrap();
        let observer = Observer::open(&name);
        let mut server = XServer::open(Some(&name)).unwrap();
        let mut desktop = Desktop::new(&mut server);
        check_keys(&observer, &mut desktop);
        check_mouse(&observer, &name);
        check_grab(&observer, &mut desktop);
        check_end(&observer, &name);
    }

    fn check_keys(observer: &Observer, desktop: &mut Desktop) {
        let mut sends = |message: &[u8], seen| {
            desktop.enter(message).unwrap();
            observer.expect(seen);
        };
        sends(&[KEYPRESS_REPORT, A, 1], "+38");
        sends(&[KEYPRESS_REPORT, A, 0], "-38");

        // Input goes on while another program holds the server.
        observer.connection.grab_server().unwrap().check().unwrap();
        sends(&[KEYPRESS_REPORT, A, 1], "+38");
        sends(&[KEYPRESS_REPORT, A, 0], "-38");
        let released = observer.connection.ungrab_server().unwrap();
        released.check().unwrap();

        // Keys that X does not have, of which the table knows the first.
        sends(&[KEYPRESS_REPORT, 0x32, 1], "");
        sends(&[KEYPRESS_REPORT, 0xFF, 1], "");
    }

    fn check_mouse(observer: &Observer, name: &str) {
        let mut server = XServer::open(Some(name)).unwrap();
        server.point(100, 349).unwrap();
        for down in [true, false] {
            server.button(0, down).unwrap();
            server.button(2, down).unwrap();
        }
        observer.expect("+b1 +b2 -b1 -b2");
        assert_eq!(observer.pointer(), (100, 349));
        assert!(!server.fine_wheel());
        server.turn_wheel(2, -1).unwrap();
        observer.expect("+b4 -b4 +b4 -b4 +b6 -b6");
    }

    /// A window manager holds the server while a button moves a window. A
    /// display that changes meanwhile must not hold up the release.
    fn check_grab(observer: &Observer, desktop: &mut Desktop) {
        let connection = &observer.connection;
        let resources = connection.randr_get_screen_resources_current(observer.root);
        let resources = resources.unwrap().reply().unwrap();
        let time = resources.config_timestamp;
        let output = resources.outputs.iter().find_map(|&output| {
            let info = connection.randr_get_output_info(output, time).unwrap();
            Some(info.reply().unwrap()).filter(|info| info.crtc != 0)
        });
        let output = output.expect("no output is on");
        let crtc = connection.randr_get_crtc_info(output.crtc, time).unwrap();
        let crtc = crtc.reply().unwrap();
        assert_eq!(crtc.rotation, Rotation::ROTATE0);
        let turn = |rotation| {
            let turned = connection.randr_set_crtc_config(
                output.crtc,
                x11rb::CURRENT_TIME,
                time,
                crtc.x,
                crtc.y,
                crtc.mode,
                rotation,
                &crtc.outputs,
            );
            assert_eq!(turned.unwrap().reply().unwrap().status, SetConfig::SUCCESS);
        };
        let target = CaptureTarget::X11 {
            output: String::from_utf8(output.name.clone()).unwrap(),
            nvidia: false,
        };
        let (width, height) = (i32::from(crtc.width), i32::from(crtc.height));
        let bounds = Bounds::new((crtc.x.into(), crtc.y.into()), (width, height));
        let mut source = Source {
            name: String::new(),
            target,
            bounds: Some(bounds),
        };
        desktop.show(Some(first(source.clone()))).unwrap();
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        observer.expect("+b1");
        assert_eq!(observer.pointer(), (crtc.x, crtc.y));
        connection.grab_server().unwrap().check().unwrap();
        turn(Rotation::ROTATE180);
        desktop.enter(&pointer_report(LAST, LAST, 0)).unwrap();
        observer.expect("-b1");
        let corner = (bounds.x.1 as i16, bounds.y.1 as i16);
        assert_eq!(observer.pointer(), corner);
        connection.ungrab_server().unwrap().check().unwrap();
        turn(Rotation::ROTATE0);

        // A picture from before a move of the output is still on its way.
        source.bounds = Some(Bounds::new((bounds.x.0 + 1, bounds.y.0), bounds.size));
        desktop.show(Some(first(source))).unwrap();
        assert_eq!(desktop.device.bounds().unwrap(), Some(bounds));
        desktop.enter(&pointer_report(0, 0, 1)).unwrap();
        observer.expect("");
        assert_eq!(observer.pointer(), corner);
    }

    /// The last releases arrive although the connection ends after them. The
    /// server can see either first, so one time proves nothing.
    fn check_end(observer: &Observer, name: &str) {
        for _ in 0..50 {
            let (_poll, waker) = waker();
            let (input, session) = Input::new(waker);
            thread::scope(|scope| {
                scope.spawn(move || {
                    let mut server = XServer::open(Some(name)).unwrap();
                    session.control(Desktop::new(&mut server)).unwrap();
                });
                input.enter(vec![KEYPRESS_REPORT, SHIFT, 1]);
                observer.expect("+50");
                drop(input);
                observer.expect("-50");
            });
        }
    }
}
