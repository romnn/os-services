//! The way of a picture from the encoder to the network, as the service sends
//! it (`peer` and `drain` in `src/direct/viewer.rs`), to a viewer in this
//! program.
//!
//! The clock of the two is moved by hand, so that nobody waits for the next
//! packet that the bandwidth allows: what remains is the work.

use std::{
    error::Error,
    net::{SocketAddr, UdpSocket},
    sync::Arc,
    time::{Duration, Instant},
};

use str0m::{
    bwe::Bitrate,
    change::SdpAnswer,
    crypto::{dtls::SrtpProfile, CryptoProvider},
    media::{Direction, Frequency, MediaKind, MediaTime, Mid, Pt},
    net::{Protocol, Receive, Transmit},
    Candidate, Input, Output, Rtc,
};

const FRAME: Duration = Duration::from_micros(16_667);

pub struct Session {
    service: Rtc,
    viewer: Rtc,
    /// The clock of the two, which nobody waits for.
    now: Instant,
    started: Instant,
    track: Mid,
    format: Pt,
    socket: UdpSocket,
    /// Nobody reads here, so the system drops what comes.
    sink: UdpSocket,
    /// The largest number of bytes of a picture that a packet had.
    payload: usize,
}

/// What it took to send a picture.
pub struct Sent {
    pub took: Duration,
    pub processor: Duration,
    /// The time from each packet to the next.
    pub gaps: Vec<Duration>,
    pub bytes: usize,
}

const SERVICE: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 1);
const VIEWER: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 2);

impl Session {
    pub fn connect(provider: Arc<CryptoProvider>) -> Result<Self, Box<dyn Error>> {
        let now = Instant::now();
        let mut service = Rtc::builder()
            .set_crypto_provider(provider)
            .set_ice_lite(true)
            .set_srtp_profiles(&[SrtpProfile::AEAD_AES_128_GCM])
            .clear_codecs()
            .enable_h265(true)
            .set_rtcp_report_interval_video(Duration::from_millis(250))
            .enable_bwe(Some(Bitrate::mbps(10)))
            .set_bwe_smoothing(false)
            .build(now);
        let mut viewer = Rtc::builder()
            .set_crypto_provider(Arc::new(str0m_aws_lc_rs::default_provider()))
            .clear_codecs()
            .enable_h265(true)
            .build(now);
        service.add_local_candidate(Candidate::host(SERVICE, "udp")?);
        viewer.add_local_candidate(Candidate::host(VIEWER, "udp")?);

        let mut wanted = viewer.sdp_api();
        let track = wanted.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, pending) = wanted.apply().ok_or("the viewer wants a picture")?;
        let answer = service.sdp_api().accept_offer(offer)?;
        let answer = SdpAnswer::from_sdp_string(&answer.to_sdp_string())?;
        viewer.sdp_api().accept_answer(pending, answer)?;

