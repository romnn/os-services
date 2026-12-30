//! A keyboard and a mouse that the kernel offers to the desktop like those on
//! USB, through `/dev/uinput`. Every compositor takes them, whatever it lets
//! programs do. The kernel removes them with the process, however that ends, and
//! a desktop releases what a device held that is gone.
//!
//! The mouse is absolute, so the desktop spreads its positions over all
//! displays, as it does those of a KVM's mouse.

use crate::direct::{
    input::{self, key_map, whole_steps, Bounds, Device, MediaKey, Source, NOTCH},
    logind, Stage,
};
use crate::supervisor::linux::INPUT_ACCESS_FLAG;
use crate::video::display::Display;
use evdev::{
    uinput::VirtualDevice, AbsInfo, AbsoluteAxisCode, AbsoluteAxisEvent, AttributeSet, BusType,
    InputEvent, InputId, KeyCode, KeyEvent, RelativeAxisCode, RelativeAxisEvent, UinputAbsSetup,
};
use std::{
    error::Error,
    io, thread,
    time::{Duration, Instant},
};

/// For 25 ms after a button's release, libinput takes a press for the bounce
/// of a worn-out button, and drops the click.
const BOUNCE: Duration = Duration::from_millis(26);

/// A desktop reads each device by itself, so a click could overtake the Ctrl
/// before it when the network delivers both at once. This long after a key, a
/// click or the wheel goes in, and a key after those. In GNOME and sway, most of
/// such clicks came without their Ctrl at 0 ms, a few on a busy computer at 2 ms,
/// and none at 10 ms.
const TURN: Duration = Duration::from_millis(10);

/// The end of the pointer's range, in both directions.
const POINTER_RANGE: i32 = 32_767;
/// The buttons for the bits of a pointer report.
const BUTTONS: [KeyCode; input::BUTTONS] = [
    KeyCode::BTN_LEFT,
    KeyCode::BTN_RIGHT,
    KeyCode::BTN_MIDDLE,
    KeyCode::BTN_SIDE,
    KeyCode::BTN_EXTRA,
];

/// The axes of the wheel, up and to the right: the one that counts the parts of a notch,
/// and the one for programs that only know whole ones.
const WHEELS: [[RelativeAxisCode; 2]; 2] = [
    [
        RelativeAxisCode::REL_WHEEL_HI_RES,
        RelativeAxisCode::REL_WHEEL,
    ],
    [
        RelativeAxisCode::REL_HWHEEL_HI_RES,
        RelativeAxisCode::REL_HWHEEL,
    ],
];

/// Two devices, since a program that remaps keys, such as xremap, takes over each
/// device that has letters, and passes on no absolute positions.
pub struct Uinput {
    keyboard: VirtualDevice,
    mouse: VirtualDevice,
    stage: Stage,
    /// When a key was last pressed or released.
    typed: Option<Instant>,
    /// When a button or the wheel last did something.
    clicked: Option<Instant>,
    /// When each button was released last.
    released: [Option<Instant>; input::BUTTONS],
    /// The place of the display that the viewer sees.
    place: Option<Place>,
    /// What was scrolled of the next notch, up and to the right.
    left: [i32; 2],
}

enum Place {
    Wayland(super::Place),
    SignIn(Source),
}

impl Place {
    fn bounds(&mut self) -> Option<Bounds> {
        match self {
            Self::Wayland(place) => place.bounds(),
            Self::SignIn(source) => source.sign_in_bounds(),
        }
    }
}

impl Bounds {
    pub fn whole_display(display: &Display) -> Self {
        Self {
            x: (0, POINTER_RANGE),
            y: (0, POINTER_RANGE),
            transposed: false,
            size: (display.width() as i32, display.height() as i32),
        }
    }
}

impl Uinput {
    pub fn open(stage: Stage) -> Result<Self, Box<dyn Error>> {
        Self::create(stage).map_err(|error| {
            let help = format!(
                "run this program with sudo and {INPUT_ACCESS_FLAG}, then restart the computer"
            );
            format!("cannot use /dev/uinput: {error}; {help}").into()
        })
    }

    fn create(stage: Stage) -> io::Result<Self> {
        let device = || -> io::Result<_> {
            let id = InputId::new(BusType::BUS_VIRTUAL, 0, 0, 0);
            Ok(VirtualDevice::builder()?
                .name("IP-KVM OS Services")
                .input_id(id))
        };
        let keys: AttributeSet<KeyCode> = (0..=u8::MAX)
            .filter_map(key)
            .chain(MediaKey::ALL.into_iter().filter_map(media_key))
            .collect();
        let buttons: AttributeSet<KeyCode> = BUTTONS.into_iter().collect();
        let axis = |axis| {
            let range = AbsInfo::new(0, 0, POINTER_RANGE, 0, 0, 0);
            UinputAbsSetup::new(axis, range)
        };
        let mut relative: AttributeSet<RelativeAxisCode> = WHEELS.into_iter().flatten().collect();
        relative.insert(RelativeAxisCode::REL_X);
        relative.insert(RelativeAxisCode::REL_Y);
        Ok(Self {
            keyboard: device()?.with_keys(&keys)?.build()?,
            mouse: device()?
                .with_keys(&buttons)?
                .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_X))?
                .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_Y))?
                .with_relative_axes(&relative)?
                .build()?,
            typed: None,
            clicked: None,
            stage,
            released: [None; input::BUTTONS],
            place: None,
            left: [0; 2],
        })
    }

    /// Moves the mouse or turns its wheel, unless that would be on the desktop of
    /// another user. False then.
    fn emit_mouse(&mut self, events: &[InputEvent]) -> io::Result<bool> {
        if !logind::has_screen(&self.stage) {
            return Ok(false);
        }
        self.mouse.emit(events)?;
        Ok(true)
    }
}

