//! Tailscale's interface on Linux.

use super::Interface;
use socket2::Socket;
use std::{fs, io, net::IpAddr};

/// Whether this address is one of Tailscale's interface.
pub fn is_tailscale(own: &if_addrs::Interface) -> bool {
    own.name == "tailscale0"
}

/// Makes the socket take only what arrives on this interface.
pub fn keep_to(socket: &Socket, interface: &Interface, _ip: IpAddr) -> io::Result<()> {
    socket.bind_device(Some(interface.name.as_bytes()))
}

/// Tells whether an interface has a default route. The main table has those of the
/// networks, whatever a VPN sets in a table of its own.
pub fn default_routes() -> io::Result<impl Fn(&if_addrs::Interface) -> bool> {
    let table = fs::read_to_string("/proc/net/route")?;
    Ok(move |own: &if_addrs::Interface| has_default_route(&table, &own.name))
}

/// A line has the interface, the destination and, as the eighth field, its mask.
fn has_default_route(table: &str, interface: &str) -> bool {
    table.lines().any(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        fields.first() == Some(&interface)
            && fields.get(1) == Some(&"00000000")
            && fields.get(7) == Some(&"00000000")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_interfaces_with_a_router() {
        let table = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t0104A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
wlan0\t00000000\t0104A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
eth0\t0004A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0
tun0\t00000000\t0100080A\t0003\t0\t0\t0\t00000080\t0\t0\t0
docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
";
        for (interface, has_one) in [
            ("eth0", true),
            ("wlan0", true),
            // Half of the internet, as some VPNs have it.
            ("tun0", false),
            ("docker0", false),
            ("eth", false),
        ] {
            assert_eq!(has_default_route(table, interface), has_one, "{interface}");
        }
    }
}
