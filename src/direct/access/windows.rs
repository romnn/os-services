//! Tailscale's interface on Windows.

use super::Interface;
use socket2::{SockAddr, Socket, Type};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    os::windows::io::AsRawSocket as _,
    ptr, slice,
};
use windows::Win32::{
    NetworkManagement::IpHelper::{
        FreeMibTable, GetBestInterfaceEx, GetIpForwardTable2, MIB_IPFORWARD_ROW2,
    },
    Networking::WinSock::{WSAIoctl, AF_INET, SIO_UDP_CONNRESET, SOCKET},
};

/// The ID that Tailscale gives its interface on every computer. Only an
/// administrator can make one with it.
const ADAPTER: &str = "{37217669-42da-4657-a55b-0d995d328250}";

/// Whether this address is one of Tailscale's interface.
pub fn is_tailscale(own: &if_addrs::Interface) -> bool {
    own.adapter_name.eq_ignore_ascii_case(ADAPTER)
}

/// Whether what goes to `peer` leaves through this interface.
///
/// Windows has no option that keeps a socket with an address to an interface. By
/// default it drops what arrives for that address on another one, but not where it
/// forwards for other computers. A caller with a forged address of the tailnet gets
/// an answer only when Windows sends that past Tailscale, so a caller is taken only
/// if the way back leads through it. One that forges the address of a real computer
/// never completes the handshake, because the answer goes to that computer.
pub fn leads_through(interface: &Interface, peer: IpAddr) -> io::Result<bool> {
    let (peer, mut number) = (SockAddr::from(SocketAddr::new(peer, 0)), 0);
    // SAFETY: both live until the call returns.
    let status = unsafe { GetBestInterfaceEx(peer.as_ptr().cast(), &mut number) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status.cast_signed()));
    }
    Ok(number == interface.number)
}

/// Tells whether an interface has a default route.
pub fn default_routes() -> io::Result<impl Fn(&if_addrs::Interface) -> bool> {
    let mut table = ptr::null_mut();
    // SAFETY: the pointer lives until the call returns.
    let status = unsafe { GetIpForwardTable2(AF_INET, &mut table) };
    if status.is_err() {
        return Err(io::Error::from_raw_os_error(status.0.cast_signed()));
    }
    // SAFETY: after a success, the table has that many rows, and nothing else
    // changes it until it is freed.
    let rows = unsafe {
        let first = (&raw const (*table).Table).cast::<MIB_IPFORWARD_ROW2>();
        slice::from_raw_parts(first, (*table).NumEntries as usize)
    };
    let defaults = rows
        .iter()
        .filter(|route| route.DestinationPrefix.PrefixLength == 0);
    let interfaces: Vec<u32> = defaults.map(|route| route.InterfaceIndex).collect();
    // SAFETY: the table is from the call above, and nothing uses it any more.
    unsafe { FreeMibTable(table.cast()) };
    Ok(move |own: &if_addrs::Interface| {
        own.index.is_some_and(|number| interfaces.contains(&number))
    })
}

/// Keeps the port for this socket. Windows lets another program listen at a port
/// that is in use, unless the first one forbids it.
pub fn claim_port(socket: &Socket, kind: Type) -> io::Result<()> {
    socket.set_exclusive_address(true)?;
    if kind == Type::DGRAM {
        ignore_lost_peers(socket)?;
    }
    Ok(())
}

/// Turns off that a receive fails because an earlier packet reached no program,
/// as those for a viewer that just left.
fn ignore_lost_peers(socket: &Socket) -> io::Result<()> {
    let (fail, mut returned) = (0_u32, 0);
    // SAFETY: the socket is open. The input is a BOOL that lives until the call
    // returns, and there is no output.
    let status = unsafe {
        WSAIoctl(
            SOCKET(socket.as_raw_socket() as usize),
            SIO_UDP_CONNRESET,
            Some((&raw const fail).cast()),
            size_of_val(&fail) as u32,
            None,
            0,
            &mut returned,
            None,
            None,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::access::{bind, look_at};
    use if_addrs::get_if_addrs;
    use std::{net::UdpSocket, time::Duration};

    #[test]
    fn a_peer_is_behind_one_interface() {
        let addresses = get_if_addrs().unwrap();
        for peer in ["127.0.0.1", "::1"] {
            let peer: IpAddr = peer.parse().unwrap();
            let own = addresses.iter().find(|own| own.ip() == peer).unwrap();
            for interface in &addresses {
                let (name, number) = (interface.name.clone(), interface.index.unwrap());
                let leads = leads_through(&Interface { name, number }, peer).unwrap();
                assert_eq!(leads, interface.index == own.index, "{}", interface.name);
            }
        }
    }

    #[test]
    fn nobody_else_gets_the_port() {
        let here = look_at("127.0.0.1".parse().unwrap())
            .unwrap()
            .places
            .remove(0);
        for kind in [Type::STREAM, Type::DGRAM] {
            let first = bind(&here, 0, kind).unwrap();
            let address = first.local_addr().unwrap();
            let second = Socket::new(address.domain(), kind, None).unwrap();
            second.set_reuse_address(true).unwrap();
            assert!(second.bind(&address).is_err());
        }
    }

    #[test]
    fn a_peer_that_left_does_not_end_the_receiving() {
        let here = look_at("127.0.0.1".parse().unwrap())
            .unwrap()
            .places
            .remove(0);
        let socket = UdpSocket::from(bind(&here, 0, Type::DGRAM).unwrap());
        let patience = Some(Duration::from_secs(5));
        socket.set_read_timeout(patience).unwrap();
        let (own, peer) = (
            socket.local_addr().unwrap(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
        );
        let left = peer.local_addr().unwrap();
        drop(peer);
        socket.send_to(b"nobody", left).unwrap();
        socket.send_to(b"text", own).unwrap();
        assert_eq!(socket.recv(&mut [0; 8]).unwrap(), 4);
    }
}