/// Waits until this long after that moment.
fn wait_since(moment: Option<Instant>, time: Duration) {
    if let Some(moment) = moment {
        thread::sleep(time.saturating_sub(moment.elapsed()));
    }
}

impl Device for Uinput {
    fn show(&mut self, source: &Source) -> Result<(), Box<dyn Error>> {
        self.place = match self.stage {
            Stage::Ordinary | Stage::SignedIn(_) => {
                super::Place::follow(&source.name, source.plane.clone()).map(Place::Wayland)
            }
            Stage::SignIn(_) => Some(Place::SignIn(source.clone())),
        };
        Ok(())
    }

    fn whole(&self) -> Option<Bounds> {
        let positions = POINTER_RANGE + 1;
        Some(Bounds::new((0, 0), (positions, positions)))
    }

    fn answered(&self) -> bool {
        match &self.place {
            Some(Place::Wayland(place)) => place.answered(),
            _ => true,
        }
    }

    fn bounds(&mut self) -> Result<Option<Bounds>, Box<dyn Error>> {
        Ok(self.place.as_mut().and_then(Place::bounds))
    }

    /// A release always goes to the kernel, which would else hold the key down
    /// after the switch back.
    fn key(&mut self, usage: u8, down: bool) -> Result<(), Box<dyn Error>> {
        if let Some(key) = key(usage) {
            wait_since(self.clicked, TURN);
            if !down || logind::has_screen(&self.stage) {
                self.keyboard
                    .emit(&[KeyEvent::new(key, down.into()).into()])?;
                self.typed = Some(Instant::now());
            }
        }
        Ok(())
    }

    fn tap_media_key(&mut self, key: MediaKey) -> Result<(), Box<dyn Error>> {
        if let Some(key) = media_key(key).filter(|_| logind::has_screen(&self.stage)) {
            self.keyboard
                .emit(&[KeyEvent::new(key, 1).into(), KeyEvent::new(key, 0).into()])?;
        }
        Ok(())
    }

    fn point(&mut self, x: i32, y: i32) -> Result<bool, Box<dyn Error>> {
        let moved = |axis, to| -> InputEvent { AbsoluteAxisEvent::new(axis, to).into() };
        Ok(self.emit_mouse(&[
            // The kernel drops a position that is the mouse's last one. But
            // the pointer can be elsewhere: another mouse moved it, or the
            // desktop did not know this one yet.
            moved(AbsoluteAxisCode::ABS_X, x ^ 1),
            moved(AbsoluteAxisCode::ABS_X, x),
            moved(AbsoluteAxisCode::ABS_Y, y),
        ])?)
    }

    fn move_by(&mut self, dx: i16, dy: i16) -> Result<bool, Box<dyn Error>> {
        if (dx, dy) == (0, 0) {
            return Ok(logind::has_screen(&self.stage));
        }
        let ev = |c, v: i16| RelativeAxisEvent::new(c, v.into()).into();
        Ok(self.emit_mouse(&[
            ev(RelativeAxisCode::REL_X, dx),
            ev(RelativeAxisCode::REL_Y, dy),
        ])?)
    }

    /// A release always goes to the kernel, as that of a key does.
    fn button(&mut self, bit: usize, down: bool) -> Result<(), Box<dyn Error>> {
        wait_since(self.typed, TURN);
        if down {
            // The two clicks of a double click arrive together after the network
            // held them back.
            wait_since(self.released[bit], BOUNCE);
        }
        if !down || logind::has_screen(&self.stage) {
            self.mouse
                .emit(&[KeyEvent::new(BUTTONS[bit], down.into()).into()])?;
            self.clicked = Some(Instant::now());
        }
        if !down {
            self.released[bit] = self.clicked;
        }
        Ok(())
    }

    fn scroll(&mut self, up: i32, right: i32) -> Result<(), Box<dyn Error>> {
        wait_since(self.typed, TURN);
        for (at, mut distance) in [up, right].into_iter().enumerate() {
            let turned = |axis, by| -> InputEvent { RelativeAxisEvent::new(axis, by).into() };
            let [fine, whole] = WHEELS[at];
            while distance != 0 {
                let (part, notch) = wheel_step(&mut self.left[at], distance);
                distance -= part;
                // The kernel drops the one that is 0.
                self.emit_mouse(&[turned(fine, part), turned(whole, notch)])?;
                self.clicked = Some(Instant::now());
            }
        }
        Ok(())
    }
}

