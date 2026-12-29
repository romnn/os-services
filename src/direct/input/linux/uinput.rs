//! An input device that the kernel offers to the desktop like one on USB,
//! through `/dev/uinput`. Every compositor takes it, whatever it lets programs
//! do. The kernel removes it with the process, however that ends, and a
//! desktop releases what a device held that is gone.
//!
//! The mouse is absolute, so the desktop spreads its positions over all
//! displays, as it does those of a KVM's mouse.

use crate::direct::{
    input::{self, key_map, Bounds, Device, Source, POINTER_RANGE},
    logind,
};
use crate::supervisor::linux::INPUT_ACCESS_FLAG;
use crate::video::wayland::Place;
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

/// The buttons for the bits of a pointer report.
const BUTTONS: [KeyCode; input::BUTTONS] = [
    KeyCode::BTN_LEFT,
    KeyCode::BTN_RIGHT,
    KeyCode::BTN_MIDDLE,
    KeyCode::BTN_SIDE,
    KeyCode::BTN_EXTRA,
];

/// Keyboard and mouse are one device: a desktop reads each device by itself,
/// so a click could overtake the Ctrl before it when both come at once.
pub struct Uinput {
    device: VirtualDevice,
    /// When each button was released last.
    released: [Option<Instant>; input::BUTTONS],
    /// The place of the display that the viewer sees. None without a desktop to ask,
    /// as at the sign-in screen.
    place: Option<Place>,
    /// Whether the viewer sees the only display, and the mouse reaches no other.
    alone: bool,
}

impl Uinput {
    pub fn open() -> Result<Self, Box<dyn Error>> {
        Self::create().map_err(|error| {
            let help = format!(
                "run this program with sudo and {INPUT_ACCESS_FLAG}, then restart the computer"
            );
            format!("cannot use /dev/uinput: {error}; {help}").into()
        })
    }

    fn create() -> io::Result<Self> {
        let keys: AttributeSet<KeyCode> = (0..=u8::MAX).filter_map(key).chain(BUTTONS).collect();
        let axis = |axis| {
            let range = AbsInfo::new(0, 0, POINTER_RANGE, 0, 0, 0);
            UinputAbsSetup::new(axis, range)
        };
        let wheel = [RelativeAxisCode::REL_WHEEL, RelativeAxisCode::REL_HWHEEL];
        let wheel: AttributeSet<RelativeAxisCode> = wheel.into_iter().collect();
        let device = VirtualDevice::builder()?
            .name("IP-KVM OS Services")
            .input_id(InputId::new(BusType::BUS_VIRTUAL, 0, 0, 0))
            .with_keys(&keys)?
            .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_X))?
            .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_Y))?
            .with_relative_axes(&wheel)?
            .build()?;
        Ok(Self {
            device,
            released: [None; input::BUTTONS],
            place: None,
            alone: false,
        })
    }

    /// Enters these events, unless they would go to the desktop of another
    /// user.
    fn emit(&mut self, events: &[InputEvent]) -> io::Result<()> {
        if logind::is_anothers() {
            return Ok(());
        }
        self.device.emit(events)
    }

    /// Presses or releases a key or a button. A release always goes to the
    /// kernel, which would else hold the key down after the switch back.
    fn press(&mut self, key: KeyCode, down: bool) -> io::Result<()> {
        let event = KeyEvent::new(key, down.into()).into();
        if down {
            self.emit(&[event])
        } else {
            self.device.emit(&[event])
        }
    }
}

impl Device for Uinput {
    fn show(&mut self, source: &Source) -> Result<(), Box<dyn Error>> {
        self.place = Place::follow(&source.name);
        self.alone = source.alone;
        Ok(())
    }

    fn whole(&self) -> Option<Bounds> {
        let all = (0, POINTER_RANGE);
        Some(Bounds { x: all, y: all })
    }

    fn answered(&self) -> bool {
        self.place.as_ref().is_none_or(Place::answered)
    }

