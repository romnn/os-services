//! Only PipeWire has a microphone on Linux (`pipewire`). This explains why
//! programs cannot hear a viewer when those devices are not loaded.

use crate::{direct::pulse::Connection, supervisor::sound};
use pulseaudio::protocol::{Command, ServerInfo};

const NO_SERVER: &str =
    "Programs there cannot hear you because the sound server on that computer does not answer";
const NO_PIPEWIRE: &str =
    "Programs there cannot hear you because that computer does not run PipeWire";
const INSTALL: &str = "To let programs there hear you, install the PipeWire devices on that \
                       computer with `sudo ipkvm-os-services --install-sound`. As the desktop user, \
                       repeat your service installation command, `ipkvm-os-services \
                       --install-service --serve` with `--before-sign-in` if you already use it.";
const RESTART: &str = "The PipeWire devices are configured but unavailable. As the desktop user, run \
                       `systemctl --user restart pipewire pipewire-pulse wireplumber` and reconnect. \
                       If the devices are still missing, run `sudo ipkvm-os-services --install-sound`, \
                       then restart sound and reconnect again.";

/// What someone has to do before programs can hear a viewer, if anything.
pub fn missing() -> Option<&'static str> {
    let server = Connection::open()
        .and_then(|mut server| server.ask(&Command::GetServerInfo))
        .ok();
    Some(server.map_or(NO_SERVER, |server| remedy(server, sound::enabled())))
}

fn remedy(server: ServerInfo, installed: bool) -> &'static str {
    if server
        .server_name
        .is_none_or(|name| !name.to_string_lossy().contains("PipeWire"))
    {
        return NO_PIPEWIRE;
    }
    if installed {
        RESTART
    } else {
        INSTALL
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pipewire_has_a_microphone() {
        let server = |name| ServerInfo {
            server_name: name,
            ..ServerInfo::default()
        };
        let pipewire = || server(Some(c"PulseAudio (on PipeWire 1.0.5)".into()));
        assert_eq!(remedy(server(None), false), NO_PIPEWIRE);
        assert_eq!(
            remedy(server(Some(c"pulseaudio".into())), false),
            NO_PIPEWIRE
        );
        assert_eq!(remedy(pipewire(), false), INSTALL);
        assert_eq!(remedy(pipewire(), true), RESTART);
    }
}
