//! Where a Wayland compositor has the displays of its desktop.
//!
//! A scanout does not know its place there. The compositor tells it as
//! events, and here they are only read as they arrive: a capture never waits
//! for the compositor.

use super::display::Area;
use super::kms::Orientation;
use super::message::Reach;
use std::{error::Error, io::ErrorKind};
use wayland_client::{
    backend::WaylandError,
    protocol::{
        wl_output::{self, Transform, WlOutput},
        wl_registry::{self, WlRegistry},
    },
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};

/// Mutter reports only the logical transform on GNOME and Pantheon. KWin
/// already includes the panel mounting, even when automatic rotation cancels it out.
pub enum TransformSpace {
    Logical,
    Scanout,
}

impl TransformSpace {
    pub fn of(desktops: &str) -> Self {
        if desktops
            .split(':')
            .any(|name| name.eq_ignore_ascii_case("GNOME") || name.eq_ignore_ascii_case("Pantheon"))
        {
            Self::Logical
        } else {
            Self::Scanout
        }
    }

    /// The part of the DRM orientation left to apply to the reported transform.
    pub fn remaining(&self, orientation: Orientation) -> Orientation {
        match self {
            Self::Logical => orientation,
            Self::Scanout => Orientation {
                panel: 0,
                ..orientation
            },
        }
    }
}

/// Where a scanout lies in the logical desktop, from one set of committed
/// output events.
#[derive(Debug, PartialEq)]
pub struct Mapping {
    pub reach: Reach,
    pub size: (u32, u32),
    pub transform: Transform,
}

/// Follows the place of one display.
pub struct Place {
    connection: Connection,
    events: EventQueue<Desktop>,
    desktop: Desktop,
    /// The connector of the display, such as "HDMI-A-1".
    connector: String,
    pub transform_space: TransformSpace,
}

impl Place {
    /// `display` is named after its card and connector, such as
    /// "card0-HDMI-A-1". None outside a Wayland session.
    pub fn follow(display: &str) -> Option<Self> {
        let (_card, connector) = display.split_once('-')?;
        let connection = Connection::connect_to_env().ok()?;
        let events = connection.new_event_queue();
        connection.display().get_registry(&events.handle(), ());
        let mut place = Self {
            connection,
            events,
            desktop: Desktop::default(),
            connector: connector.into(),
            transform_space: TransformSpace::of(
                &std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            ),
        };
        place.take_events().ok()?;
        Some(place)
    }

    /// A KVM can tell the viewer the range of each axis, but cannot swap
    /// or reverse them in a mouse report.
    pub fn reach(&mut self) -> Option<Reach> {
        let mapping = self.mapping()?;
        (mapping.transform == Transform::Normal).then_some(mapping.reach)
    }

    /// None until the compositor has placed every display.
    pub fn mapping(&mut self) -> Option<Mapping> {
        if let Err(error) = self.take_events() {
            if !self.desktop.outputs.is_empty() {
                eprintln!("the Wayland compositor is gone: {error}");
            }
            self.desktop.outputs.clear();
        }
        let displays = self.desktop.outputs.iter();
        mapping(displays.map(|output| &output.committed), &self.connector)
    }

    /// Whether the compositor has placed every display. Once it has, a
    /// missing mapping means the mouse cannot reach this display.
    pub fn answered(&self) -> bool {
        let outputs = &self.desktop.outputs;
        !outputs.is_empty() && outputs.iter().all(|output| output.committed.area.width > 0)
    }

    fn take_events(&mut self) -> Result<(), Box<dyn Error>> {
        if let Some(read) = self.connection.prepare_read() {
            now_or_later(read.read())?;
        }
        self.events.dispatch_pending(&mut self.desktop)?;
        // A display that appeared was asked for its place.
        now_or_later(self.connection.flush())?;
        Ok(())
    }
}

/// A socket that would block has nothing to read, or takes the rest later.
fn now_or_later<T>(result: Result<T, WaylandError>) -> Result<(), WaylandError> {
    match result {
        Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => Ok(()),
        result => result.map(drop),
    }
}

#[derive(Default)]
struct Desktop {
    manager: Option<ZxdgOutputManagerV1>,
    outputs: Vec<Output>,
}

struct Output {
    /// The name of its global in the registry.
    global: u32,
    proxy: WlOutput,
    xdg_output: Option<ZxdgOutputV1>,
    /// What the compositor tells, which counts from its `done` event on.
    pending: OutputState,
    committed: OutputState,
}

#[derive(Clone, Debug, Default)]
struct OutputState {
    name: String,
    /// In the units of the desktop, whatever the scale of the display.
    area: Area,
    transform: Option<Transform>,
}

impl Desktop {
    /// Asks for the place of each output that was not asked for yet.
    fn place(&mut self, queue: &QueueHandle<Self>) {
        let Some(manager) = &self.manager else {
            return;
        };
        for output in &mut self.outputs {
            output
                .xdg_output
                .get_or_insert_with(|| manager.get_xdg_output(&output.proxy, queue, output.global));
        }
    }

