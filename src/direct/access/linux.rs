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
    let interfaces = with_a_default_route(&fs::read_to_string("/proc/net/route")?);
    Ok(move |own: &if_addrs::Interface| interfaces.contains(&own.name))
}

/// A line has the interface, the destination and, as the eighth field, its mask.
fn with_a_default_route(table: &str) -> Vec<String> {
    let interface = |line: &str| {
        let mut fields = line.split_whitespace();
        let (interface, destination) = (fields.next()?, fields.next()?);
        let is_default = destination == "00000000" && fields.nth(5)? == "00000000";
        is_default.then(|| interface.to_owned())
    };
    table.lines().filter_map(interface).collect()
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
        // `tun0` has half of the internet, as some VPNs do it.
        assert_eq!(with_a_default_route(table), ["eth0", "wlan0"]);
    }
}
