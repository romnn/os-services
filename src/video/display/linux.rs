//! The displays of Linux. Each has the one source that has its picture: the
//! scanout of its DRM connector, or, for an output that NVIDIA's X server
//! runs, the X screen. What reads a display later opens its `CaptureTarget`
//! and asks no more where the picture is.

use super::{drm, edid_monitor_name};
use crate::video::x11;
use std::io;

/// The length of the base block of an EDID, which holds the monitor's name
/// and tells one monitor from another.
pub const EDID_BASE_BLOCK: usize = 128;

/// Where capture finds the picture of a display.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CaptureTarget {
    /// The scanout of a DRM connector; connector 0 is the first of the card.
    Drm { device: String, connector: u32 },
    /// The part of the X screen that the output with this RandR name shows.
    X11 { output: String },
}

/// A rectangle of the desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

pub struct Display {
    name: String,
    width: u32,
    height: u32,
    refresh_hz: u32,
    /// What it shows of the desktop. A fractional scale of the X screen makes
    /// it larger than the picture.
    area: Area,
    primary: bool,
    online: bool,
    /// The base block of the monitor's EDID; empty without one.
    edid: Vec<u8>,
    target: CaptureTarget,
}

impl Display {
    /// The displays of both sources. A source that cannot be listed has none.
    pub fn all() -> io::Result<Vec<Self>> {
        Ok(Self::probe(|_| true).0)
    }

    /// The displays of both sources, and why one can be missing. A card does
    /// not matter where NVIDIA's X server draws the desktop: that knows its
    /// displays without one. A card that `may_open` does not allow, by its path,
    /// stays closed, and nothing is said about it.
    pub fn probe(may_open: impl FnMut(&str) -> bool) -> (Vec<Self>, Option<String>) {
        let (connectors, failure) = drm::Display::all(may_open);
        let (outputs, failure) = match x11::outputs() {
            Ok(Some(outputs)) => (outputs, None),
            Ok(None) => (Vec::new(), failure.map(|failure| failure.to_string())),
            Err(error) => (Vec::new(), Some(error)),
        };
        let displays = Self::listed(
            connectors.into_iter().map(Self::from).collect(),
            outputs.into_iter().map(Self::from).collect(),
        );
        (displays, failure)
    }

    /// Every connector and every output, each display once. A connector
    /// with no picture and the monitor of an output is left out: NVIDIA's X
    /// server runs it without DRM, and the output is that display.
    fn listed(connectors: Vec<Self>, outputs: Vec<Self>) -> Vec<Self> {
        let is_output = |connector: &Self| {
            !connector.edid.is_empty() && outputs.iter().any(|output| output.edid == connector.edid)
        };
        let mut displays: Vec<Self> = connectors
            .into_iter()
            .filter(|connector| connector.online || !is_output(connector))
            .collect();
        displays.extend(outputs);
        displays.sort_by_key(Self::name);
        displays
    }

    pub fn name(&self) -> String {
        self.name.clone()
    }
    pub fn width(&self) -> usize {
        self.width as usize
    }
    pub fn height(&self) -> usize {
        self.height as usize
    }
    pub fn refresh_hz(&self) -> u32 {
        self.refresh_hz
    }
    pub fn origin(&self) -> (i32, i32) {
        (self.area.x, self.area.y)
    }
    pub fn area(&self) -> Area {
        self.area
    }
    pub fn is_online(&self) -> bool {
        self.online
    }
    pub fn is_primary(&self) -> bool {
        self.primary
    }
    /// The monitor's name in its EDID.
    pub fn monitor(&self) -> Option<String> {
        edid_monitor_name(&self.edid)
    }
    pub fn target(&self) -> &CaptureTarget {
        &self.target
    }
    /// The DRM connector id; None for an output of the X server.
    pub fn connector(&self) -> Option<u32> {
        match &self.target {
            CaptureTarget::Drm { connector, .. } => Some(*connector),
            CaptureTarget::X11 { .. } => None,
        }
    }
}

impl From<drm::Display> for Display {
    fn from(connector: drm::Display) -> Self {
        let name = connector.name();
        let (x, y) = connector.origin();
        let (width, height) = (connector.width() as u32, connector.height() as u32);
        let mut edid = std::fs::read(format!("/sys/class/drm/{name}/edid")).unwrap_or_default();
        edid.truncate(EDID_BASE_BLOCK);
        Self {
            width,
            height,
            refresh_hz: connector.refresh_hz(),
            area: Area {
                x,
                y,
                width,
                height,
            },
            primary: connector.is_primary(),
            online: connector.is_online(),
            edid,
            target: CaptureTarget::Drm {
                device: connector.device(),
                connector: connector.connector(),
            },
            name,
        }
    }
}

