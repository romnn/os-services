//! Encodes the sound with Opus, in its mode with the least delay.

use super::{Packet, CHANNELS, RATE};
use opus_rs::{Application, OpusEncoder};

/// The samples of a packet for each channel, 10 ms. Half of it saves 3 ms, but
/// makes the sound server of Linux work in steps so short that the computer's
/// own speakers can stutter.
pub const PACKET_FRAMES: usize = RATE as usize / 100;
/// Music needs that much in packets this short: with 160 kbit/s, the noise of
/// the codec is only 7 dB below the sound between 10 and 16 kHz, and 18 dB here.
const BITS_PER_SECOND: i32 = 320_000;
/// The largest packet Opus makes.
const MOST_BYTES: usize = 1_276;
/// How many silent packets are sent before the sending pauses. Viewers know
/// this from a KVM, which pauses after 100 ms.
const SILENT_PACKETS: u32 = 10;

pub struct Encoder {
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
    pub fn new() -> Result<Self, &'static str> {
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
    pub fn restart(&mut self) {
        self.follows = false;
        self.silent = 0;
    }

    /// Takes all whole packets out of `samples`, the last of which was played
    /// at `now_us`, and encodes them unless the sound has paused.
    pub fn encode(
        &mut self,
        samples: &mut Vec<f32>,
        now_us: u64,
    ) -> Result<Vec<Packet>, &'static str> {
        let now = now_us * u64::from(RATE) / 1_000_000;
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
    /// right, which end at the frame `now`.
    fn play(encoder: &mut Encoder, level: f32, packets: usize, now: u64) -> Vec<Packet> {
        let mut samples: Vec<_> = (0..packets * PACKET_FRAMES)
            .map(|frame| frame as f32 / RATE as f32 * 1_000.0 * std::f32::consts::TAU)
            .flat_map(|angle| [level * angle.sin(), 0.0])
            .collect();
        // Part of a packet waits for the rest of it.
        samples.extend([0.0; 10]);
        let now_us = now * 1_000_000 / u64::from(RATE);
        let packets = encoder.encode(&mut samples, now_us).unwrap();
        assert_eq!(samples.len(), 10);
        packets
    }

    const SECOND: u64 = RATE as u64;

    #[test]
    fn left_stays_left() {
        let packets = play(&mut Encoder::new().unwrap(), 0.5, 50, SECOND);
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
        let first = play(&mut encoder, 0.0, 50, SECOND);
        assert_eq!(first.len(), SILENT_PACKETS as usize);
        assert!(play(&mut encoder, 0.0, 50, 2 * SECOND).is_empty());

        // The pause shows in the position, and the samples count from there.
        let resumed = play(&mut encoder, 0.5, 20, 9 * SECOND);
        let length = PACKET_FRAMES as u64;
        let waiting = 5;
        let positions = (0..20).map(|count| 9 * SECOND - waiting - (20 - count) * length);
        assert!(resumed.iter().map(|packet| packet.position).eq(positions));

        // What a capture that starts over hears comes from now on, and shows
        // that it is there even if it is silent.
        encoder.restart();
        let packets = play(&mut encoder, 0.5, 1, 10 * SECOND);
        assert_eq!(packets[0].position, 10 * SECOND - waiting - length);
        for _ in 0..2 {
            encoder.restart();
            let silence = play(&mut encoder, 0.0, 50, 11 * SECOND);
            assert_eq!(silence.len(), SILENT_PACKETS as usize);
        }
    }
}
