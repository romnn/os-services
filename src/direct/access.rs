//! Who may connect. The connection itself asks for no password: the user's
//! tailnet authenticates every computer on it and encrypts what they send.
//! So the service takes only what comes through Tailscale's own interface.
//! An address proves nothing: Linux takes packets for the tailnet address on
//! every interface, and a computer on the local network can send from any
//! address.

use nix::{ifaddrs::getifaddrs, net::if_::if_nametoindex};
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

/// The interface Tailscale brings the tailnet's packets in on.
const INTERFACE: &str = "tailscale0";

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

/// This computer's address in its tailnet, if it is in one now.
pub fn own_address() -> io::Result<Option<IpAddr>> {
    let mut addresses: Vec<IpAddr> = getifaddrs()?
        .filter(|interface| interface.interface_name == INTERFACE)
        .filter_map(|interface| {
            let address = interface.address?;
            let v4 = address.as_sockaddr_in().map(|address| address.ip().into());
            v4.or_else(|| Some(address.as_sockaddr_in6()?.ip().into()))
        })
        .filter(|ip| in_tailnet(*ip))
        .collect();
    // The one that people know comes first.
    addresses.sort_by_key(IpAddr::is_ipv6);
    Ok(addresses.first().copied())
}

/// The number of the interface that a socket bound to `ip` uses. None while
/// Tailscale has none, and for a loopback address, which needs none.
pub fn interface(ip: IpAddr) -> Option<u32> {
    let bound = !ip.is_loopback();
    bound.then(|| if_nametoindex(INTERFACE).ok()).flatten()
}

/// Binds a socket that takes packets from the tailnet only, or, at a loopback
/// address, from this computer only.
pub fn bind(address: SocketAddr, kind: Type) -> io::Result<Socket> {
    let socket = Socket::new(Domain::for_address(address), kind, None)?;
    if !address.ip().is_loopback() {
        socket
            .bind_device(Some(INTERFACE.as_bytes()))
            .map_err(|error| {
                io::Error::other(format!("cannot use {INTERFACE} of Tailscale: {error}"))
            })?;
    }
    // A service that starts again gets its port back at once.
    socket.set_reuse_address(kind == Type::STREAM)?;
    socket.bind(&address.into())?;
    Ok(socket)
}

/// Whether a connection from `peer` to `local` is taken. Another user of
/// this computer reaches its tailnet address too, and comes from that same
/// address, so that is refused.
pub fn may_connect(peer: IpAddr, local: IpAddr) -> bool {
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
