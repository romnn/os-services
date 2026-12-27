//! Who may connect. The connection itself asks for no password: the user's
//! tailnet authenticates every computer on it and encrypts what they send.
//! So the service listens only at the computer's address in it. An address
//! proves nothing: Linux takes packets for it on every interface, and a
//! computer on the local network can send from any address. What keeps those
//! out is with each system (`linux`, `macos`, `windows`).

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

use if_addrs::get_if_addrs;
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
    /// Tailscale's interface. None for a loopback address, which is always
    /// there.
    interface: Option<Interface>,
}

#[derive(Debug, PartialEq)]
struct Interface {
    name: String,
    /// Another one when Tailscale starts again and makes a new interface.
    number: u32,
}

impl Place {
    /// Whether a connection from `peer` that arrived here is taken.
    pub fn takes(&self, peer: IpAddr) -> io::Result<bool> {
        // Elsewhere the socket itself keeps to the interface.
        #[cfg(windows)]
        if let Some(interface) = &self.interface {
            if !platform::leads_through(interface, peer)? {
                return Ok(false);
            }
        }
        Ok(may_connect(peer, self.ip))
    }
}

/// The place at `ip`, or else at this computer's address in its tailnet.
pub fn place(ip: Option<IpAddr>) -> io::Result<Place> {
    if let Some(ip) = ip.filter(IpAddr::is_loopback) {
        let interface = None;
        return Ok(Place { ip, interface });
    }
    let waiting = || io::Error::other("waiting for Tailscale");
    // The system's list has an entry for each address of an interface.
    let addresses = get_if_addrs()?;
    let tailscale = addresses.iter().find(|own| platform::is_tailscale(own));
    let name = &tailscale.ok_or_else(waiting)?.name;
    let own = addresses
        .iter()
        .filter(|own| own.name == *name && in_tailnet(own.ip()))
        .filter(|own| ip.is_none_or(|ip| ip == own.ip()))
        // People know the IPv4 address.
        .min_by_key(|own| own.ip().is_ipv6())
        .ok_or_else(waiting)?;
    let interface = Interface {
        name: name.clone(),
        number: own.index.ok_or_else(waiting)?,
    };
    Ok(Place {
        ip: own.ip(),
        interface: Some(interface),
    })
}

/// Binds a socket for the tailnet, or, at a loopback address, for this computer.
pub fn bind(place: &Place, port: u16, kind: Type) -> io::Result<Socket> {
    let address = SocketAddr::new(place.ip, port);
    let socket = Socket::new(Domain::for_address(address), kind, None)?;
    #[cfg(unix)]
    if let Some(interface) = &place.interface {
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

/// Whether a connection from `peer` to `local` is taken. Another user of
/// this computer reaches its tailnet address too, and comes from that same
/// address, so that is refused.
fn may_connect(peer: IpAddr, local: IpAddr) -> bool {
    if local.is_loopback() {
        return peer.is_loopback();
    }
    in_tailnet(peer) && peer.to_canonical() != local.to_canonical()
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
            assert_eq!(place(Some(ip(there))).unwrap().ip, ip(there));
        }
        // An address that no tailnet gives to this computer.
        assert!(place(Some(ip("100.127.255.254"))).is_err());
    }

    #[test]
    fn takes_only_other_computers_of_the_tailnet() {
        let local = ip("100.64.0.1");
        assert!(may_connect(ip("100.64.0.2"), local));
        assert!(may_connect(ip("::ffff:100.64.0.2"), local));
        // Other users of this computer, and computers outside the tailnet.
        assert!(!may_connect(local, local));
        assert!(!may_connect(ip("192.168.1.2"), local));
        assert!(!may_connect(ip("127.0.0.1"), local));
        // Trying it on one computer.
        assert!(may_connect(ip("127.0.0.1"), ip("127.0.0.1")));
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
