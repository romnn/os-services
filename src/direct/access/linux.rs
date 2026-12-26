//! Tailscale's interface on Linux.

use super::Interface;
use socket2::Socket;
use std::{io, net::IpAddr};

/// The name of the interface, whether Tailscale runs or not.
pub fn interface() -> io::Result<Option<String>> {
    Ok(Some("tailscale0".into()))
}

/// Makes the socket take only what arrives on this interface.
pub fn keep_to(socket: &Socket, interface: &Interface, _ip: IpAddr) -> io::Result<()> {
    socket.bind_device(Some(interface.name.as_bytes()))
}