/// One event for each axis, in parts and in whole notches. GNOME takes
/// several notches at once for a single one. A whole notch goes through
/// even if the touchpad last scrolled the other way.
fn wheel_step(left: &mut i32, distance: i32) -> (i32, i32) {
    if distance.abs() >= NOTCH {
        let notch = distance.signum();
        (notch * NOTCH, notch)
    } else {
        (distance, whole_steps(left, distance, NOTCH))
    }
}

/// The kernel's code of a key. The table has 0 for a key without one.
fn key(usage: u8) -> Option<KeyCode> {
    let code = key_map(usage)?.evdev;
    (code != 0).then_some(KeyCode(code))
}

fn media_key(key: MediaKey) -> Option<KeyCode> {
    let code = key.key_map()?.evdev;
    (code != 0).then_some(KeyCode(code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use evdev::{Device as Node, EventSummary};

    #[test]
    fn a_whole_notch_leaves_the_touchpad_remainder_alone() {
        let mut left = 0;
        assert_eq!(wheel_step(&mut left, -30), (-30, 0));
        assert_eq!(wheel_step(&mut left, 120), (120, 1));
        assert_eq!(wheel_step(&mut left, -90), (-90, -1));
    }

    /// The kernel's side of a device, for this test alone.
    fn node(device: &mut VirtualDevice) -> Node {
        let mut nodes = device.enumerate_dev_nodes_blocking().unwrap();
        let path = nodes.find_map(|path| {
            let path = path.unwrap();
            path.to_string_lossy().contains("event").then_some(path)
        });
        let mut node = Node::open(path.unwrap()).unwrap();
        node.grab().unwrap();
        node.set_nonblocking(true).unwrap();
        node
    }

    fn arrived(node: &mut Node) -> Vec<(u16, i32)> {
        let events = node.fetch_events().unwrap();
        let changes = events
            .filter(|event| !matches!(event.destructure(), EventSummary::Synchronization(..)));
        changes.map(|event| (event.code(), event.value())).collect()
    }

    #[test]
    #[ignore = "connects an input device to this computer; needs root, signed in at its screen"]
    fn the_kernel_gets_what_the_viewer_does() {
        let mut input = Uinput::open(Stage::Ordinary).unwrap();
        let mut keyboard = node(&mut input.keyboard);
        let mut node = node(&mut input.mouse);
        let (x, y) = (AbsoluteAxisCode::ABS_X.0, AbsoluteAxisCode::ABS_Y.0);
        input.point(32_767, 32_767).unwrap();
        assert_eq!(arrived(&mut node), [(x, 32_766), (x, 32_767), (y, 32_767)]);
        // The same position again: the pointer can be elsewhere by now.
        input.point(32_767, 32_767).unwrap();
        assert_eq!(arrived(&mut node), [(x, 32_766), (x, 32_767)]);
        input.button(4, true).unwrap();
        input.turn_wheel(-2, 1).unwrap();
        let [[up, up_whole], [right, right_whole]] = WHEELS.map(|axes| axes.map(|axis| axis.0));
        let button = KeyCode::BTN_EXTRA.0;
        let notch_down = [(up, -120), (up_whole, -1)];
        let notch_right = [(right, 120), (right_whole, 1)];
        let turned = [notch_down, notch_down, notch_right].concat();
        assert_eq!(arrived(&mut node), [vec![(button, 1)], turned].concat());
        // A notch in parts, of which the last one completes it
        for part in [50, 60, 30] {
            input.scroll(part, 0).unwrap();
        }
        assert_eq!(
            arrived(&mut node),
            [(up, 50), (up, 60), (up, 30), (up_whole, 1)]
        );

        for key in MediaKey::ALL {
            input.tap_media_key(key).unwrap();
            let code = media_key(key).unwrap().0;
            assert_eq!(arrived(&mut keyboard), [(code, 1), (code, 0)]);
        }

        // The button is still down. Pressed again at once, it waits until that
        // cannot be a bounce.
        input.button(4, false).unwrap();
        input.button(4, true).unwrap();
        let events = node.fetch_events().unwrap();
        let clicks = events.filter(|event| event.code() == button);
        let times: Vec<_> = clicks.map(|event| event.timestamp()).collect();
        let gap = times[1].duration_since(times[0]).unwrap();
        assert!(gap >= Duration::from_millis(25), "{gap:?}");

        // The A key, one that the kernel does not have, and the last modifier.
        for usage in [0x04, 0xFF, 0xE7] {
            input.key(usage, true).unwrap();
        }
        let (a, meta) = (KeyCode::KEY_A.0, KeyCode::KEY_RIGHTMETA.0);
        assert_eq!(arrived(&mut keyboard), [(a, 1), (meta, 1)]);
        // The desktop loses the devices, and with them what they hold.
        drop(input);
        for mut node in [keyboard, node] {
            let gone = node.fetch_events().err().unwrap();
            assert_eq!(gone.raw_os_error(), Some(libc::ENODEV));
        }
    }
}
