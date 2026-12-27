//! A 4K monitor for a Linux computer that has none. Its graphics driver is
//! told that one is plugged into an empty connector. The desktop then draws
//! for it, and the capture and the encoder work as with any other display.

use super::{
    linux::{install_rule, require_root},
    run,
};
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
};

pub const INSTALL_FLAG: &str = "--install-linux-display";
pub const UNINSTALL_FLAG: &str = "--uninstall-linux-display";

/// The rule for one connector, which stands as `CONNECTOR` in it.
const RULE: &str = include_str!("../../packaging/linux/72-ipkvm-display.rules");
const RULE_PATH: &str = "/etc/udev/rules.d/72-ipkvm-display.rules";
const EDID_PATH: &str = "/lib/firmware/edid/ipkvm-display.bin";
/// Which file the kernel reads instead of asking the monitor at a connector.
/// Unlike `edid_override` in debugfs, it takes a value under Secure Boot too.
const EDID_PARAMETER: &str = "/sys/module/drm/parameters/edid_firmware";
/// Where the kernel lists every graphics card and connector, such as `card0`
/// and `card0-HDMI-A-1`.
const DRM_DEVICES: &str = "/sys/class/drm";

/// What the monitor says about itself: 3840x2160 at 60 Hz, or less if the
/// connector or the user wants it. It has no size, so that no desktop scales
/// for it, and no sound. `edid-decode --check` accepts it.
#[rustfmt::skip]
const EDID: [u8; 256] = [
    // The header, the maker "IPK", which nobody has registered, product 1, no
    // serial number, the year 2026, and EDID 1.3.
    0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00,
    0x26, 0x0b, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x24, 0x01, 0x03,
    // Digital, no size, gamma 2.2, and the colors of sRGB.
    0x80, 0x00, 0x00, 0x78, 0x0e,
    0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54,
    // 640x480, 800x600 and 1024x768, and eight unused entries.
    0x21, 0x08, 0x00,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    // 3840x2160 at 60 Hz. The first one is the preferred one.
    0x08, 0xe8, 0x00, 0x30, 0xf2, 0x70, 0x5a, 0x80, 0xb0, 0x58, 0x8a, 0, 0, 0, 0, 0, 0, 0x1e,
    // 2560x1440 at 60 Hz.
    0x56, 0x5e, 0x00, 0xa0, 0xa0, 0xa0, 0x29, 0x50, 0x30, 0x20, 0x35, 0, 0, 0, 0, 0, 0, 0x1a,
    // The name.
    0, 0, 0, 0xfc, 0, b'O', b'S', b' ', b'S', b'e', b'r', b'v', b'i', b'c', b'e', b's', b'\n', b' ',
    // 29 to 61 Hz, 30 to 135 kHz, and up to 600 MHz.
    0, 0, 0, 0xfd, 0, 29, 61, 30, 135, 60, 0, b'\n', b' ', b' ', b' ', b' ', b' ', b' ',
    // One more block follows, and the checksum of this one.
    1, 0x52,
    // The CTA-861 block, whose detailed timings would start at byte 28.
    0x02, 0x03, 28, 0x81,
    // 3840x2160 at 60 and at 30 Hz, 1920x1080 and 1280x720.
    0x44, 97, 95, 16, 4,
    // The driver chooses the range of the colors, and nothing is cut off.
    0xe2, 0x00, 0x4a,
    // HDMI, up to 340 MHz.
    0x67, 0x03, 0x0c, 0x00, 0x10, 0x00, 0x00, 0x44,
    // HDMI 2, up to 600 MHz, which 3840x2160 at 60 Hz needs.
    0x67, 0xd8, 0x5d, 0xc4, 0x01, 0x78, 0x80, 0x00,
    // Unused, up to the checksum of this block.
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0xf7,
];

/// Where a monitor can be plugged in.
struct Connector {
    /// The name without the card, whose number can change, such as
    /// `HDMI-A-1`.
    name: String,
    path: PathBuf,
}