impl From<x11::Output> for Display {
    fn from(output: x11::Output) -> Self {
        let (width, height) = output.shown.map_or((0, 0), |shown| shown.size);
        Self {
            name: format!("x11-{}", output.name),
            width,
            height,
            refresh_hz: output.shown.map_or(0, |shown| shown.refresh_hz),
            area: output.shown.map_or_else(Area::default, |shown| shown.area),
            primary: output.primary,
            online: output.shown.is_some(),
            edid: output.edid,
            target: CaptureTarget::X11 {
                output: output.name,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(name: &str, online: bool, monitor: &str, target: CaptureTarget) -> Display {
        Display {
            name: name.into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            area: Area::default(),
            primary: false,
            online,
            edid: monitor.into(),
            target,
        }
    }

    fn connector(name: &str, online: bool, monitor: &str) -> Display {
        let target = CaptureTarget::Drm {
            device: "/dev/dri/card0".into(),
            connector: 1,
        };
        display(name, online, monitor, target)
    }

    fn output(name: &str, online: bool, monitor: &str) -> Display {
        let target = CaptureTarget::X11 {
            output: name.into(),
        };
        display(&format!("x11-{name}"), online, monitor, target)
    }

    fn sources(displays: &[Display]) -> Vec<(String, bool)> {
        displays
            .iter()
            .map(|display| {
                let x11 = matches!(display.target(), CaptureTarget::X11 { .. });
                (display.name(), x11)
            })
            .collect()
    }

    /// A laptop whose NVIDIA GPU draws the X screen: the panel is on the
    /// Intel GPU and has a scanout, the KVM is on an NVIDIA port.
    #[test]
    fn each_display_of_two_gpus_has_the_source_with_its_picture() {
        let connectors = vec![
            connector("card0-eDP-1", true, "panel"),
            connector("card1-HDMI-A-1", false, "JetKVM"),
        ];
        let displays = Display::listed(connectors, vec![output("HDMI-0", true, "JetKVM")]);
        assert_eq!(
            sources(&displays),
            [("card0-eDP-1".into(), false), ("x11-HDMI-0".into(), true)]
        );
    }

    #[test]
    fn the_connectors_are_the_displays_where_the_x_server_runs_none() {
        // A display asleep stays listed: capture waits for it.
        let connectors = vec![
            connector("card0-eDP-1", true, "panel"),
            connector("card0-HDMI-A-1", false, "JetKVM"),
        ];
        let displays = Display::listed(connectors, Vec::new());
        assert_eq!(
            sources(&displays),
            [
                ("card0-HDMI-A-1".into(), false),
                ("card0-eDP-1".into(), false)
            ]
        );
    }

    #[test]
    fn an_output_is_a_display_without_its_connector() {
        // No connector is listed without libdrmtap.
        let displays = Display::listed(Vec::new(), vec![output("DP-2", true, "monitor")]);
        assert_eq!(sources(&displays), [("x11-DP-2".into(), true)]);
        // An output that is off is the display, not its connector.
        let connectors = vec![connector("card1-DP-2", false, "monitor")];
        let displays = Display::listed(connectors, vec![output("DP-2", false, "monitor")]);
        assert_eq!(sources(&displays), [("x11-DP-2".into(), true)]);
    }

    #[test]
    fn a_connector_stays_a_display_unless_an_output_is_the_same_one() {
        let outputs = || vec![output("DP-2", true, "monitor")];
        // Another monitor, on a GPU that the X server does not run.
        let asleep = vec![connector("card2-DP-4", false, "another")];
        assert_eq!(Display::listed(asleep, outputs()).len(), 2);
        // A second monitor of the same make that shows a scanout.
        let twin = vec![connector("card0-DP-1", true, "monitor")];
        assert_eq!(Display::listed(twin, outputs()).len(), 2);
        // Monitors without an EDID are not known to be the same.
        let unnamed = vec![connector("card1-DP-2", false, "")];
        let displays = Display::listed(unnamed, vec![output("DP-2", true, "")]);
        assert_eq!(displays.len(), 2);
    }
}
