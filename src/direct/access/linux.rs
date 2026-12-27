//! Tailscale's interface on Linux.

use super::Interface;
use socket2::{Socket, Type};
use std::{io, net::IpAddr};

/// Whether this address is one of Tailscale's interface.
pub fn is_tailscale(own: &if_addrs::Interface) -> bool {
    own.name == "tailscale0"
}

/// Makes the socket take only what arrives on this interface.
pub fn keep_to(socket: &Socket, interface: &Interface, _ip: IpAddr) -> io::Result<()> {
    socket.bind_device(Some(interface.name.as_bytes()))
}

/// Lets a service that starts again have its port back at once.
pub fn claim_port(socket: &Socket, kind: Type) -> io::Result<()> {
    socket.set_reuse_address(kind == Type::STREAM)
}
