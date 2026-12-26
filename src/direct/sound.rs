//! The sound that the computer plays, for a viewer, on a thread of its own:
//! the sound server can be slow or gone, and the network does not wait.
//!
//! The computer's own speakers go on playing. The sound is captured in full
//! quality and encoded with Opus, in its mode with the least delay.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod pulse;

#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "linux")]
use pulse as platform;

use crate::video::clock::now_us;
use mio::Waker;
use opus_rs::{Application, OpusEncoder};
pub use platform::is_available;
use platform::Capture;
use std::{
    error::Error,
    sync::{mpsc, Arc, Weak},
    thread,
    time::Duration,
};

/// The samples of a second for each of the two channels. Opus counts in this
/// rate whatever it encodes.
const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// The samples of a packet for each channel, 10 ms. Half of it saves 3 ms, but
/// makes the sound server work in steps so short that the computer's own
/// speakers can stutter.
const PACKET_FRAMES: usize = RATE as usize / 100;
/// Transparent for stereo in packets this short.
const BITS_PER_SECOND: i32 = 160_000;
/// The largest packet Opus makes.
const MOST_BYTES: usize = 1_276;
/// The packets that wait for the network at most. Later ones are dropped, since
/// sound that comes late is worse than a gap.
const MOST_WAITING: usize = 8;
/// How many silent packets are sent before the sending pauses. Viewers know
/// this from a KVM, which pauses after 100 ms.
const SILENT_PACKETS: u32 = 10;
/// How long to wait before the sound server is asked again.
const REOPEN_DELAY: Duration = Duration::from_millis(250);

/// The network's end of a viewer's sound. The capture ends once it is
/// dropped.
pub struct Sound {
    /// Tells the thread that the viewer is there, which `packets` does not
    /// while the computer is silent.
    _viewer: Arc<()>,
    packets: mpsc::Receiver<Packet>,
}

/// The thread's end of a viewer's sound.
pub struct Session {
    viewer: Weak<()>,
    packets: mpsc::SyncSender<Packet>,
}

/// One encoded packet.
pub struct Packet {
    /// When its first sample was played, in samples at `RATE` on the clock of
    /// the pictures.
    pub position: u64,
    pub data: Vec<u8>,
}

impl Sound {
    pub fn new() -> (Self, Session) {
        let (sender, packets) = mpsc::sync_channel(MOST_WAITING);
        let viewer = Arc::new(());
        let session = Session {
            viewer: Arc::downgrade(&viewer),
            packets: sender,
        };
        let sound = Self {
            _viewer: viewer,
            packets,
        };
        (sound, session)
    }

    /// The next packet, if there is one.
    pub fn next(&self) -> Option<Packet> {
        self.packets.try_recv().ok()
    }
}

/// Serves the sessions one after the other. `waker` tells the network of each
/// packet.
pub fn run(sessions: mpsc::Receiver<Session>, waker: &Waker) {
    for session in sessions {
        if let Err(error) = session.serve(waker) {
            eprintln!("direct: the sound ended: {error}");
        }
    }
}

impl Session {
    /// Captures the sound until the viewer is gone, and starts over whenever
    /// a capture ends.
    fn serve(&self, waker: &Waker) -> Result<(), &'static str> {
        let mut encoder = Encoder::new()?;
        let mut last = String::new();
        while !self.abandoned() {
            let Err(error) = self.capture(&mut encoder, waker) else {
                break;
            };
            // The same again every quarter of a second is no news.
            let error = error.to_string();
            if error != last {
                eprintln!("direct: no sound: {error}");
                last = error;
            }
            thread::sleep(REOPEN_DELAY);
        }
        Ok(())
    }

    /// Captures what the default output plays until the viewer is gone. An
    /// error when the sound server or the output is gone, or when another
    /// output became the default.
    fn capture(&self, encoder: &mut Encoder, waker: &Waker) -> Result<(), Box<dyn Error>> {
        let mut capture = Capture::open()?;
        eprintln!("direct: capturing the sound of {}", capture.output());
        encoder.restart();
        let mut samples = Vec::new();
        while !self.abandoned() {
            if !capture.read(&mut samples)? {
                samples.clear();
                encoder.restart();
            }
            for packet in encoder.encode(&mut samples)? {
                if self.packets.try_send(packet).is_ok() {
                    let _ = waker.wake();
                }
            }
        }
        Ok(())
    }

    fn abandoned(&self) -> bool {
        self.viewer.strong_count() == 0
    }
}

struct Encoder {
    opus: OpusEncoder,
    /// The position after the last packet.
    position: u64,
    /// Whether the next packet follows on the last one. Its position comes
    /// from the clock otherwise. In between the samples count, since the
    /// output has a clock of its own.
    follows: bool,
    /// How many silent packets came last.
    silent: u32,
}

