//! Tailscale's interface on a Mac. The App Store's version, the standalone one
//! and `tailscaled` each have a `utun` interface, with a number that macOS gives
//! it. With userspace networking there is none, and the service waits for one.

use super::{address, in_tailnet, Interface};
use nix::ifaddrs::getifaddrs;
use socket2::Socket;
use std::{io, net::IpAddr, num::NonZeroU32};

/// The name of the interface, if Tailscale runs.
pub fn interface() -> io::Result<Option<String>> {
    let tailscale = getifaddrs()?.find(|interface| {
        let name = &interface.interface_name;
        address(interface).is_some_and(|own| is_tailscale(name, own))
    });
    Ok(tailscale.map(|interface| interface.interface_name))
}

/// Whether an interface with this name and this address is taken for
/// Tailscale's. The address has to be in the IPv6 range that Tailscale chose for
/// itself: another VPN can have IPv4 addresses like Tailscale's. This proves
/// neither who made the interface nor which tailnet it leads to.
fn is_tailscale(name: &str, own: IpAddr) -> bool {
    name.starts_with("utun") && own.is_ipv6() && in_tailnet(own)
}

/// Makes what the socket sends leave through this interface, the answers of its
/// connections too. It filters nothing that comes in. That is macOS's own rule: with
/// its default network settings, and without forwarding, it drops a packet for the
/// address of a `utun` interface that arrives on another one.
pub fn keep_to(socket: &Socket, interface: &Interface, ip: IpAddr) -> io::Result<()> {
    let number = NonZeroU32::new(interface.number);
    if ip.is_ipv4() {
        socket.bind_device_by_index_v4(number)
    } else {
        socket.bind_device_by_index_v6(number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::net::if_::if_nametoindex;
    use socket2::{Domain, Type};
    use std::net::SocketAddr;

    #[test]
    fn only_the_interface_of_tailscale_counts() {
        let tailscales = |name, own: &str| is_tailscale(name, own.parse().unwrap());
        assert!(tailscales("utun4", "fd7a:115c:a1e0::7"));
        assert!(!tailscales("en0", "fd7a:115c:a1e0::7"));
        // Another VPN, and one of the interfaces macOS has for itself.
        assert!(!tailscales("utun4", "100.96.0.7"));
        assert!(!tailscales("utun4", "fd00::7"));
        assert!(!tailscales("utun0", "fe80::1"));
    }

    #[test]
    fn a_socket_that_keeps_to_its_interface_still_gets_its_packets() {
        let name = "lo0".to_owned();
        let number = if_nametoindex(name.as_str()).unwrap();
        let interface = Interface { name, number };
        for ip in ["127.0.0.1", "::1"] {
            let address = SocketAddr::new(ip.parse().unwrap(), 0);
            let domain = Domain::for_address(address);
            let socket = Socket::new(domain, Type::DGRAM, None).unwrap();
            keep_to(&socket, &interface, address.ip()).unwrap();
            socket.bind(&address.into()).unwrap();
            let socket = std::net::UdpSocket::from(socket);
            let patience = Some(std::time::Duration::from_secs(5));
            socket.set_read_timeout(patience).unwrap();
            socket
                .send_to(b"text", socket.local_addr().unwrap())
                .unwrap();
            let mut buffer = [0; 8];
            assert_eq!(socket.recv(&mut buffer).unwrap(), 4);
        }
    }
}
