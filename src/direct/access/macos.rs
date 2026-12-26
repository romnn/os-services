//! Tailscale's interface on a Mac. In each of its versions it is a `utun`
//! interface, as that of every other VPN is, with a number that macOS gives it.

use super::{in_tailnet, Interface};
use socket2::Socket;
use std::{io, net::IpAddr, num::NonZeroU32};

/// Whether Tailscale made the interface with this name and these addresses.
/// Another VPN can have IPv4 addresses of the same range, which is for shared
/// use. The IPv6 range is Tailscale's own, and it gives every computer of a
/// tailnet an address of it.
pub fn is_tailscale(name: &str, addresses: &[IpAddr]) -> bool {
    let own = |address: &IpAddr| address.is_ipv6() && in_tailnet(*address);
    name.starts_with("utun") && addresses.iter().any(own)
}

/// Makes everything that the socket sends leave through this interface. What
/// comes in needs no filter of its own. macOS drops a packet for the address of
/// a `utun` interface that arrives on another one, except from this computer
/// itself, which `may_connect` refuses. Only a Mac that forwards packets for
/// others takes it, and then the answer still goes into the tailnet, so that
/// its sender never gets a connection.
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
        let ips = |ips: &[&str]| ips.iter().map(|ip| ip.parse().unwrap()).collect::<Vec<_>>();
        let tailscale = ips(&["100.64.0.7", "fe80::1", "fd7a:115c:a1e0::7"]);
        assert!(is_tailscale("utun4", &tailscale));
        assert!(!is_tailscale("en0", &tailscale));
        // Another VPN, and one of the interfaces macOS has for itself.
        assert!(!is_tailscale("utun4", &ips(&["100.96.0.7", "fd00::7"])));
        assert!(!is_tailscale("utun0", &ips(&["fe80::1"])));
        assert!(!is_tailscale("utun0", &[]));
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
