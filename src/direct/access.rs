//! From where one can connect at all. Whom the service lets in is a question of
//! keys (`pairing`), and this comes before it: the service listens at the computer's
//! address in the user's tailnet, and in its local network if the user wants that.
//!
//! An address proves nothing. Linux takes packets for it on every interface, and a
//! computer on the local network can send from any address. What keeps those out of
//! the tailnet's address is with each system (`linux`, `macos`, `windows`). In the
//! local network, the address of a caller only keeps the number of those small that
//! get to show a key.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

use if_addrs::{get_if_addrs, IfAddr, Ifv4Addr};
use socket2::{Domain, Socket, Type};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};
use tungstenite::{
    handshake::server::{ErrorResponse, Request, Response},
    http::{header::ORIGIN, StatusCode},
};

/// The path a viewer opens, which is a JetKVM's.
const PATH: &str = "/webrtc/signaling/client";

/// The addresses Tailscale gives to the computers of a tailnet:
/// 100.64.0.0/10 and fd7a:115c:a1e0::/48.
fn in_tailnet(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.to_bits() >> 22 == Ipv4Addr::new(100, 64, 0, 0).to_bits() >> 22,
        IpAddr::V6(ip) => {
            let prefix = Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0);
            ip.to_bits() >> 80 == prefix.to_bits() >> 80
        }
    }
}

/// Whether the service may listen on this address: one of the tailnet, or a
/// loopback address to try it on one computer.
pub fn may_listen_on(ip: IpAddr) -> bool {
    in_tailnet(ip) || ip.is_loopback()
}

/// Where the service can listen now.
#[derive(Debug, PartialEq)]
pub struct Place {
    pub ip: IpAddr,
    network: Network,
}

/// Who can come to a place.
#[derive(Debug, PartialEq)]
enum Network {
    /// This computer alone, to try the service there.
    Loopback,
    /// The user's tailnet, through this interface.
    Tailnet(Interface),
    /// The computers whose addresses have as many first bits in common with the
    /// place. A socket is not kept to an interface there: with cable and Wi-Fi in one
    /// network, Linux takes packets for the address of one on the other.
    Local { prefix: u8 },
}

/// Tailscale's interface.
#[derive(Debug, PartialEq)]
struct Interface {
    name: String,
    /// Another one when Tailscale starts again and makes a new interface.
    number: u32,
}

impl Place {
    /// Whether a connection from `peer` that arrived here is taken. Other users of
    /// this computer reach its addresses too, and come from one of them.
    pub fn takes(&self, peer: IpAddr) -> io::Result<bool> {
        let peer = peer.to_canonical();
        let is_from_there = match &self.network {
            Network::Loopback => return Ok(peer.is_loopback()),
            Network::Tailnet(_interface) => {
                // Elsewhere the socket itself keeps to the interface.
                #[cfg(windows)]
                if !platform::leads_through(_interface, peer)? {
                    return Ok(false);
                }
                in_tailnet(peer)
            }
            Network::Local { prefix } => in_one_subnet(self.ip, peer, *prefix),
        };
        Ok(is_from_there && get_if_addrs()?.iter().all(|own| own.ip() != peer))
    }
}

fn in_one_subnet(own: IpAddr, peer: IpAddr, prefix: u8) -> bool {
    let (IpAddr::V4(own), IpAddr::V4(peer)) = (own, peer) else {
        return false;
    };
    // Places have a prefix of 1 to 32 bits.
    let differ = own.to_bits() ^ peer.to_bits();
    differ.leading_zeros() >= u32::from(prefix)
}

/// The place at this one address, which [`may_listen_on`] allows.
pub fn place_at(ip: IpAddr) -> io::Result<Place> {
    if ip.is_loopback() {
        let network = Network::Loopback;
        return Ok(Place { ip, network });
    }
    in_the_tailnet(&get_if_addrs()?, |own| own == ip)
}

