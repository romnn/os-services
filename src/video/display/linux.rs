//! The displays of Linux: the outputs of the X screen under X11, and otherwise
//! the DRM connectors. What reads a display later opens its `CaptureTarget` and
//! asks no more where the picture is.

use super::{drm, edid_monitor, edid_monitor_name, BUILT_IN};
use crate::video::x11::{self, Outputs};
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
    /// `nvidia` is whether NVIDIA's proprietary driver draws that screen.
    X11 { output: String, nvidia: bool },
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
    /// A display with a picture, for tests of which one is shown.
    #[cfg(test)]
    pub fn named(name: &str, primary: bool) -> Self {
        Self {
            name: name.into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            area: Area::default(),
            primary,
            online: true,
            edid: Vec::new(),
            target: CaptureTarget::X11 {
                output: name.into(),
                nvidia: false,
            },
        }
    }

    /// The displays for a KVM, which remembers connector names across X11
    /// and Wayland. Only the X server knows which outputs it shows.
    pub fn all() -> io::Result<Vec<Self>> {
        let Ok(outputs) = x11::outputs() else {
            return Ok(Vec::new());
        };
        let (connectors, _) = Self::on_cards(|_| true);
        Ok(match outputs {
            Some(outputs) => Self::on_x11(outputs, &connectors),
            None => connectors,
        })
    }

    /// A direct connection always remembers the RandR name. Access to the
    /// card can come and go while the same output stays connected.
    pub fn on_desktop(may_open: impl FnMut(&str) -> bool) -> (Vec<Self>, Option<String>) {
        match x11::outputs() {
            Ok(Some(screen)) => (Self::on_x11(screen, &[]), None),
            Ok(None) => Self::on_cards(may_open),
            Err(error) => (Vec::new(), Some(error)),
        }
    }

    pub fn on_x11(screen: Outputs, connectors: &[Self]) -> Vec<Self> {
        let mut displays: Vec<_> = screen
            .outputs
            .into_iter()
            .map(|output| Self::of_x11(output, screen.nvidia, connectors))
            .collect();
        displays.sort_by_key(Self::name);
        displays
    }

    /// The displays on the cards alone. An X server behind the sign-in
    /// screen can still answer for the desktop it shows.
    pub fn on_cards(may_open: impl FnMut(&str) -> bool) -> (Vec<Self>, Option<String>) {
        let (connectors, failure) = drm::Display::all(may_open);
        let displays = connectors.into_iter().map(Self::from).collect();
        (displays, failure.map(|failure| failure.to_string()))
    }

    /// An output of the X screen. It has the name of its connector, which it also
    /// has under Wayland and which a KVM remembers, or else its own.
    fn of_x11(output: x11::Output, nvidia: bool, connectors: &[Self]) -> Self {
        let connector = output.connector.and_then(|id| {
            let candidates = connectors.iter().filter(|one| one.connector() == Some(id));
            // A second GPU can have the same number even when it is missing
            // from the list. A known mismatch rules out a lone connector too.
            if let Some(one) = only(candidates.clone()) {
                let agrees =
                    output.edid.is_empty() || one.edid.is_empty() || one.edid == output.edid;
                return agrees.then_some(one);
            }
            only(candidates.filter(|one| !output.edid.is_empty() && one.edid == output.edid))
        });
        let name = connector.map_or_else(|| format!("x11-{}", output.name), Self::name);
        let (width, height) = output.shown.map_or((0, 0), |shown| shown.size);
        Self {
            name,
            width,
            height,
            refresh_hz: output.shown.map_or(0, |shown| shown.refresh_hz),
            area: output.shown.map_or_else(Area::default, |shown| shown.area),
            primary: output.primary,
            online: output.shown.is_some(),
            edid: output.edid,
            target: CaptureTarget::X11 {
                output: output.name,
                nvidia,
            },
        }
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

    /// The EDID follows the monitor to another connector. The connector
    /// distinguishes monitors with the same EDID.
    pub fn monitor_id(&self) -> Option<String> {
        let monitor = edid_monitor(&self.edid).unwrap_or_default();
        Some(format!("{monitor}@{}", self.name))
    }

    pub fn title(&self) -> String {
        let connector = self
            .name
            .split_once('-')
            .map_or(self.name.as_str(), |(_, name)| name);
        let mut panels = ["eDP", "LVDS", "DSI"].iter();
        if panels.any(|panel| connector.starts_with(panel)) {
            return BUILT_IN.into();
        }
        self.monitor()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| connector.into())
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

fn only<T>(mut found: impl Iterator<Item = T>) -> Option<T> {
    let first = found.next()?;
    found.next().is_none().then_some(first)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn connector(name: &str, connector: u32, monitor: &str) -> Display {
        Display {
            edid: monitor.into(),
            target: CaptureTarget::Drm {
                device: "/dev/dri/card0".into(),
                connector,
            },
            ..Display::named(name, false)
        }
    }

    fn name(connector: Option<u32>, monitor: &str, connectors: &[Display]) -> String {
        let output = x11::Output {
            name: "HDMI-1".into(),
            connector,
            primary: false,
            edid: monitor.into(),
            shown: None,
        };
        let display = Display::of_x11(output, false, connectors);
        let is_output =
            |target: &_| matches!(target, CaptureTarget::X11 { output, .. } if output == "HDMI-1");
        assert!(is_output(display.target()));
        display.name()
    }

    #[test]
    fn a_display_without_an_edid_uses_its_connector() {
        let panel = Display::named("card0-eDP-1", true);
        let external = Display::named("card0-DP-1", false);
        assert_eq!(panel.title(), BUILT_IN);
        assert_eq!(external.title(), "DP-1");
        assert_eq!(external.monitor_id().as_deref(), Some("@card0-DP-1"));
    }

    #[test]
    fn an_output_has_the_name_of_its_connector() {
        let connectors = [
            connector("card0-DP-1", 95, "office"),
            connector("card0-HDMI-A-1", 103, "JetKVM"),
        ];
        assert_eq!(name(Some(103), "JetKVM", &connectors), "card0-HDMI-A-1");
        // A monitor can have no EDID, or a cable that does not carry it.
        assert_eq!(name(Some(103), "", &connectors), "card0-HDMI-A-1");
        // The connector of another GPU, whose own are not listed.
        assert_eq!(name(Some(103), "studio", &connectors), "x11-HDMI-1");
        // The drivers of NVIDIA and of a server without a display give no number.
        assert_eq!(name(None, "JetKVM", &connectors), "x11-HDMI-1");
        assert_eq!(name(Some(103), "JetKVM", &[]), "x11-HDMI-1");
    }

    #[test]
    fn the_monitor_tells_connectors_of_two_gpus_with_one_number_apart() {
        let mut connectors = [
            connector("card0-DP-1", 95, "office"),
            connector("card1-HDMI-A-1", 95, "JetKVM"),
        ];
        assert_eq!(name(Some(95), "JetKVM", &connectors), "card1-HDMI-A-1");
        // No guess, which could be the other monitor.
        assert_eq!(name(Some(95), "studio", &connectors), "x11-HDMI-1");
        connectors[0].edid.clear();
        assert_eq!(name(Some(95), "JetKVM", &connectors), "card1-HDMI-A-1");
        assert_eq!(name(Some(95), "studio", &connectors), "x11-HDMI-1");
        assert_eq!(name(Some(95), "", &connectors), "x11-HDMI-1");
        connectors[0].edid = "JetKVM".into();
        assert_eq!(name(Some(95), "JetKVM", &connectors), "x11-HDMI-1");
    }
}
