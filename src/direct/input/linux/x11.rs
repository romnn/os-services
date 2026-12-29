//! Input for an X server, through its XTEST extension.

use crate::direct::input::{self, key_map, Bounds, Device, MediaKey, Source};
use crate::video::{display::CaptureTarget, x11};
use std::{
    collections::BTreeSet,
    error::Error,
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, Stdio},
};
use x11rb::{
    connection::Connection,
    protocol::{
        xinput::{self, ConnectionExt as _, DeviceType, InputStateData, XIDeviceInfo},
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

/// XTEST keeps a press after the connection closes. A separate process sees
/// the socket close even when the kernel kills the service.
pub const WATCH_INPUT: &str = "--watch-x11-input";

pub struct XServer {
    watcher: Child,
    presses: UnixStream,
    connection: RustConnection,
    root: Window,
    /// The whole X screen, as large as it was when the viewer came.
    whole: Bounds,
    /// The RandR name of the output the viewer sees.
    output: Option<String>,
    /// Where it is now, until the server reports a change.
    bounds: Option<Bounds>,
}

fn connect(name: Option<&str>) -> Result<(RustConnection, usize), Box<dyn Error>> {
    let (connection, screen) = x11rb::connect(name)?;
    // A window manager can hold the server for itself while it moves a
    // window. Input goes on all the same, or the move would never end.
    connection.xtest_grab_control(true)?.check()?;
    Ok((connection, screen))
}

impl XServer {
    /// Connects to the X server of this name, or else to the one that
    /// DISPLAY names.
    pub fn open(name: Option<&str>) -> Result<Self, Box<dyn Error>> {
        let (connection, screen) = connect(name)?;
        let screen = &connection.setup().roots[screen];
        x11::watch_outputs(&connection, screen.root)?;
        let size = (screen.width_in_pixels, screen.height_in_pixels);
        let whole = Bounds::new((0, 0), (size.0.into(), size.1.into()));
        let (watcher, presses) = start_watcher(name)?;
        Ok(Self {
            watcher,
            presses,
            root: screen.root,
            whole,
            connection,
            output: None,
            bounds: None,
        })
    }

    /// Hands one event to the server.
    fn fake(&mut self, event: u8, detail: u8, x: i16, y: i16) -> Result<(), Box<dyn Error>> {
        // The watcher must know of a press before X does. Forget it only
        // once X has answered, as it can discard unread requests on exit.
        if matches!(event, KEY_PRESS_EVENT | BUTTON_PRESS_EVENT) {
            self.presses.write_all(&[event, detail])?;
        }
        let sent = self
            .connection
            .xtest_fake_input(event, detail, 0, self.root, x, y, 0)?;
        if matches!(event, KEY_RELEASE_EVENT | BUTTON_RELEASE_EVENT) {
            sent.check()?;
            self.presses.write_all(&[event, detail])?;
        } else {
            drop(sent);
            self.connection.flush()?;
        }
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
    fn keycode(&self, xkb: u16) -> Option<u8> {
        let setup = self.connection.setup();
        let known = setup.min_keycode..=setup.max_keycode;
        let keycode = u8::try_from(xkb).ok()?;
        known.contains(&keycode).then_some(keycode)
    }
}

fn start_watcher(name: Option<&str>) -> io::Result<(Child, UnixStream)> {
    let (mut presses, other) = UnixStream::pair()?;
    let mut command = Command::new("/proc/self/exe");
    #[cfg(not(test))]
    command.arg(WATCH_INPUT);
    #[cfg(test)]
    command.args(["--ignored", "x11::tests::watch_input_for_test"]);
    if let Some(name) = name {
        command.env("DISPLAY", name);
    }
    let mut child = command
        .process_group(0)
        .stdin(Stdio::from(OwnedFd::from(other)))
        .spawn()?;
    drop(command);
    // A window manager can grab the server as soon as the viewer presses a
    // button. The watcher needs its own exempt connection by then.
    if let Err(error) = presses.read_exact(&mut [0]) {
        let _ = child.wait();
        return Err(error);
    }
    Ok((child, presses))
}

/// Runs in the child until the service closes the socket or dies.
pub fn watch_input() -> Result<(), Box<dyn Error>> {
    // systemd asks the whole group to stop. Only the end of the stream
    // tells us that no more presses can follow.
    // SAFETY: SIG_IGN installs no handler and lasts until this child exits.
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    let mut presses = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let (connection, screen) = connect(None)?;
    presses.write_all(&[1])?;
    let held = read_presses(presses);
    if !held.is_empty() {
        release(&connection, screen, |event| held.contains(event))?;
    }
    Ok(())
}

fn read_presses(mut presses: UnixStream) -> BTreeSet<(u8, u8)> {
    let mut held = BTreeSet::new();
    let mut pair = [0; 2];
    while presses.read_exact(&mut pair).is_ok() {
        let [event, code] = pair;
        match event {
            KEY_PRESS_EVENT => held.insert((KEY_RELEASE_EVENT, code)),
            BUTTON_PRESS_EVENT => held.insert((BUTTON_RELEASE_EVENT, code)),
            _ => held.remove(&(event, code)),
        };
    }
    held
}

/// Releases only what is still down on the XTEST devices. Each restart
/// asks again, so even a crash halfway through leaves only the rest to do.
/// XTEST cannot tell which program pressed a key.
pub fn release_leftovers(name: Option<&str>) -> Result<(), Box<dyn Error>> {
    let (connection, screen) = connect(name)?;
    release(&connection, screen, |_| true)
}

fn release(
    connection: &RustConnection,
    screen: usize,
    ours: impl Fn(&(u8, u8)) -> bool,
) -> Result<(), Box<dyn Error>> {
    let root = connection.setup().roots[screen].root;
    connection.xinput_xi_query_version(2, 0)?.reply()?;
    let devices = connection
        .xinput_xi_query_device(xinput::Device::ALL)?
        .reply()?;
    let releases = leftovers(&devices.infos, |id| {
        connection.xinput_open_device(id)?.reply()?;
        let state = connection.xinput_query_device_state(id)?.reply()?;
        Ok(state.classes.into_iter().map(|class| class.data))
    })?;
    for (event, code) in releases.into_iter().filter(ours) {
        connection
            .xtest_fake_input(event, code, 0, root, 0, 0, 0)?
            .check()?;
    }
    Ok(())
}

/// The master devices combine the input of all keyboards and mice. Even
/// on XTEST, skip a release if a real device holds the same key or button.
fn leftovers<I: Iterator<Item = InputStateData>>(
    devices: &[XIDeviceInfo],
    mut query: impl FnMut(u8) -> Result<I, Box<dyn Error>>,
) -> Result<BTreeSet<(u8, u8)>, Box<dyn Error>> {
    let mut down = |device: &XIDeviceInfo| -> Result<_, Box<dyn Error>> {
        let mut held = BTreeSet::new();
        for class in query(device.deviceid.try_into()?)? {
            let (event, bits) = match class {
                InputStateData::Key(state) => (KEY_RELEASE_EVENT, state.keys),
                InputStateData::Button(state) => (BUTTON_RELEASE_EVENT, state.buttons),
                _ => continue,
            };
            held.extend(held_codes(&bits).map(|code| (event, code)));
        }
        Ok(held)
    };
    let mut releases = BTreeSet::new();
    for (kind, name) in [
        (DeviceType::SLAVE_KEYBOARD, "Virtual core XTEST keyboard"),
        (DeviceType::SLAVE_POINTER, "Virtual core XTEST pointer"),
    ] {
        let sources = devices.iter().filter(|d| d.enabled && d.type_ == kind);
        let Some(xtest) = sources.clone().find(|d| d.name == name.as_bytes()) else {
            continue;
        };
        let mut held = down(xtest)?;
        for other in sources {
            if held.is_empty() {
                break;
            }
            if other.deviceid != xtest.deviceid && other.attachment == xtest.attachment {
                for code in down(other)? {
                    held.remove(&code);
                }
            }
        }
        releases.extend(held);
    }
    Ok(releases)
}

fn held_codes(down: &[u8; 32]) -> impl Iterator<Item = u8> + '_ {
    (0..=u8::MAX).filter(|code| down[usize::from(code / 8)] & (1 << (code % 8)) != 0)
}

impl Drop for XServer {
    fn drop(&mut self) {
        // A server that sees the connection end does not read what is left
        // in it, so this waits for an answer.
        let _ = self.connection.sync();
        let _ = self.presses.shutdown(Shutdown::Write);
        let _ = self.watcher.wait();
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
        match key_map(usage).and_then(|key| self.keycode(key.xkb)) {
            Some(keycode) => self.fake(event, keycode, 0, 0),
            None => Ok(()),
        }
    }

    fn tap_media_key(&mut self, key: MediaKey) -> Result<(), Box<dyn Error>> {
        if let Some(code) = key.key_map().and_then(|key| self.keycode(key.xkb)) {
            self.fake(KEY_PRESS_EVENT, code, 0, 0)?;
            self.fake(KEY_RELEASE_EVENT, code, 0, 0)?;
        }
        Ok(())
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
        Desktop, Input, KEYPRESS_REPORT, MEDIA_KEY,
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
        check_crash(&observer, &name);
    }

    fn check_keys(observer: &Observer, desktop: &mut Desktop) {
        let mut sends = |message: &[u8], seen| {
            desktop.enter(message).unwrap();
            observer.expect(seen);
        };
        sends(&[KEYPRESS_REPORT, A, 1], "+38");
        sends(&[KEYPRESS_REPORT, A, 0], "-38");
        sends(&[MEDIA_KEY, 0, 0xCD], "+172 -172");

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
            sign_in: Default::default(),
            plane: Default::default(),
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

    #[test]
    fn xinput_bits_give_the_codes_to_release() {
        let mut down = [0; 32];
        assert!(held_codes(&down).next().is_none());
        down[0] = 0b0000_0010;
        down[1] = 0b0000_0011;
        assert!(held_codes(&down).eq([1, 8, 9]));

        let mut down = [0; 32];
        down[4] = 0b0100_0000;
        down[6] = 0b0000_0100;
        down[31] = 0b1000_0000;
        assert!(held_codes(&down).eq([38, 50, 255]));
    }

    #[test]
    fn a_restart_leaves_the_real_keyboard_alone_even_after_another_crash() {
        let keyboard = |deviceid, type_, name: &str| XIDeviceInfo {
            deviceid,
            type_,
            attachment: 2,
            enabled: true,
            name: name.into(),
            classes: Vec::new(),
        };
        let devices = [
            keyboard(2, DeviceType::MASTER_KEYBOARD, "Virtual core keyboard"),
            keyboard(3, DeviceType::SLAVE_KEYBOARD, "Virtual core XTEST keyboard"),
            keyboard(4, DeviceType::SLAVE_KEYBOARD, "Keyboard"),
        ];
        let restart = |remote| {
            leftovers(&devices, |id| {
                let mut keys = [0; 32];
                // Shift is held on both keyboards and another key only locally.
                match id {
                    3 => keys[4] = remote,
                    4 => keys[4] = 1,
                    _ => panic!("queried the combined keyboard"),
                }
                keys[6] = 1 << 2;
                let state = xinput::InputStateDataKey {
                    keys,
                    num_keys: 248,
                };
                Ok(std::iter::once(InputStateData::Key(state)))
            })
            .unwrap()
        };
        let release = |code| (KEY_RELEASE_EVENT, code);
        assert_eq!(
            restart(0b1100_0000),
            BTreeSet::from([release(38), release(39)])
        );
        assert_eq!(restart(0b1000_0000), BTreeSet::from([release(39)]));
        assert!(restart(0).is_empty());
    }

    #[test]
    #[ignore = "the watcher process for the X server test"]
    fn watch_input_for_test() {
        let name = std::env::var("IPKVM_TEST_DISPLAY").unwrap();
        assert_eq!(std::env::var("DISPLAY").unwrap(), name);
        watch_input().unwrap();
    }

    #[test]
    fn the_socket_closes_with_a_key_and_a_button_still_down() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        for pair in [
            [KEY_PRESS_EVENT, 9],
            [BUTTON_PRESS_EVENT, 9],
            [KEY_RELEASE_EVENT, 9],
            [KEY_PRESS_EVENT, 50],
            [BUTTON_PRESS_EVENT, 4],
            [BUTTON_RELEASE_EVENT, 4],
        ] {
            writer.write_all(&pair).unwrap();
        }
        drop(writer);
        assert_eq!(
            read_presses(reader),
            BTreeSet::from([(KEY_RELEASE_EVENT, 50), (BUTTON_RELEASE_EVENT, 9)])
        );
    }

    /// The input connection ends without the viewer's usual releases. Even
    /// a button beyond the first five comes up before the next start.
    fn check_crash(observer: &Observer, name: &str) {
        // Another XTEST client holds Control throughout the crash.
        let mut other = XServer::open(Some(name)).unwrap();
        other.key(0xE0, true).unwrap();
        observer.expect("+37");
        let mut server = XServer::open(Some(name)).unwrap();
        observer.connection.grab_server().unwrap().check().unwrap();
        server.key(SHIFT, true).unwrap();
        server.key(A, true).unwrap();
        server.button(0, true).unwrap();
        server.button(4, true).unwrap();
        observer.expect("+50 +38 +b1 +b9");
        server.presses.shutdown(Shutdown::Write).unwrap();
        observer.expect("-38 -50 -b1 -b9");
        drop(server);
        other.key(0xE0, false).unwrap();
        observer.expect("-37");
        let ungrab = observer.connection.ungrab_server().unwrap();
        ungrab.check().unwrap();
        release_leftovers(Some(name)).unwrap();
        observer.expect("");
    }
}
