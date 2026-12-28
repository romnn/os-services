//! Tailscale's interface on a Mac. The App Store's version, the standalone one
//! and `tailscaled` each have a `utun` interface, with a number that macOS gives
//! it. With userspace networking there is none, and the service waits for one.

use super::{in_tailnet, Interface};
use core_foundation::{
    array::CFArray,
    base::{CFType, TCFType as _},
    dictionary::CFDictionary,
    string::CFString,
};
use socket2::Socket;
use std::{ffi::c_void, io, net::IpAddr, num::NonZeroU32, ptr};
use system_configuration::{
    dynamic_store::SCDynamicStoreBuilder, sys::dynamic_store::SCDynamicStoreCopyMultiple,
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

/// Tells whether an interface leads to a router: whether macOS has one configured for
/// its network, by the user or by DHCP. That is no decision about the routes, which a
/// VPN can change. The routes do not tell, as macOS also makes a default one for the
/// networks of virtual machines, which leads nowhere.
pub fn default_routes() -> io::Result<impl Fn(&if_addrs::Interface) -> bool> {
    let unknown = || io::Error::other("macOS does not say which networks have a router");
    let interfaces = with_a_router().ok_or_else(unknown)?;
    Ok(move |own: &if_addrs::Interface| interfaces.contains(&own.name))
}

/// The names of the interfaces of all networks that have a router, from one look at
/// all of them. None if it failed.
fn with_a_router() -> Option<Vec<String>> {
    let store = SCDynamicStoreBuilder::<()>::new("ipkvm-os-services").build()?;
    let networks = CFString::from_static_string("State:/Network/Service/[^/]+/IPv4");
    let networks = CFArray::from_CFTypes(&[networks]);
    // SAFETY: the store and the patterns live until the call returns, which takes
    // patterns without keys.
    let found = unsafe {
        let (store, patterns) = (store.as_concrete_TypeRef(), networks.as_concrete_TypeRef());
        SCDynamicStoreCopyMultiple(store, ptr::null(), patterns)
    };
    if found.is_null() {
        return None;
    }
    // SAFETY: it is a dictionary, and the call has left it to its caller.
    let found: CFDictionary = unsafe { CFDictionary::wrap_under_create_rule(found) };
    let (_keys, networks) = found.get_keys_and_values();
    let interface = |network: &*const c_void| {
        // SAFETY: the values are objects of Core Foundation, which `found` holds.
        let network = unsafe { CFType::wrap_under_get_rule(*network) };
        let network = network.downcast::<CFDictionary>()?;
        text(&network, "Router")?;
        text(&network, "InterfaceName")
    };
    Some(networks.iter().filter_map(interface).collect())
}

fn text(dictionary: &CFDictionary, name: &'static str) -> Option<String> {
    let name = CFString::from_static_string(name);
    let value = dictionary.find(name.as_CFTypeRef())?;
    // SAFETY: the values of a property list are objects of Core Foundation, and the
    // dictionary holds this one until the wrapper does too.
    let value = unsafe { CFType::wrap_under_get_rule(*value) };
    Some(value.downcast::<CFString>()?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use if_addrs::get_if_addrs;
    use socket2::{Domain, Type};
    use std::net::SocketAddr;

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