/// Adds the monitor at the empty connector with this name, now and at each
/// start of the computer.
pub fn install(name: Option<&str>) -> Result<(), Box<dyn Error>> {
    require_root()?;
    if Path::new(RULE_PATH).exists() {
        return Err(format!("a display is installed; {UNINSTALL_FLAG} removes it").into());
    }
    let mut free = connectors(Path::new(DRM_DEVICES));
    free.retain(is_empty);
    let Some(connector) = free.iter().find(|free| Some(&*free.name) == name) else {
        let names: Vec<&str> = free.iter().map(|free| &*free.name).collect();
        return Err(match &names[..] {
            [] => "no graphics card has an empty connector".into(),
            names => format!("name an empty connector: {}", names.join(", ")).into(),
        });
    };
    let name = &connector.name;
    let replaced = fs::read_to_string(EDID_PARAMETER)
        .map_err(|error| format!("could not read {EDID_PARAMETER}: {error}"))?;
    if !replaced.trim().is_empty() {
        return Err(format!("the kernel replaces another monitor's EDID: {replaced}").into());
    }
    println!("adding a 4K monitor at {name}, through {EDID_PATH} and {RULE_PATH}");
    fs::create_dir_all("/lib/firmware/edid")
        .and_then(|()| fs::write(EDID_PATH, EDID))
        .map_err(|error| format!("could not write {EDID_PATH}: {error}"))?;
    install_rule(RULE_PATH, &RULE.replace("CONNECTOR", name))?;
    let connectors = format!("--sysname-match=card*-{name}");
    run(
        "udevadm",
        &["trigger", "--action=add", "--settle", &connectors],
    )?;
    if !has_the_edid(connector) {
        fs::write(connector.path.join("status"), "detect")?;
        uninstall()?;
        return Err("the graphics driver did not take the monitor, so it is removed again".into());
    }
    Ok(())
}

/// Takes the monitor away, now and for each start of the computer.
pub fn uninstall() -> Result<(), Box<dyn Error>> {
    require_root()?;
    fs::remove_file(RULE_PATH).map_err(|error| format!("could not remove {RULE_PATH}: {error}"))?;
    run("udevadm", &["control", "--reload-rules"])?;
    // The zero ends the string. An empty write would not reach the kernel.
    fs::write(EDID_PARAMETER, [0])?;
    for connector in connectors(Path::new(DRM_DEVICES)) {
        if has_the_edid(&connector) {
            fs::write(connector.path.join("status"), "detect")?;
        }
    }
    Ok(fs::remove_file(EDID_PATH)?)
}

fn connectors(devices: &Path) -> Vec<Connector> {
    let entries = fs::read_dir(devices).into_iter().flatten().flatten();
    let mut connectors: Vec<Connector> = entries
        .filter_map(|entry| {
            let device = entry.file_name().into_string().ok()?;
            let (_card, name) = device.split_once('-')?;
            Some(Connector {
                name: name.to_owned(),
                path: entry.path(),
            })
        })
        .collect();
    connectors.sort_by(|one, other| one.name.cmp(&other.name));
    connectors
}

fn is_empty(connector: &Connector) -> bool {
    fs::read_to_string(connector.path.join("status"))
        .is_ok_and(|status| status.trim() == "disconnected")
}

/// Whether the driver took this module's EDID for the monitor there.
fn has_the_edid(connector: &Connector) -> bool {
    fs::read(connector.path.join("edid")).is_ok_and(|edid| edid == EDID)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checksums_of_the_edid_are_right() {
        for block in EDID.chunks(128) {
            assert_eq!(
                block
                    .iter()
                    .fold(0, |sum: u8, byte| sum.wrapping_add(*byte)),
                0
            );
        }
    }

    #[test]
    fn only_an_empty_connector_is_free() {
        let root = std::env::temp_dir().join(format!("connectors-{}", std::process::id()));
        for (device, status) in [
            ("card0", None),
            ("card0-DP-1", Some("connected\n")),
            ("card0-HDMI-A-1", Some("disconnected\n")),
            ("card1-Writeback-1", Some("unknown\n")),
            ("renderD128", None),
        ] {
            fs::create_dir_all(root.join(device)).unwrap();
            if let Some(status) = status {
                fs::write(root.join(device).join("status"), status).unwrap();
            }
        }
        let mut free = connectors(&root);
        free.retain(is_empty);
        let names: Vec<&str> = free.iter().map(|free| &*free.name).collect();
        assert_eq!(names, ["HDMI-A-1"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_rule_names_the_file_that_the_install_writes() {
        let (folder, file) = EDID_PATH.split_at("/lib/firmware/".len());
        assert_eq!(folder, "/lib/firmware/");
        assert!(RULE.contains(&format!("TEST==\"{EDID_PATH}\"")));
        assert!(RULE.contains(&format!("=\"CONNECTOR:{file}\"")));
    }
}