impl Encoder {
    fn new() -> Result<Self, &'static str> {
        let mode = Application::RestrictedLowDelay;
        let mut opus = OpusEncoder::new(RATE as i32, CHANNELS, mode)?;
        opus.bitrate_bps = BITS_PER_SECOND;
        Ok(Self {
            opus,
            position: 0,
            follows: false,
            silent: 0,
        })
    }

    /// Goes on with samples that do not follow on the ones before. The first
    /// of them go out even if they are silent, so a viewer gets its speakers
    /// ready before there is something to hear.
    fn restart(&mut self) {
        self.follows = false;
        self.silent = 0;
    }

    /// Takes all whole packets out of `samples`, the last of which was just
    /// played, and encodes them unless the sound has paused.
    fn encode(&mut self, samples: &mut Vec<f32>) -> Result<Vec<Packet>, &'static str> {
        let now = now_us() * u64::from(RATE) / 1_000_000;
        let mut waiting = (samples.len() / CHANNELS) as u64;
        let mut packets = Vec::new();
        let whole = samples.chunks_exact(PACKET_FRAMES * CHANNELS);
        let rest = whole.remainder().len();
        for frame in whole {
            let silent = frame.iter().all(|&sample| sample == 0.0);
            self.silent = if silent { self.silent + 1 } else { 0 };
            if self.silent > SILENT_PACKETS {
                self.follows = false;
            } else {
                if !self.follows {
                    self.position = self.position.max(now - waiting);
                    self.follows = true;
                }
                let mut data = vec![0; MOST_BYTES];
                let length = self.opus.encode(frame, PACKET_FRAMES, &mut data)?;
                data.truncate(length);
                let position = self.position;
                packets.push(Packet { position, data });
                self.position += PACKET_FRAMES as u64;
            }
            waiting -= PACKET_FRAMES as u64;
        }
        samples.drain(..samples.len() - rest);
        Ok(packets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus_rs::OpusDecoder;

    /// Encodes `packets` times 10 ms of a tone on the left and silence on the
    /// right.
    fn play(encoder: &mut Encoder, level: f32, packets: usize) -> Vec<Packet> {
        let mut samples: Vec<_> = (0..packets * PACKET_FRAMES)
            .map(|frame| frame as f32 / RATE as f32 * 1_000.0 * std::f32::consts::TAU)
            .flat_map(|angle| [level * angle.sin(), 0.0])
            .collect();
        // Part of a packet waits for the rest of it.
        samples.extend([0.0; 10]);
        let packets = encoder.encode(&mut samples).unwrap();
        assert_eq!(samples.len(), 10);
        packets
    }

    #[test]
    fn left_stays_left() {
        let packets = play(&mut Encoder::new().unwrap(), 0.5, 50);
        let mut decoder = OpusDecoder::new(RATE as i32, CHANNELS).unwrap();
        let mut heard = Vec::new();
        for Packet { data, .. } in &packets {
            let mut decoded = [0.0; PACKET_FRAMES * CHANNELS];
            decoder.decode(data, PACKET_FRAMES, &mut decoded).unwrap();
            heard.extend(decoded);
        }
        let loudness = |side: usize| {
            let steady = heard.iter().skip(10_000 + side).step_by(CHANNELS);
            let count = steady.clone().count() as f32;
            (steady.map(|sample| sample * sample).sum::<f32>() / count).sqrt()
        };
        // A sine of this level.
        assert!((loudness(0) - 0.5 / 2_f32.sqrt()).abs() < 0.01);
        assert!(loudness(1) < 0.005);
    }

    #[test]
    fn silence_pauses_the_packets() {
        let mut encoder = Encoder::new().unwrap();
        let first = play(&mut encoder, 0.0, 50);
        assert_eq!(first.len(), SILENT_PACKETS as usize);
        assert!(play(&mut encoder, 0.0, 50).is_empty());

        let before = now_us() * 48 / 1_000 - 20 * PACKET_FRAMES as u64 - 5;
        let resumed = play(&mut encoder, 0.5, 20);
        let mut positions = resumed.iter().map(|packet| packet.position);
        // The pause shows in the position, and the samples count from there.
        let start = positions.next().unwrap();
        assert!((before..before + 48_000).contains(&start));
        for (count, position) in (1..20).zip(positions) {
            assert_eq!(position, start + count * PACKET_FRAMES as u64);
        }

        // What a capture that starts over hears comes from now on, and shows
        // that it is there even if it is silent.
        thread::sleep(Duration::from_millis(20));
        encoder.restart();
        let packets = play(&mut encoder, 0.5, 1);
        assert!(packets[0].position > start + 20 * PACKET_FRAMES as u64);
        for _ in 0..2 {
            encoder.restart();
            let silence = play(&mut encoder, 0.0, 50);
            assert_eq!(silence.len(), SILENT_PACKETS as usize);
        }
    }
}