/// The place in the tailnet, and those in the `local_network` if the user wants
/// them. For what is not there, it says why. None of them depends on another one.
pub fn places(local_network: bool) -> Vec<io::Result<Place>> {
    let addresses = match get_if_addrs() {
        Ok(addresses) => addresses,
        Err(error) => return vec![Err(error)],
    };
    let tailnet = in_the_tailnet(&addresses, |_| true);
    if !local_network {
        return vec![tailnet];
    }
    let local = match platform::default_routes() {
        Ok(has_one) => in_local_networks(&addresses, has_one),
        Err(error) => vec![Err(error)],
    };
    in_both(tailnet, local)
}

/// Whoever connects from the local network may have no Tailscale, and it is no
/// fault then that it is missing.
fn in_both(tailnet: io::Result<Place>, local: Vec<io::Result<Place>>) -> Vec<io::Result<Place>> {
    let mut places = local;
    if tailnet.is_ok() || places.iter().all(Result::is_err) {
        places.push(tailnet);
    }
    places
}

fn in_the_tailnet(
    addresses: &[if_addrs::Interface],
    is_wanted: impl Fn(IpAddr) -> bool,
) -> io::Result<Place> {
    let waiting = || io::Error::other("waiting for Tailscale");
    // The system's list has an entry for each address of an interface.
    let tailscale = addresses.iter().find(|own| platform::is_tailscale(own));
    let name = &tailscale.ok_or_else(waiting)?.name;
    let own = addresses
        .iter()
        .filter(|own| own.name == *name && in_tailnet(own.ip()) && is_wanted(own.ip()))
        // People know the IPv4 address.
        .min_by_key(|own| own.ip().is_ipv6())
        .ok_or_else(waiting)?;
    let interface = Interface {
        name: name.clone(),
        number: own.index.ok_or_else(waiting)?,
    };
    Ok(Place {
        ip: own.ip(),
        network: Network::Tailnet(interface),
    })
}

/// The private IPv4 addresses of the interfaces that lead to a router. Those of
/// containers and virtual machines have no default route, and tunnels go from one
/// point to another.
fn in_local_networks(
    addresses: &[if_addrs::Interface],
    has_default_route: impl Fn(&if_addrs::Interface) -> bool,
) -> Vec<io::Result<Place>> {
    let places = addresses.iter().filter_map(|own| match own.addr {
        IfAddr::V4(Ifv4Addr { ip, prefixlen, .. })
            if ip.is_private()
                && (1..=32).contains(&prefixlen)
                && own.is_oper_up()
                && !own.is_p2p()
                && has_default_route(own) =>
        {
            Some(Ok(Place {
                ip: ip.into(),
                network: Network::Local { prefix: prefixlen },
            }))
        }
        _ => None,
    });
    let places: Vec<_> = places.collect();
    if places.is_empty() {
        return vec![Err(io::Error::other("waiting for the local network"))];
    }
    places
}

/// Binds a socket for the place.
pub fn bind(place: &Place, port: u16, kind: Type) -> io::Result<Socket> {
    let address = SocketAddr::new(place.ip, port);
    let socket = Socket::new(Domain::for_address(address), kind, None)?;
    #[cfg(unix)]
    if let Network::Tailnet(interface) = &place.network {
        platform::keep_to(&socket, interface, place.ip).map_err(|error| {
            let name = &interface.name;
            io::Error::other(format!("cannot use {name} of Tailscale: {error}"))
        })?;
    }
    // A service that starts again gets its port back at once.
    #[cfg(unix)]
    socket.set_reuse_address(kind == Type::STREAM)?;
    #[cfg(windows)]
    platform::claim_port(&socket, kind)?;
    socket.bind(&address.into())?;
    Ok(socket)
}