        let mut session = Self {
            service,
            viewer,
            now,
            started: now,
            track,
            format: Pt::from(0),
            socket: UdpSocket::bind("127.0.0.1:0")?,
            sink: UdpSocket::bind("127.0.0.1:0")?,
            payload: 0,
        };
        while !(session.service.is_connected() && session.viewer.is_connected()) {
            session.talk(Duration::from_millis(10), Vec::new())?;
            if session.now > session.started + Duration::from_secs(10) {
                return Err("the two did not connect".into());
            }
        }
        // As the service does.
        session
            .service
            .bwe()
            .set_bitrate(Bitrate::ZERO, Bitrate::mbps(150));
        let writer = session.service.writer(track).ok_or("no track")?;
        let format = writer.payload_params().next().ok_or("no format")?;
        session.format = format.pt();
        Ok(session)
    }

    /// The largest number of bytes of a picture that a packet had.
    pub fn payload(&self) -> usize {
        self.payload
    }

    /// Sends a picture of this size, and lets the viewer answer afterwards.
    pub fn picture(&mut self, bytes: usize) -> Result<Sent, Box<dyn Error>> {
        let mut data = vec![0x55; bytes];
        data[..6].copy_from_slice(&[0, 0, 0, 1, 0x02, 0x01]);
        let time = MediaTime::from(self.now - self.started).rebase(Frequency::NINETY_KHZ);
        let sink = self.sink.local_addr()?;
        let mut packets = Vec::with_capacity(bytes / 1_000 + 100);
        let mut gaps = Vec::with_capacity(packets.capacity());
        // One header of a fragment stands for the two bytes of the picture's own.
        let mut left = bytes as isize - 6;

        let processor = crate::processor::Stopwatch::start();
        let started = Instant::now();
        let writer = self.service.writer(self.track).ok_or("no track")?;
        writer.write(self.format, self.now, time, data)?;
        let mut last = started;
        while left > 0 {
            match self.service.poll_output()? {
                Output::Timeout(due) => {
                    self.now = self.now.max(due);
                    self.service.handle_input(Input::Timeout(self.now))?;
                }
                Output::Transmit(packet) => {
                    // As the service, which leaves a loss to the viewer.
                    let _ = self.socket.send_to(&packet.contents, sink);
                    let sent = Instant::now();
                    gaps.push(sent - last);
                    last = sent;
                    left -= self.picture_bytes(&packet) as isize;
                    packets.push(packet);
                }
                Output::Event(_) => {}
            }
        }
        let sent = Sent {
            took: started.elapsed(),
            processor: processor.elapsed(),
            gaps,
            bytes,
        };
        self.talk(FRAME, packets)?;
        Ok(sent)
    }

    /// The bytes of the picture in this packet.
    fn picture_bytes(&mut self, packet: &Transmit) -> usize {
        let [first, second, ..] = packet.contents[..] else {
            return 0;
        };
        if first >> 6 != 2 || second & 0x7f != *self.format {
            return 0;
        }
        // The fixed header, the extensions, the two headers of a fragment of
        // H.265 and the tag.
        let words = u16::from_be_bytes([packet.contents[14], packet.contents[15]]);
        let around = 12 + 4 + usize::from(words) * 4 + 3 + 16;
        let bytes = packet.contents.len() - around;
        self.payload = self.payload.max(bytes + 3);
        bytes
    }

    /// Gives these packets to the viewer, and both of them this long to answer
    /// each other.
    fn talk(&mut self, time: Duration, packets: Vec<Transmit>) -> Result<(), Box<dyn Error>> {
        for packet in &packets {
            receive(&mut self.viewer, self.now, SERVICE, VIEWER, packet)?;
            while !matches!(self.viewer.poll_output()?, Output::Timeout(_)) {}
        }
        let end = self.now + time;
        loop {
            let mut due = end;
            for to_viewer in [true, false] {
                let (from, to, source, destination) = if to_viewer {
                    (&mut self.service, &mut self.viewer, SERVICE, VIEWER)
                } else {
                    (&mut self.viewer, &mut self.service, VIEWER, SERVICE)
                };
                loop {
                    match from.poll_output()? {
                        Output::Timeout(at) => break due = due.min(at),
                        Output::Transmit(packet) => {
                            receive(to, self.now, source, destination, &packet)?;
                        }
                        Output::Event(_) => {}
                    }
                }
            }
            if self.now >= end {
                return Ok(());
            }
            self.now = due.max(self.now + Duration::from_millis(1)).min(end);
            for peer in [&mut self.service, &mut self.viewer] {
                peer.handle_input(Input::Timeout(self.now))?;
            }
        }
    }
}

fn receive(
    peer: &mut Rtc,
    now: Instant,
    source: SocketAddr,
    destination: SocketAddr,
    packet: &Transmit,
) -> Result<(), Box<dyn Error>> {
    let packet = Receive::new(Protocol::Udp, source, destination, &packet.contents)?;
    peer.handle_input(Input::Receive(now, packet))?;
    Ok(())
}
