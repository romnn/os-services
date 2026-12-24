//! One viewer's connection, on the network thread: the WebSocket that sets
//! it up, the WebRTC peer and its packets. The thread never waits for the
//! encoder, so packets leave when they are due and answers are read at once.

use super::{
    signaling::{self, Signal},
    video::{Output, Video},
    Connection,
};
use crate::protocol::VideoCodec;
use mio::{net::UdpSocket, Events, Poll, Waker};
use serde_json::{json, Value};
use std::{
    error::Error,
    io,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
use str0m::{
    bwe::{Bitrate, BweKind},
    change::SdpOffer,
    channel::{ChannelData, ChannelId},
    crypto::dtls::SrtpProfile,
    format::{Codec, PayloadParams},
    media::{MediaKind, MediaTime, Mid},
    net::{Protocol, Receive},
    Candidate, Event, Input, Rtc,
};
use tungstenite::Message;

/// The bandwidth assumed until the first measurement.
const FIRST_ESTIMATE: Bitrate = Bitrate::mbps(10);
/// The share of the estimated bandwidth that the encoder gets. The rest
/// empties the queues on the way and carries what is sent again.
const ENCODER_SHARE: f64 = 0.7;
/// The encoder's bounds. More than the upper one leaves H.265's Main tier.
const LEAST_KBPS: f64 = 1_000.0;
const MOST_KBPS: f64 = 50_000.0;
/// No new picture while the ones before need longer than this to leave.
const MOST_QUEUED: Duration = Duration::from_millis(20);
/// The longest the thread waits before it looks for a shutdown.
const LONGEST_WAIT: Duration = Duration::from_millis(250);
/// How long a viewer has to read that another one takes its place.
const DISMISSAL: Duration = Duration::from_secs(1);
/// The largest datagram str0m sends or takes.
const DATAGRAM: usize = 2_000;
/// The answer to the viewer's HID handshake: its type and version.
const HID_HANDSHAKE: [u8; 2] = [1, 1];

pub struct Viewer<'a> {
    connection: Connection,
    udp: &'a UdpSocket,
    address: SocketAddr,
    waker: Arc<Waker>,
    rtc: Rtc,
    track: Option<Mid>,
    video: Option<Video>,
    bandwidth: Bitrate,
    /// The channel for the viewer's calls, once it is open.
    calls: Option<ChannelId>,
    size: Option<(usize, usize)>,
}

impl<'a> Viewer<'a> {
    pub fn new(
        connection: Connection,
        udp: &'a UdpSocket,
        waker: Arc<Waker>,
    ) -> Result<Self, Box<dyn Error>> {
        let address = udp.local_addr()?;
        let mut rtc = Rtc::builder()
            .set_ice_lite(true)
            // The cheapest to encrypt on a computer; a viewer asks first for
            // the cheapest on a KVM.
            .set_srtp_profiles(&[SrtpProfile::AEAD_AES_128_GCM])
            .clear_codecs()
            .enable_h265(true)
            .enable_h264(true)
            .enable_bwe(Some(FIRST_ESTIMATE))
            // The mean of three seconds is too old to follow a network that
            // got slower.
            .set_bwe_smoothing(false)
            .build(Instant::now());
        rtc.add_local_candidate(Candidate::host(address, "udp")?);
        let most = Bitrate::bps((MOST_KBPS * 1000.0 / ENCODER_SHARE) as u64);
        rtc.bwe().set_bitrate(Bitrate::ZERO, most);
        Ok(Self {
            connection,
            udp,
            address,
            waker,
            rtc,
            track: None,
            video: None,
            bandwidth: FIRST_ESTIMATE,
            calls: None,
            size: None,
        })
    }

    /// Serves the viewer until it leaves or until `shutdown`. When another one
    /// arrives, returns that one, to be served in its place.
    pub fn run(
        mut self,
        poll: &mut Poll,
        arrivals: &mpsc::Receiver<Connection>,
        shutdown: &AtomicBool,
    ) -> Result<Option<Connection>, Box<dyn Error>> {
        self.signal(signaling::metadata())?;
        let mut events = Events::with_capacity(16);
        while !shutdown.load(Ordering::Relaxed) {
            if let Ok(arrived) = arrivals.try_recv() {
                self.dismiss()?;
                return Ok(Some(arrived));
            }
            let due = self.drain()?;
            if !self.rtc.is_alive() {
                return Err("the connection was lost".into());
            }
            // The system's wait for the sockets rounds up to a millisecond,
            // in which a fast connection sends ten packets.
            let mut wait = due.saturating_duration_since(Instant::now());
            if wait < Duration::from_millis(1) {
                thread::sleep(wait);
                wait = Duration::ZERO;
            }
            match poll.poll(&mut events, Some(wait.min(LONGEST_WAIT))) {
                Err(error) if error.kind() != io::ErrorKind::Interrupted => {
                    return Err(error.into())
                }
                _ => {}
            }
            // An event comes once for all that waits, so each source is read
            // until it is empty.
            self.read_packets()?;
            self.read_signals()?;
            self.send_pictures()?;
            self.rtc.handle_input(Input::Timeout(Instant::now()))?;
            self.pace_video();
        }
        Ok(None)
    }

