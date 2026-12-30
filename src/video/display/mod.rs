//! The displays capture can bind to. Capture and the KVM's display picker
//! use the same display names on each platform: the GDI device name on
//! Windows, the CGDirectDisplayID on macOS, and "card-connector" DRM names
//! on Linux, or "x11-output" for an output that NVIDIA's X server runs.

#[cfg(target_os = "linux")]
mod drm;
mod layout;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod select;
#[cfg(windows)]
mod windows;

pub use layout::{adopted_size, apply_layout, apply_mode, SETS_MODE};
#[cfg(target_os = "linux")]
pub use linux::{Area, CaptureTarget, Display, EDID_BASE_BLOCK};
#[cfg(target_os = "macos")]
pub use macos::Display;
pub use select::DisplaySelector;
#[cfg(windows)]
pub use windows::{Com, Display, Output};

use super::message::Reach;
use std::io;

/// How the monitor name starts in each EDID that a JetKVM presents, for
/// example "JetKVM v1" and "JetKVM Guest".
const JETKVM_MONITOR_NAME: &str = "JetKVM";

/// True for the monitor name of a display that a JetKVM presents. The
/// name tells the KVM display from the others: the manufacturer id of its
/// EDID does not, because a JetKVM has no id of its own.
pub fn is_jetkvm_monitor_name(name: &str) -> bool {
    name.get(..JETKVM_MONITOR_NAME.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(JETKVM_MONITOR_NAME))
}

/// The monitor name in an EDID.
#[cfg(any(target_os = "linux", test))]
pub fn edid_monitor_name(edid: &[u8]) -> Option<String> {
    edid_text(edid, 0xfc)
}

/// The maker, model and serial number follow the monitor between connectors.
/// Some monitors share the numeric serial but have distinct text serials.
#[cfg(any(target_os = "linux", test))]
fn edid_monitor(edid: &[u8]) -> Option<String> {
    let numbers = edid.get(8..16)?.iter().map(|byte| format!("{byte:02x}"));
    let serial = edid_text(edid, 0xff).unwrap_or_default();
    Some(format!("{}-{serial}", numbers.collect::<String>()))
}

/// The text of the display descriptor with this tag in the base block, up to its line
/// feed.
#[cfg(any(target_os = "linux", test))]
fn edid_text(edid: &[u8], tag: u8) -> Option<String> {
    let descriptor = edid
        .get(54..126)?
        .chunks_exact(18)
        .find(|descriptor| descriptor[..4] == [0, 0, 0, tag])?;
    let text = descriptor[5..].split(|&byte| byte == b'\n').next()?;
    Some(String::from_utf8_lossy(text).trim_end().to_string())
}

/// The panel of a laptop often has no monitor name in its EDID.
const BUILT_IN: &str = "Built-in display";

impl Display {
    /// The frame rate of a stream of this display that may have up to `most`
    /// frames a second. An encoder that is told more than it gets spends only
    /// a part of its bitrate, because it shares that out over them.
    pub fn shown_fps(&self, most: u64) -> u64 {
        shown_fps(most, self.refresh_hz())
    }

    /// The positions of the KVM's mouse that reach this display. Windows and macOS
    /// spread an absolute mouse over the main display alone, whose corner is where
    /// their desktop begins, as is that of its mirrors. On Linux, the capture finds
    /// them out itself (`video::pointer`).
    pub fn reach(&self) -> Reach {
        if cfg!(target_os = "linux") || self.origin() == (0, 0) {
            Reach::ALL
        } else {
            Reach::NONE
        }
    }
}

/// A display shows no more pictures than its refresh rate, and copies between
/// two of them would be the same. A mode that names no rate limits nothing.
pub(crate) fn shown_fps(most: u64, refresh_hz: u32) -> u64 {
    match refresh_hz {
        0 => most,
        refresh_hz => most.min(refresh_hz.into()),
    }
}

/// Prefer an exact ID. A monitor at a different connector counts only if
/// no other connected monitor has the same EDID identity.
pub fn find<'a>(ids: impl Iterator<Item = &'a str> + Clone, wanted: &str) -> Option<&'a str> {
    let monitor = |id: &'a str| id.rsplit_once('@').map(|(monitor, _)| monitor);
    ids.clone().find(|id| *id == wanted).or_else(|| {
        let (known, _) = wanted
            .rsplit_once('@')
            .filter(|(known, _)| !known.is_empty())?;
        let mut same = ids.filter(|id| monitor(id) == Some(known));
        same.next().filter(|_| same.next().is_none())
    })
}

