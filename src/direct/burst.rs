//! The packets of a picture that the pacer releases together can go to Linux
//! in one call, even through a tunnel. Linux splits them at the packet size
//! given in UDP_SEGMENT.

use mio::net::UdpSocket;
use str0m::{net::Transmit, PacerReason, Reason, Rtc};

/// The limits for UDP_SEGMENT and for the payload of one IPv4 datagram.
const MOST: usize = 64;
const MOST_BYTES: usize = 65_507;

/// One viewer's packets, in the order str0m gave them out.
#[derive(Default)]
pub struct Burst {
    packets: Vec<Transmit>,
    refused: bool,
}

impl Burst {
    pub fn waits_for_more(&self, rtc: &Rtc) -> bool {
        !self.packets.is_empty()
            && rtc.last_timeout_reason() == Reason::Pacer(PacerReason::Immediate)
    }

    pub fn add(&mut self, packet: Transmit, udp: &UdpSocket) {
        if !self.takes(&packet) {
            self.send(udp);
        }
        if self.refused {
            send_one(&packet, udp);
            return;
        }
        let size = packet.contents.len();
        self.packets.push(packet);
        if self.packets.len() == MOST || size < self.packets[0].contents.len() {
            self.send(udp);
        }
    }

    /// Only the last packet can be shorter than the first.
    fn takes(&self, packet: &Transmit) -> bool {
        let Some(first) = self.packets.first() else {
            return true;
        };
        let size = first.contents.len();
        let next = packet.contents.len();
        packet.destination == first.destination
            && (1..=size).contains(&next)
            && self.packets.len() * size + next <= MOST_BYTES
    }

    pub fn send(&mut self, udp: &UdpSocket) {
        if self.packets.len() > 1 {
            if send_together(&self.packets, udp).is_ok() {
                self.packets.clear();
                return;
            }
            // This path cannot send a burst. Send this one and all that
            // follow on the connection one packet at a time.
            self.refused = true;
        }
        for packet in self.packets.drain(..) {
            send_one(&packet, udp);
        }
    }
}

fn send_one(packet: &Transmit, udp: &UdpSocket) {
    // A packet the system does not take is lost like one the network drops,
    // and is asked for again.
    let _ = udp.send_to(&packet.contents, packet.destination);
}

/// Sends packets that `Burst::takes` allows, all of them or none.
fn send_together(packets: &[Transmit], udp: &UdpSocket) -> nix::Result<usize> {
    use nix::sys::socket::{sendmsg, ControlMessage, MsgFlags, SockaddrStorage};
    use std::{io::IoSlice, os::fd::AsRawFd};

    let contents: Vec<_> = packets.iter().map(|p| IoSlice::new(&p.contents)).collect();
    let size = contents[0].len() as u16;
    let to = SockaddrStorage::from(packets[0].destination);
    let cut = [ControlMessage::UdpGsoSegments(&size)];
    sendmsg(
        udp.as_raw_fd(),
        &contents,
        &cut,
        MsgFlags::empty(),
        Some(&to),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::socket::{setsockopt, sockopt::UdpGroSegment};
    use std::{net, os::fd::AsRawFd, time::Duration};
    use str0m::net::Protocol;

    fn sockets() -> (UdpSocket, net::UdpSocket) {
        let local = (net::Ipv4Addr::LOCALHOST, 0);
        let udp = UdpSocket::bind(local.into()).unwrap();
        let viewer = net::UdpSocket::bind(local).unwrap();
        viewer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        (udp, viewer)
    }

    /// Give each packet different bytes so that the order counts too.
    fn packets(sizes: &[usize]) -> Vec<Vec<u8>> {
        (0..)
            .zip(sizes)
            .map(|(number, &size)| vec![number; size])
            .collect()
    }

    fn add(burst: &mut Burst, udp: &UdpSocket, viewer: &net::UdpSocket, packets: &[Vec<u8>]) {
        for bytes in packets {
            let packet = Transmit {
                proto: Protocol::Udp,
                source: udp.local_addr().unwrap(),
                destination: viewer.local_addr().unwrap(),
                contents: bytes.clone().into(),
            };
            burst.add(packet, udp);
        }
    }

    fn read(viewer: &net::UdpSocket) -> Vec<u8> {
        let mut buffer = vec![0; MOST_BYTES];
        let size = viewer.recv(&mut buffer).unwrap();
        buffer.truncate(size);
        buffer
    }

    #[test]
    fn packets_arrive_in_order_at_their_destinations() {
        let (udp, viewer) = sockets();
        let (_, other) = sockets();
        let mut burst = Burst::default();
        let sent = packets(&[90, 1_166, 1_166, 1_166, 300, 300, 1_166, 1_200, 40, 1_166]);
        add(&mut burst, &udp, &viewer, &sent);
        // The size still fits, but these packets go to another port.
        let next = packets(&[1_166, 1_166, 700]);
        add(&mut burst, &udp, &other, &next);
        burst.send(&udp);
        for packet in sent {
            assert_eq!(read(&viewer), packet);
        }
        for packet in next {
            assert_eq!(read(&other), packet);
        }
    }

    /// On loopback a reader with UDP_GRO gets the whole call in one read.
    #[test]
    fn a_picture_leaves_in_one_call() {
        let (udp, viewer) = sockets();
        setsockopt(&viewer, UdpGroSegment, &true).unwrap();
        let mut burst = Burst::default();
        let mut sizes = [1_166; 54];
        sizes[53] = 700;
        let sent = packets(&sizes);
        add(&mut burst, &udp, &viewer, &sent);
        burst.send(&udp);
        assert_eq!(read(&viewer), sent.concat());
    }

    fn skip_checksums(udp: &UdpSocket, skip: libc::c_int) {
        // SAFETY: SO_NO_CHECK takes an int, which lives until the call returns.
        let result = unsafe {
            libc::setsockopt(
                udp.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NO_CHECK,
                (&raw const skip).cast(),
                size_of_val(&skip) as libc::socklen_t,
            )
        };
        assert_eq!(result, 0);
    }

    #[test]
    fn after_a_refusal_packets_leave_one_by_one() {
        let (udp, viewer) = sockets();
        let mut burst = Burst::default();
        let sent = packets(&[1_166, 1_166, 1_166, 700]);

        // Linux refuses UDP_SEGMENT without checksums.
        skip_checksums(&udp, 1);
        add(&mut burst, &udp, &viewer, &sent);
        burst.send(&udp);
        for packet in &sent {
            assert_eq!(&read(&viewer), packet);
        }

        // Even when the system would take them together again, each packet
        // leaves at once, without waiting for the end of the burst.
        skip_checksums(&udp, 0);
        for packet in sent {
            add(&mut burst, &udp, &viewer, std::slice::from_ref(&packet));
            assert_eq!(read(&viewer), packet);
        }
    }
}