    fn output(&mut self, global: u32) -> Option<&mut Output> {
        self.outputs
            .iter_mut()
            .find(|output| output.global == global)
    }
}

/// The compositor spreads the mouse over the smallest rectangle that holds
/// every display. None while the place of one is unknown.
fn mapping<'a>(
    displays: impl IntoIterator<Item = &'a OutputState>,
    connector: &str,
) -> Option<Mapping> {
    let mut shown = None;
    let (mut left, mut top) = (i32::MAX, i32::MAX);
    let (mut right, mut bottom) = (i32::MIN, i32::MIN);
    for display in displays {
        let area = display.area;
        if area.width == 0 {
            return None;
        }
        left = left.min(area.x);
        top = top.min(area.y);
        right = right.max(area.x + area.width as i32);
        bottom = bottom.max(area.y + area.height as i32);
        if is_at(&display.name, connector) {
            shown = Some(display);
        }
    }
    let shown = shown?;
    let desktop = Area {
        x: left,
        y: top,
        width: (right - left) as u32,
        height: (bottom - top) as u32,
    };
    Some(Mapping {
        reach: Reach::new(shown.area, desktop)?,
        size: (shown.area.width, shown.area.height),
        transform: shown.transform?,
    })
}

/// Whether the compositor's `name` of a display is this connector's. Mutter
/// calls the "HDMI-A-1" of the kernel "HDMI-1".
fn is_at(name: &str, connector: &str) -> bool {
    let of_mutter = |number| name.strip_prefix("HDMI-") == Some(number);
    name == connector || connector.strip_prefix("HDMI-A-").is_some_and(of_mutter)
}

impl Dispatch<WlRegistry, ()> for Desktop {
    fn event(
        desktop: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == WlOutput::interface().name {
                    desktop.outputs.push(Output {
                        global: name,
                        proxy: registry.bind(name, version.min(4), queue, name),
                        xdg_output: None,
                        pending: OutputState::default(),
                        committed: OutputState::default(),
                    });
                } else if interface == ZxdgOutputManagerV1::interface().name {
                    desktop.manager = Some(registry.bind(name, version.min(3), queue, ()));
                }
                desktop.place(queue);
            }
            wl_registry::Event::GlobalRemove { name } => {
                desktop.outputs.retain(|output| output.global != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for Desktop {
    fn event(
        desktop: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = desktop.output(*global) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => output.pending.name = name,
            wl_output::Event::Geometry { transform, .. } => {
                output.pending.transform = transform.into_result().ok();
            }
            wl_output::Event::Done => output.committed = output.pending.clone(),
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, u32> for Desktop {
    fn event(
        desktop: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = desktop.output(*global) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                (output.pending.area.x, output.pending.area.y) = (x, y);
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                let size = (width.max(0) as u32, height.max(0) as u32);
                (output.pending.area.width, output.pending.area.height) = size;
            }
            // For compositors whose `wl_output` has no name yet.
            zxdg_output_v1::Event::Name { name } => output.pending.name = name,
            zxdg_output_v1::Event::Done => output.committed = output.pending.clone(),
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(Desktop: ignore ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    fn display(name: &str, x: i32, y: i32, width: u32, height: u32) -> OutputState {
        let area = Area {
            x,
            y,
            width,
            height,
        };
        OutputState {
            name: name.into(),
            area,
            transform: Some(Transform::Normal),
        }
    }

    /// The KVM's display beside a 4K monitor at 200%, which both take
    /// 1920x1080 of the desktop.
    #[test]
    fn a_scaled_monitor_takes_its_scaled_size() {
        let monitor = display("DP-1", 0, 0, 1920, 1080);
        let mut kvm = display("HDMI-1", 1920, 0, 1920, 1080);
        let area = |x, width| Area {
            x,
            y: 0,
            width,
            height: 1080,
        };
        let reach = Reach::new(area(1920, 1920), area(0, 3840)).unwrap();
        // A half turn changes neither the size nor the range of the mouse.
        for transform in [Transform::Normal, Transform::_180] {
            kvm.transform = Some(transform);
            let mapping = mapping([&monitor, &kvm], "HDMI-A-1").unwrap();
            assert_eq!(mapping.reach, reach);
            assert_eq!(mapping.size, (1920, 1080));
            assert_eq!(mapping.transform, transform);
        }
    }

    #[test]
    fn nothing_is_said_about_a_display_that_is_not_understood() {
        let monitor = display("DP-1", 0, 0, 1920, 1080);
        let kvm = display("HDMI-A-1", 1920, 0, 1920, 1080);
        assert!(mapping([&monitor, &kvm], "HDMI-A-1").is_some());
        assert_eq!(mapping([&monitor, &kvm], "DP-2"), None);
        // The compositor did not place every display yet.
        let unplaced = display("DP-3", 0, 0, 0, 0);
        assert_eq!(mapping([&monitor, &kvm, &unplaced], "HDMI-A-1"), None);
        let unknown = OutputState {
            transform: None,
            ..kvm
        };
        assert_eq!(mapping([&monitor, &unknown], "HDMI-A-1"), None);
    }
}