/// The online display with this name.
pub fn find_online(name: &str) -> io::Result<Option<Display>> {
    Ok(Display::all()?
        .into_iter()
        .find(|display| display.name() == name && display.is_online()))
}

/// The names of the online displays, for the KVM's display picker.
pub fn online_names() -> Vec<String> {
    Display::all()
        .unwrap_or_default()
        .into_iter()
        .filter(|display| display.is_online())
        .map(|display| display.name())
        .collect()
}

/// One line describing every display, for the log.
pub fn describe(displays: &[Display]) -> String {
    displays
        .iter()
        .map(|display| {
            format!(
                "{}={}x{} origin={:?} primary={} online={}",
                display.name(),
                display.width(),
                display.height(),
                display.origin(),
                display.is_primary(),
                display.is_online()
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The base block of the EDID that the JetKVM firmware builds for OS
    /// Services at 1920x1080.
    const JETKVM_GUEST: &str = "00FFFFFFFFFFFF0028B412404D3C2B1A24240103802C187856EE91A3544C99260F505400000001010101010101010101010101010101023A801871382D40582C4500BBF91000001E000000FC004A65744B564D2047756573740A000000FD0017781E8C3C000A202020202020000000FF004A4B564731413242334334440A01C8";
    /// The base block of a DELL D2721H.
    const DELL: &str = "00FFFFFFFFFFFF0010AC132045393639201E0103803C22782ACD25A3574B9F270D5054A54B00714F8180A9C0D1C00101010101010101023A801871382D40582C450056502100001E000000FF00335335475132330A2020202020000000FC0044454C4C204432373231480A20000000FD00384C1E5311000A2020202020200181";

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn the_monitor_name_in_the_edid_tells_the_kvm_display_from_another() {
        let name = edid_monitor_name(&bytes(JETKVM_GUEST)).unwrap();
        assert_eq!(name, "JetKVM Guest");
        assert!(is_jetkvm_monitor_name(&name));

        let name = edid_monitor_name(&bytes(DELL)).unwrap();
        assert_eq!(name, "DELL D2721H");
        assert!(!is_jetkvm_monitor_name(&name));
    }

    #[test]
    fn a_stream_has_no_more_frames_than_its_display() {
        assert_eq!(shown_fps(120, 60), 60);
        assert_eq!(shown_fps(30, 60), 30);
        // A mode without timings names no refresh rate.
        assert_eq!(shown_fps(120, 0), 120);
    }

    #[test]
    fn a_monitor_has_the_same_identity_at_every_connector() {
        let dell = edid_monitor(&bytes(DELL)).unwrap();
        assert_eq!(dell, "10ac132045393639-3S5GQ23");
        assert_ne!(edid_monitor(&bytes(JETKVM_GUEST)), Some(dell));
    }

    #[test]
    fn a_display_is_found_again_by_its_monitor() {
        let found = |ids: &[&str], wanted| {
            let found = find(ids.iter().copied(), wanted);
            found.map(ToOwned::to_owned)
        };
        let twins = ["dell@DP-1", "dell@DP-2", "@Virtual-1"];
        for (ids, wanted, expected) in [
            (&twins[..], "dell@DP-2", Some("dell@DP-2")),
            // It is at another connector.
            (&twins[1..], "dell@DP-1", Some("dell@DP-2")),
            // Either of them could be it.
            (&twins, "dell@DP-3", None),
            (&twins, "lg@DP-1", None),
            // Nothing tells a display without a monitor from another.
            (&twins, "@Virtual-2", None),
            // Windows and macOS have IDs of their own.
            (&["8F2C", "8F2D"], "8F2D", Some("8F2D")),
            (&["8F2C"], "8F2D", None),
        ] {
            assert_eq!(
                found(ids, wanted).as_deref(),
                expected,
                "{wanted} in {ids:?}"
            );
        }
    }

    #[test]
    fn a_connector_without_an_edid_has_no_monitor_name() {
        assert_eq!(edid_monitor_name(&[]), None);
        assert_eq!(edid_monitor(&[]), None);
    }
}