    /// Tells the viewer that another one takes its place. A viewer that does
    /// not know connects again, and the two replace each other for as long as
    /// they run, so its WebSocket stays open until it has read the message.
    fn dismiss(mut self) -> Result<(), Box<dyn Error>> {
        self.notify("otherSessionConnected", &Value::Null)?;
        self.drain()?;
        let socket = self.connection.socket;
        thread::spawn(move || {
            thread::sleep(DISMISSAL);
            drop(socket);
        });
        Ok(())
    }

    /// Sends what the peer has to send, and returns when it is due next.
    fn drain(&mut self) -> Result<Instant, Box<dyn Error>> {
        loop {
            match self.rtc.poll_output()? {
                str0m::Output::Timeout(due) => return Ok(due),
                str0m::Output::Transmit(packet) => {
                    // A packet the system does not take is lost like one the
                    // network drops, and is asked for again.
                    let _ = self.udp.send_to(&packet.contents, packet.destination);
                }
                str0m::Output::Event(event) => self.on_event(event)?,
            }
        }
    }

    fn on_event(&mut self, event: Event) -> Result<(), Box<dyn Error>> {
        match event {
            Event::MediaAdded(media) if media.kind == MediaKind::Video => {
                self.track = Some(media.mid);
                self.start_video()?;
            }
            Event::Connected => self.start_video()?,
            Event::KeyframeRequest(_) => {
                if let Some(video) = &self.video {
                    video.request_keyframe();
                }
            }
            Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => {
                self.bandwidth = estimate;
                if let Some(video) = &self.video {
                    video.set_kbps(encoder_kbps(estimate));
                }
            }
            Event::ChannelOpen(id, label) if label == "rpc" => {
                self.calls = Some(id);
                self.report_size()?;
            }
            Event::ChannelData(data) => self.on_message(&data)?,
            _ => {}
        }
        Ok(())
    }

    /// Starts the capture once the viewer is connected and its track is
    /// known, which come in either order. The codecs are those the viewer can
    /// decode, the better one first.
    fn start_video(&mut self) -> Result<(), Box<dyn Error>> {
        if self.track.is_none() || !self.rtc.is_connected() {
            return Ok(());
        }
        let codecs: Vec<_> = [VideoCodec::H265, VideoCodec::H264]
            .into_iter()
            .filter(|&codec| self.payload(codec).is_some())
            .collect();
        if codecs.is_empty() {
            return Err("the viewer takes neither H.265 nor H.264".into());
        }
        let kbps = encoder_kbps(self.bandwidth);
        self.video = Some(Video::start(codecs, kbps, self.waker.clone()));
        Ok(())
    }

    /// How the viewer wants pictures of this codec marked, if it takes them.
    fn payload(&mut self, codec: VideoCodec) -> Option<str0m::media::Pt> {
        let wanted = match codec {
            VideoCodec::H264 => Codec::H264,
            VideoCodec::H265 => Codec::H265,
        };
        let writer = self.rtc.writer(self.track?)?;
        let payload = writer
            .payload_params()
            .find(|params| params.spec().codec == wanted)
            .map(PayloadParams::pt);
        payload
    }

    fn on_message(&mut self, message: &ChannelData) -> Result<(), Box<dyn Error>> {
        let answer = if !message.binary {
            self.answer(&message.data)
        } else if message.data.first() == HID_HANDSHAKE.first() {
            Some(HID_HANDSHAKE.to_vec())
        } else {
            None
        };
        if let (Some(answer), Some(mut channel)) = (answer, self.rtc.channel(message.id)) {
            channel.write(message.binary, &answer)?;
        }
        Ok(())
    }

    /// Answers a JSON-RPC call; one that only a KVM has gets the error a KVM
    /// gives for a method it does not know.
    fn answer(&self, call: &[u8]) -> Option<Vec<u8>> {
        let call: Value = serde_json::from_slice(call).ok()?;
        let id = call.get("id")?;
        let answer = if call["method"] == "getVideoState" {
            json!({"jsonrpc": "2.0", "id": id, "result": self.video_state()})
        } else {
            let error = json!({"code": -32601, "message": "Method not found"});
            json!({"jsonrpc": "2.0", "id": id, "error": error})
        };
        Some(answer.to_string().into_bytes())
    }

