//! Where a Wayland compositor has the displays of its desktop.
//!
//! A scanout does not know its place there. The compositor tells it as
//! events, and here they are only read as they arrive: a capture never waits
//! for the compositor.

use super::display::{Area, CaptureTarget, Display};
use super::pointer::Reach;
use std::error::Error;
use wayland_client::{
    backend::WaylandError,
    protocol::{
        wl_output::{self, WlOutput},
        wl_registry::{self, WlRegistry},
    },
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};

/// Follows the place of one display.
pub struct Place {
    connection: Connection,
    events: EventQueue<Desktop>,
    desktop: Desktop,
    /// The connector of the display, such as "HDMI-A-1".
    connector: String,
}

impl Place {
    /// None outside a Wayland session, and for a target that is no display.
    pub fn follow(target: &CaptureTarget) -> Option<Self> {
        let displays = Display::all().ok()?;
        let name = displays
            .iter()
            .find(|display| display.target() == target)?
            .name();
        let (_card, connector) = name.split_once('-')?;
        let connection = Connection::connect_to_env().ok()?;
        let events = connection.new_event_queue();
        connection.display().get_registry(&events.handle(), ());
        Some(Self {
            connection,
            events,
            desktop: Desktop::default(),
            connector: connector.into(),
        })
    }

    /// The positions of the mouse that reach the display, as of the events
    /// that arrived. None while they do not tell.
    pub fn reach(&mut self) -> Option<Reach> {
        if let Err(error) = self.take_events() {
            if !self.desktop.outputs.is_empty() {
                eprintln!("the Wayland compositor is gone: {error}");
            }
            self.desktop.outputs.clear();
        }
        self.desktop.reach(&self.connector)
    }

    fn take_events(&mut self) -> Result<(), Box<dyn Error>> {
        self.connection.flush()?;
        if let Some(read) = self.connection.prepare_read() {
            match read.read() {
                Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                result => {
                    result?;
                }
            }
        }
        self.events.dispatch_pending(&mut self.desktop)?;
        Ok(())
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
    placed: Option<ZxdgOutputV1>,
    /// What the compositor tells now, which counts from its `done` event on.
    told: Told,
    done: Told,
}

#[derive(Clone, Debug, Default)]
struct Told {
    name: String,
    /// In the units of the desktop, whatever the scale of the display.
    area: Area,
    /// Rotated or mirrored: the axes of its scanout are not the desktop's.
    transformed: bool,
}

impl Desktop {
    fn reach(&self, connector: &str) -> Option<Reach> {
        let displays: Vec<&Told> = self.outputs.iter().map(|output| &output.done).collect();
        reach(&displays, connector)
    }

    /// Asks for the place of each output that was not asked for yet.
    fn place(&mut self, queue: &QueueHandle<Self>) {
        let Some(manager) = &self.manager else {
            return;
        };
        for output in &mut self.outputs {
            output
                .placed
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
fn reach(displays: &[&Told], connector: &str) -> Option<Reach> {
    // Mutter calls the connector "HDMI-A-1" of the kernel "HDMI-1".
    let of_mutter = connector.replacen("HDMI-A-", "HDMI-", 1);
    let shown = displays
        .iter()
        .find(|display| display.name == connector || display.name == of_mutter)?;
    if shown.transformed || displays.iter().any(|display| display.area.width == 0) {
        return None;
    }
    let areas = || displays.iter().map(|display| display.area);
    let (x, y) = (
        areas().map(|area| area.x).min()?,
        areas().map(|area| area.y).min()?,
    );
    let right = areas().map(|area| area.x + area.width as i32).max()?;
    let bottom = areas().map(|area| area.y + area.height as i32).max()?;
    let desktop = Area {
        x,
        y,
        width: (right - x) as u32,
        height: (bottom - y) as u32,
    };
    Reach::new(shown.area, desktop)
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
                        placed: None,
                        told: Told::default(),
                        done: Told::default(),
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
            wl_output::Event::Name { name } => output.told.name = name,
            wl_output::Event::Geometry { transform, .. } => {
                output.told.transformed = transform != WEnum::Value(wl_output::Transform::Normal);
            }
            wl_output::Event::Done => output.done = output.told.clone(),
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
                (output.told.area.x, output.told.area.y) = (x, y);
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                let size = (width.max(0) as u32, height.max(0) as u32);
                (output.told.area.width, output.told.area.height) = size;
            }
            // For compositors whose `wl_output` has no name yet.
            zxdg_output_v1::Event::Name { name } => output.told.name = name,
            zxdg_output_v1::Event::Done => output.done = output.told.clone(),
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(Desktop: ignore ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    fn display(name: &str, x: i32, y: i32, width: u32, height: u32) -> Told {
        let area = Area {
            x,
            y,
            width,
            height,
        };
        Told {
            name: name.into(),
            area,
            transformed: false,
        }
    }

    /// The KVM's display beside a 4K monitor at 200%, which both take
    /// 1920x1080 of the desktop.
    #[test]
    fn a_scaled_monitor_takes_its_scaled_size() {
        let monitor = display("DP-1", 0, 0, 1920, 1080);
        let kvm = display("HDMI-1", 1920, 0, 1920, 1080);
        let area = |x, width| Area {
            x,
            y: 0,
            width,
            height: 1080,
        };
        let expected = Reach::new(area(1920, 1920), area(0, 3840));
        assert!(expected.is_some());
        assert_eq!(reach(&[&monitor, &kvm], "HDMI-A-1"), expected);
        // One display is the whole desktop.
        assert_eq!(reach(&[&kvm], "HDMI-A-1"), None);
    }

    #[test]
    fn nothing_is_said_about_a_display_that_is_not_understood() {
        let monitor = display("DP-1", 0, 0, 1920, 1080);
        let kvm = display("HDMI-A-1", 1920, 0, 1920, 1080);
        assert!(reach(&[&monitor, &kvm], "HDMI-A-1").is_some());
        assert_eq!(reach(&[&monitor, &kvm], "DP-2"), None);
        // The compositor did not place every display yet.
        let unplaced = display("DP-3", 0, 0, 0, 0);
        assert_eq!(reach(&[&monitor, &kvm, &unplaced], "HDMI-A-1"), None);
        let turned = Told {
            transformed: true,
            ..kvm
        };
        assert_eq!(reach(&[&monitor, &turned], "HDMI-A-1"), None);
    }
}
