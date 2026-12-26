//! Tailscale's interface on Linux.

use super::Interface;
use socket2::Socket;
use std::{io, net::IpAddr};

/// Whether Tailscale made the interface with this name, which it gives to no
/// other one.
pub fn is_tailscale(name: &str, _addresses: &[IpAddr]) -> bool {
    name == "tailscale0"
}

/// Makes the socket take only what arrives on this interface.
pub fn keep_to(socket: &Socket, interface: &Interface, _ip: IpAddr) -> io::Result<()> {
    socket.bind_device(Some(interface.name.as_bytes()))
}