    fn bounds(&mut self) -> Result<Option<Bounds>, Box<dyn Error>> {
        let Some(place) = &mut self.place else {
            return Ok(self.whole().filter(|_| self.alone));
        };
        // GNOME has a barrier on the edge between two displays, beside its
        // top bar. It holds a pointer that is right there.
        let along =
            |(first, last): (u16, u16)| (i32::from(first) + i32::from(first > 0), last.into());
        Ok(place.reach().map(|reach| Bounds {
            x: along(reach.x),
            y: along(reach.y),
        }))
    }

    fn key(&mut self, usage: u8, down: bool) -> Result<(), Box<dyn Error>> {
        if let Some(key) = key(usage) {
            self.press(key, down)?;
        }
        Ok(())
    }

    fn point(&mut self, x: i32, y: i32) -> Result<(), Box<dyn Error>> {
        let moved = |axis, to| -> InputEvent { AbsoluteAxisEvent::new(axis, to).into() };
        self.emit(&[
            // The kernel drops a position that is the mouse's last one. But
            // the pointer can be elsewhere: another mouse moved it, or the
            // desktop did not know this one yet.
            moved(AbsoluteAxisCode::ABS_X, x ^ 1),
            moved(AbsoluteAxisCode::ABS_X, x),
            moved(AbsoluteAxisCode::ABS_Y, y),
        ])?;
        Ok(())
    }

    fn button(&mut self, bit: usize, down: bool) -> Result<(), Box<dyn Error>> {
        if down {
            // The two clicks of a double click arrive together after the network
            // held them back.
            if let Some(released) = self.released[bit] {
                thread::sleep(BOUNCE.saturating_sub(released.elapsed()));
            }
            self.press(BUTTONS[bit], true)?;
        } else {
            self.press(BUTTONS[bit], false)?;
            self.released[bit] = Some(Instant::now());
        }
        Ok(())
    }

    fn turn_wheel(&mut self, up: i8, right: i8) -> Result<(), Box<dyn Error>> {
        let wheels = [
            (RelativeAxisCode::REL_WHEEL, up),
            (RelativeAxisCode::REL_HWHEEL, right),
        ];
        // GNOME takes several notches at once for a single one.
        for (axis, notches) in wheels {
            let notch = RelativeAxisEvent::new(axis, notches.signum().into());
            for _ in 0..notches.unsigned_abs() {
                self.emit(&[notch.into()])?;
            }
        }
        Ok(())
    }
}

/// The kernel's code of a key. The table has 0 for a key without one.
fn key(usage: u8) -> Option<KeyCode> {
    let code = key_map(usage)?.evdev;
    (code != 0).then_some(KeyCode(code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use evdev::{Device as Node, EventSummary};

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
        let mut input = Uinput::open().unwrap();
        let mut node = node(&mut input.device);
        let (x, y) = (AbsoluteAxisCode::ABS_X.0, AbsoluteAxisCode::ABS_Y.0);
        input.point(32_767, 32_767).unwrap();
        assert_eq!(arrived(&mut node), [(x, 32_766), (x, 32_767), (y, 32_767)]);
        // The same position again: the pointer can be elsewhere by now.
        input.point(32_767, 32_767).unwrap();
        assert_eq!(arrived(&mut node), [(x, 32_766), (x, 32_767)]);
        input.button(4, true).unwrap();
        input.turn_wheel(-2, 1).unwrap();
        let (up, right) = (
            RelativeAxisCode::REL_WHEEL.0,
            RelativeAxisCode::REL_HWHEEL.0,
        );
        let button = KeyCode::BTN_EXTRA.0;
        assert_eq!(
            arrived(&mut node),
            [(button, 1), (up, -1), (up, -1), (right, 1)]
        );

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
        assert_eq!(arrived(&mut node), [(a, 1), (meta, 1)]);
        // The desktop loses the device, and with it what that holds.
        drop(input);
        let gone = node.fetch_events().err().unwrap();
        assert_eq!(gone.raw_os_error(), Some(libc::ENODEV));
    }
}
