//! At the sign-in screen the mouse spans every active display. The capture
//! knows which one it shows, but a second card can change where a click lands
//! without disturbing that capture.

use nix::{
    errno::Errno,
    sys::socket::{self, AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType},
};
use std::{
    fs::{self, File},
    io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::FileExt,
    },
    path::Path,
    sync::Mutex,
};

pub struct Layout {
    events: Mutex<Option<OwnedFd>>,
    connectors: Vec<Connector>,
}

struct Connector {
    name: String,
    status: File,
    enabled: bool,
}

impl Layout {
    /// Subscribe before listing the connectors so a card that appears during
    /// the probe cannot escape both. None if a connector went away while
    /// we were looking.
    pub fn watch() -> io::Result<Option<Self>> {
        let events = socket::socket(
            AddressFamily::Netlink,
            SockType::Datagram,
            SockFlag::SOCK_CLOEXEC,
            SockProtocol::NetlinkKObjectUEvent,
        )?;
        socket::bind(events.as_raw_fd(), &NetlinkAddr::new(0, 1))?;
        Self::open(Path::new("/sys/class/drm"), events)
    }

    fn open(folder: &Path, events: OwnedFd) -> io::Result<Option<Self>> {
        let mut connectors = Vec::new();
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("card") || !name.contains('-') {
                continue;
            }
            let path = entry.path();
            let read = File::open(path.join("enabled")).and_then(|status| {
                Ok(Connector {
                    name,
                    enabled: enabled(&status)?,
                    status,
                })
            });
            match read {
                Ok(connector) => connectors.push(connector),
                Err(_) if !path.try_exists()? => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        Ok(Some(Self {
            events: Mutex::new(Some(events)),
            connectors,
        }))
    }

    pub fn alone(&self, name: &str) -> bool {
        let active = self.connectors.iter().filter(|port| port.enabled);
        active.map(|port| port.name.as_str()).eq([name])
    }

    /// Input checks the same files even while no picture is ordered. An
    /// existing connector can come on without a hotplug event. Whoever sees
    /// a change first retires the mapping until capture probes all cards again.
    pub fn changed(&self) -> bool {
        let mut events = self.events.lock().unwrap();
        let Some(socket) = events.as_ref() else {
            return true;
        };
        if self
            .connectors
            .iter()
            .all(|port| enabled(&port.status).ok() == Some(port.enabled))
            && unchanged(socket)
        {
            return false;
        }
        *events = None;
        true
    }
}

fn enabled(status: &File) -> io::Result<bool> {
    let mut buffer = [0; 16];
    let count = status.read_at(&mut buffer, 0)?;
    match &buffer[..count] {
        b"enabled\n" => Ok(true),
        b"disabled\n" => Ok(false),
        _ => Err(io::Error::other("unknown DRM connector state")),
    }
}

/// A lost or truncated event could be a new connector.
fn unchanged(socket: &OwnedFd) -> bool {
    let mut buffer = [0; 4096];
    loop {
        match socket::recv(socket.as_raw_fd(), &mut buffer, MsgFlags::MSG_DONTWAIT) {
            Ok(count) if count < buffer.len() => {
                let mut fields = buffer[..count].split(|&byte| byte == 0);
                if fields.any(|field| field == b"SUBSYSTEM=drm") {
                    return false;
                }
            }
            Err(Errno::EAGAIN) => return true,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{direct::video::Source, video::display::CaptureTarget};
    use std::{os::unix::net::UnixDatagram, sync::Arc};

    const PANEL: &str = "card0-eDP-1";

    impl Source {
        pub fn sign_in_panel(folder: &Path) -> (Self, Arc<Layout>, UnixDatagram) {
            let panel = folder.join(PANEL);
            fs::create_dir_all(&panel).unwrap();
            fs::write(panel.join("enabled"), "enabled\n").unwrap();
            let (send, receive) = UnixDatagram::pair().unwrap();
            let layout = Arc::new(Layout::open(folder, receive.into()).unwrap().unwrap());
            let mut source = Self::numbered(1);
            source.name = PANEL.into();
            source.target = CaptureTarget::Drm {
                device: "/dev/dri/card0".into(),
                connector: 1,
            };
            source.sign_in = Arc::downgrade(&layout);
            if !layout.alone(PANEL) {
                source.bounds = None;
            }
            (source, layout, send)
        }
    }

    #[test]
    fn only_a_vanished_connector_calls_for_another_probe() {
        let folder = tempfile::tempdir().unwrap();
        let panel = folder.path().join(PANEL);
        let open = || Layout::open(folder.path(), UnixDatagram::unbound().unwrap().into());
        // A sysfs link whose device has gone away.
        std::os::unix::fs::symlink("gone", &panel).unwrap();
        assert!(open().unwrap().is_none());
        fs::remove_file(&panel).unwrap();
        fs::create_dir(panel).unwrap();
        assert!(open().is_err());
    }

    /// The panel keeps showing the same picture and no more are ordered.
    #[test]
    fn a_display_on_another_card_takes_the_mouse_away() {
        let folder = tempfile::tempdir().unwrap();
        let other = folder.path().join("card1-DP-1");
        fs::create_dir(&other).unwrap();
        let status = other.join("enabled");
        fs::write(&status, "disabled\n").unwrap();
        let capture = || Source::sign_in_panel(folder.path());
        let (panel, layout, _events) = capture();
        assert!(panel.sign_in_bounds().is_some());

        fs::write(&status, "enabled\n").unwrap();
        assert_eq!(panel.sign_in_bounds(), None);
        assert!(layout.changed());
        let (both, multiple, _) = capture();
        assert_eq!(both.sign_in_bounds(), None);

        fs::write(&status, "disabled\n").unwrap();
        assert!(multiple.changed());
        assert_eq!(panel.sign_in_bounds(), None);
        let (again, alone, _) = capture();
        assert!(again.sign_in_bounds().is_some());
        drop(alone);
        assert_eq!(again.sign_in_bounds(), None);
    }

    #[test]
    fn a_new_connector_retires_the_layout_before_the_next_picture() {
        let folder = tempfile::tempdir().unwrap();
        let (panel, layout, events) = Source::sign_in_panel(folder.path());
        events.send(b"change\0SUBSYSTEM=input\0").unwrap();
        assert!(panel.sign_in_bounds().is_some());
        events.send(b"add\0SUBSYSTEM=drm\0").unwrap();
        assert_eq!(panel.sign_in_bounds(), None);
        assert!(layout.changed());
    }
}
