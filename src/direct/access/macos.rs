//! Tailscale's interface on a Mac. The App Store's version, the standalone one
//! and `tailscaled` each have a `utun` interface, with a number that macOS gives
//! it. With userspace networking there is none, and the service waits for one.

use super::{in_tailnet, Interface};
use socket2::{Domain, Socket, Type};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::NonZeroU32,
};

/// Whether this address is one that tells Tailscale's interface.
pub fn is_tailscale(own: &if_addrs::Interface) -> bool {
    tells_tailscale(&own.name, own.ip())
}

/// The same for an address of the interface with this name. The address has to be in the IPv6 range that Tailscale chose for
/// itself: another VPN can have IPv4 addresses like Tailscale's. This proves
/// neither who made the interface nor which tailnet it leads to.
fn tells_tailscale(name: &str, own: IpAddr) -> bool {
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

/// Tells whether an interface has a default route.
pub fn default_routes() -> io::Result<impl Fn(&if_addrs::Interface) -> bool> {
    Ok(|own: &if_addrs::Interface| leads_out(own).is_ok())
}

/// Fails when nothing leads through this interface to an address elsewhere. That one
/// belongs to nobody, and connecting a UDP socket sends nothing.
fn leads_out(own: &if_addrs::Interface) -> io::Result<()> {
    let elsewhere = SocketAddr::from((Ipv4Addr::new(192, 0, 2, 1), 9));
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    socket.bind_device_by_index_v4(own.index.and_then(NonZeroU32::new))?;
    socket.connect(&elsewhere.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use if_addrs::get_if_addrs;

    #[test]
    fn only_the_interface_of_tailscale_counts() {
        let tailscales = |name, own: &str| tells_tailscale(name, own.parse().unwrap());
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
        let mut addresses = get_if_addrs().unwrap().into_iter();
        let number = addresses.find(|own| own.name == name).unwrap().index;
        let number = number.unwrap();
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