/// Refuses what is not a viewer. A web page can open a WebSocket to any
/// address its browser reaches, and the browser names the page in `Origin`,
/// which a viewer does not send.
pub fn check(request: &Request, response: Response) -> Result<Response, ErrorResponse> {
    let status = if request.uri().path() != PATH {
        StatusCode::NOT_FOUND
    } else if request.headers().contains_key(ORIGIN) {
        StatusCode::FORBIDDEN
    } else {
        return Ok(response);
    };
    let mut refusal = ErrorResponse::new(None);
    *refusal.status_mut() = status;
    Err(refusal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn listens_only_where_the_tailnet_protects_it() {
        for allowed in [
            "100.64.0.1",
            "100.127.255.254",
            "fd7a:115c:a1e0::1",
            "127.0.0.1",
            "::1",
        ] {
            assert!(may_listen_on(ip(allowed)), "{allowed}");
        }
        for refused in [
            "0.0.0.0",
            "::",
            "192.168.1.2",
            "100.63.0.1",
            "100.128.0.1",
            "fd7a::1",
        ] {
            assert!(!may_listen_on(ip(refused)), "{refused}");
        }
    }

    #[test]
    fn every_loopback_address_is_there() {
        for there in ["127.0.0.1", "127.0.0.2", "::1"] {
            assert_eq!(place_at(ip(there)).unwrap().ip, ip(there));
        }
        // An address that no tailnet gives to this computer.
        assert!(place_at(ip("100.127.255.254")).is_err());
    }

    fn at(address: &str, network: Network) -> Place {
        let ip = ip(address);
        Place { ip, network }
    }

    #[test]
    fn takes_only_other_computers_of_the_network() {
        let here = place_at(ip("127.0.0.1")).unwrap();
        assert!(here.takes(ip("127.0.0.1")).unwrap());
        assert!(!here.takes(ip("192.168.1.2")).unwrap());

        for (prefix, inside, outside) in [
            (
                23,
                ["192.168.4.1", "192.168.5.9"],
                ["192.168.6.1", "192.168.3.9"],
            ),
            (
                24,
                ["192.168.4.1", "192.168.4.9"],
                ["192.168.5.1", "192.168.3.9"],
            ),
            (
                25,
                ["192.168.4.1", "192.168.4.127"],
                ["192.168.4.128", "192.168.5.1"],
            ),
        ] {
            let place = at("192.168.4.20", Network::Local { prefix });
            for peer in inside {
                assert!(place.takes(ip(peer)).unwrap(), "{peer} in /{prefix}");
                let mapped = format!("::ffff:{peer}");
                assert!(place.takes(ip(&mapped)).unwrap(), "{mapped} in /{prefix}");
            }
            // The last ones are a container, the tailnet, and the internet.
            for peer in outside.into_iter().chain([
                "172.17.0.2",
                "100.64.0.2",
                "203.0.113.7",
                "fe80::1",
                "127.0.0.1",
            ]) {
                assert!(!place.takes(ip(peer)).unwrap(), "{peer} in /{prefix}");
            }
        }
    }

    #[test]
    fn takes_only_the_tailnet_at_its_address() {
        let interface = Interface {
            name: "tailscale0".into(),
            number: 1,
        };
        let place = at("100.64.0.1", Network::Tailnet(interface));
        for peer in ["192.168.1.2", "100.128.0.1", "203.0.113.7", "127.0.0.1"] {
            assert!(!place.takes(ip(peer)).unwrap(), "{peer}");
        }
        // Windows asks whether the way back leads through the interface, and this
        // one does not exist.
        #[cfg(not(windows))]
        for peer in ["100.64.0.2", "::ffff:100.64.0.2", "fd7a:115c:a1e0::2"] {
            assert!(place.takes(ip(peer)).unwrap(), "{peer}");
        }
    }

    /// Other users of this computer come from there.
    #[test]
    fn takes_none_of_the_addresses_of_this_computer() {
        for own in get_if_addrs().unwrap() {
            let IpAddr::V4(own) = own.ip() else { continue };
            // A place at another address, which has the whole range in common.
            let next = Ipv4Addr::from_bits(own.to_bits() ^ 1);
            let place = at(&next.to_string(), Network::Local { prefix: 1 });
            assert!(!place.takes(own.into()).unwrap(), "{own}");
        }
    }

    fn interface(name: &str, address: &str, prefixlen: u8) -> if_addrs::Interface {
        if_addrs::Interface {
            name: name.into(),
            addr: IfAddr::V4(Ifv4Addr {
                ip: address.parse().unwrap(),
                // Windows can give that of the computer alone.
                netmask: Ipv4Addr::BROADCAST,
                prefixlen,
                broadcast: None,
            }),
            index: Some(1),
            oper_status: if_addrs::IfOperStatus::Up,
            is_p2p: false,
            #[cfg(windows)]
            adapter_name: name.into(),
        }
    }

    #[test]
    fn the_local_network_is_where_the_router_is() {
        let mut tunnel = interface("vpn", "10.8.0.2", 24);
        tunnel.is_p2p = true;
        let mut unplugged = interface("dock", "192.168.7.20", 24);
        unplugged.oper_status = if_addrs::IfOperStatus::Down;
        let addresses = [
            interface("lo", "127.0.0.1", 8),
            interface("cable", "192.168.4.20", 24),
            interface("wifi", "192.168.4.21", 24),
            interface("other", "10.1.2.3", 8),
            interface("docker", "172.17.0.1", 16),
            interface("internet", "203.0.113.7", 24),
            interface("tailscale", "100.64.0.1", 32),
            interface("strange", "192.168.9.1", 0),
            tunnel,
            unplugged,
        ];
        let places = in_local_networks(&addresses, |own| own.name != "docker");
        let places: Vec<_> = places.into_iter().map(Result::unwrap).collect();
        let local = |address, prefix| at(address, Network::Local { prefix });
        assert_eq!(
            places,
            [
                local("192.168.4.20", 24),
                local("192.168.4.21", 24),
                local("10.1.2.3", 8)
            ]
        );
        let [Err(waiting)] = &in_local_networks(&addresses, |_| false)[..] else {
            panic!("a place without a router");
        };
        assert_eq!(waiting.to_string(), "waiting for the local network");
    }

    #[test]
    fn tailscale_is_not_missed_where_the_local_network_is() {
        let local = || Ok(at("192.168.4.20", Network::Local { prefix: 24 }));
        let tailnet = || place_at(ip("127.0.0.1"));
        let missing = || Err(io::Error::other("missing"));
        for (places, there, reasons) in [
            (in_both(missing(), vec![local()]), 1, 0),
            (in_both(tailnet(), vec![local()]), 2, 0),
            (in_both(tailnet(), vec![missing()]), 1, 1),
            (in_both(missing(), vec![missing()]), 0, 2),
        ] {
            assert_eq!(places.iter().flatten().count(), there, "{places:?}");
            assert_eq!(places.len() - there, reasons, "{places:?}");
        }
    }

    /// The system's own answer: a loopback interface leads to no router.
    #[test]
    fn a_loopback_interface_has_no_default_route() {
        let has_one = platform::default_routes().unwrap();
        for own in get_if_addrs().unwrap() {
            assert!(!own.is_loopback() || !has_one(&own), "{}", own.name);
        }
    }

    #[test]
    fn refuses_web_pages_and_other_paths() {
        let answer = |path: &str, origin: Option<&str>| {
            let mut request = Request::builder().uri(path);
            if let Some(origin) = origin {
                request = request.header(ORIGIN, origin);
            }
            check(&request.body(()).unwrap(), Response::new(()))
                .map_err(|refusal| refusal.status().as_u16())
                .map(|_| ())
        };
        assert_eq!(answer(PATH, None), Ok(()));
        assert_eq!(answer(PATH, Some("http://example.com")), Err(403));
        assert_eq!(answer("/", None), Err(404));
    }
}