    fn video_state(&self) -> Value {
        let (width, height) = self.size.unwrap_or_default();
        json!({
            "ready": self.size.is_some(),
            "width": width,
            "height": height,
            "source": "guest",
        })
    }

    /// Tells the viewer the size of the picture once both are known.
    fn report_size(&mut self) -> Result<(), Box<dyn Error>> {
        if self.size.is_none() {
            return Ok(());
        }
        self.notify("videoInputState", &self.video_state())
    }

    /// Sends a JSON-RPC notification, once the viewer has its channel.
    fn notify(&mut self, method: &str, params: &Value) -> Result<(), Box<dyn Error>> {
        let event = json!({"jsonrpc": "2.0", "method": method, "params": params});
        if let Some(mut channel) = self.calls.and_then(|id| self.rtc.channel(id)) {
            channel.write(false, event.to_string().as_bytes())?;
        }
        Ok(())
    }

    fn read_packets(&mut self) -> Result<(), Box<dyn Error>> {
        let mut buffer = [0; DATAGRAM];
        loop {
            let (length, source) = match self.udp.recv_from(&mut buffer) {
                Ok(received) => received,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            // Only the computer that opened the WebSocket takes part.
            if source.ip() != self.connection.peer {
                continue;
            }
            let Ok(contents) = buffer[..length].try_into() else {
                continue;
            };
            let packet = Receive {
                proto: Protocol::Udp,
                source,
                destination: self.address,
                contents,
            };
            self.rtc
                .handle_input(Input::Receive(Instant::now(), packet))?;
            self.drain()?;
        }
    }

    fn read_signals(&mut self) -> Result<(), Box<dyn Error>> {
        loop {
            match self.connection.socket.read() {
                Ok(Message::Text(text)) => match signaling::decode(&text)? {
                    Signal::Offer(sdp) => {
                        let offer = SdpOffer::from_sdp_string(&sdp)?;
                        let answer = self.rtc.sdp_api().accept_offer(offer)?;
                        self.signal(signaling::answer(&answer.to_sdp_string()))?;
                    }
                    // A viewer offers every address it has. Only the one it
                    // came from counts, and the others may have another form.
                    Signal::Candidate(line) => match Candidate::from_sdp_string(&line) {
                        Ok(candidate) if candidate.addr().ip() == self.connection.peer => {
                            self.rtc.add_remote_candidate(candidate);
                        }
                        _ => {}
                    },
                    Signal::Other => {}
                },
                Ok(Message::Close(_)) => return Err("the viewer left".into()),
                Ok(_) => {}
                Err(tungstenite::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(())
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn signal(&mut self, message: String) -> Result<(), Box<dyn Error>> {
        Ok(self.connection.socket.send(Message::text(message))?)
    }

    fn send_pictures(&mut self) -> Result<(), Box<dyn Error>> {
        while let Some(output) = self.video.as_ref().map_or(Ok(None), Video::next)? {
            match output {
                Output::Size { width, height } => {
                    self.size = Some((width, height));
                    self.report_size()?;
                }
                Output::Picture {
                    codec,
                    data,
                    captured_us,
                } => {
                    let payload = self.payload(codec);
                    if let (Some(payload), Some(writer)) =
                        (payload, self.track.and_then(|track| self.rtc.writer(track)))
                    {
                        let time = MediaTime::from_micros(captured_us);
                        writer.write(payload, Instant::now(), time, data)?;
                    }
                }
            }
            self.drain()?;
        }
        Ok(())
    }

    /// Lets the video thread capture only while the pictures before leave
    /// quickly. Skipping a picture before it is encoded costs nothing; one
    /// that is encoded already is needed by all that follow.
    fn pace_video(&mut self) {
        let (Some(video), Some(track)) = (&self.video, self.track) else {
            return;
        };
        let mut api = self.rtc.direct_api();
        let queued = api
            .stream_tx_by_mid(track, None)
            .and_then(|stream| stream.queue_info().map(|queue| queue.byte_size()));
        let bytes_a_second = self.bandwidth.as_f64() / 8.0;
        let leaves_in = queued.unwrap_or(0) as f64 / bytes_a_second.max(1.0);
        video.hold(leaves_in > MOST_QUEUED.as_secs_f64());
    }
}

/// The encoder's bitrate for a connection of this bandwidth.
fn encoder_kbps(bandwidth: Bitrate) -> u32 {
    (bandwidth.as_f64() / 1000.0 * ENCODER_SHARE).clamp(LEAST_KBPS, MOST_KBPS) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_encoder_leaves_room_on_the_network() {
        assert_eq!(encoder_kbps(Bitrate::mbps(20)), 14_000);
        assert_eq!(encoder_kbps(Bitrate::kbps(100)), 1_000);
        assert_eq!(encoder_kbps(Bitrate::mbps(500)), 50_000);
    }
}
