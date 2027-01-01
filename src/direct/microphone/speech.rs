//! Makes an even voice of the packets that come from the viewer.

use super::{Packet, RATE, TICK};
use neteq::{
    api::config::SmartFlushingConfig, AudioFrame, Config, NetEq, RtpHeader, RtpPacketInfo,
    SdpAudioFormat,
};
use std::{collections::VecDeque, time::Instant};

/// The most NetEq aims to keep for a late packet, in milliseconds.
const MOST_DELAY: i32 = 20;
/// The span at which NetEq trims the packet queue, in milliseconds. When the network
/// hands over more at once, after it stood still, programs do not hear the
/// oldest of it: they would be late by that for seconds.
const MOST_LATE: i32 = 100;

/// The voice at the pace of this computer. NetEq decodes it, makes up what is
/// missing, and plays a little faster or slower to follow the network and the
/// viewer's clock.
pub struct Speech {
    neteq: NetEq,
    block: AudioFrame,
    /// How far the output has kept up with the clock of this computer.
    through: Instant,
    payload_type: u8,
}

impl Speech {
    const OPUS: u8 = 111;
    #[cfg(any(target_os = "macos", test))]
    const PCM: u8 = 112;

    pub fn new(now: Instant) -> Self {
        // Opus is always called stereo, and comes out as one channel.
        Self::with_format(now, Self::OPUS, SdpAudioFormat::new("opus", RATE as i32, 2))
    }

    /// Uncompressed 16-bit big-endian mono PCM at 48 kHz (`L16`), for local
    /// capture whose clock can drift from the driver's.
    #[cfg(any(target_os = "macos", test))]
    pub fn pcm(now: Instant) -> Self {
        Self::with_format(now, Self::PCM, SdpAudioFormat::new("L16", RATE as i32, 1))
    }

    fn with_format(now: Instant, payload_type: u8, format: SdpAudioFormat) -> Self {
        let config = Config {
            max_delay_ms: MOST_DELAY,
            smart_flushing: Some(SmartFlushingConfig {
                target_level_threshold_ms: MOST_LATE,
                ..SmartFlushingConfig::default()
            }),
            ..Config::default()
        };
        let mut neteq = NetEq::builder(config).build();
        neteq.register_payload_type(payload_type.into(), &format);
        Self {
            neteq,
            block: AudioFrame::new(),
            through: now,
            payload_type,
        }
    }

    fn add(&mut self, packet: &Packet) {
        let header = RtpHeader {
            payload_type: self.payload_type,
            // Both start again from zero every now and then.
            sequence_number: packet.number as u16,
            timestamp: packet.position as u32,
            ..RtpHeader::default()
        };
        // A packet that is broken counts as lost.
        let _ = self
            .neteq
            .insert_packet(&header, &packet.data, RtpPacketInfo::default());
    }

    /// NetEq measures time in blocks read. A slow output or a missed wakeup
    /// would leave speech waiting even after the output is back at full speed.
    /// Read past the missed blocks, keeping this batch and one block in reserve.
    /// Returns how many blocks it read past.
    pub fn prepare(&mut self, now: Instant, blocks: usize, packets: VecDeque<Packet>) -> usize {
        for packet in packets {
            self.add(&packet);
        }
        self.through = now.min(self.through + TICK * blocks as u32);
        let missed = ((now - self.through).as_millis() / TICK.as_millis()) as usize;
        if missed == 0 {
            return 0;
        }
        self.through += TICK * missed as u32;
        let queued = self
            .neteq
            .current_network_statistics()
            .current_buffer_size_ms;
        let available = usize::from(queued) / TICK.as_millis() as usize;
        let extra = available.saturating_sub(blocks + 1);
        for _ in 0..extra.min(missed) {
            self.next_block();
        }
        extra.min(missed)
    }

    /// How many packets NetEq threw away.
    #[cfg(target_os = "macos")]
    pub fn discarded(&self) -> u64 {
        self.neteq.lifetime_statistics().packets_discarded
    }

    /// The next 10 ms, which are silent as long as there is no voice.
    pub fn next_block(&mut self) -> &[i16] {
        if self.neteq.get_audio(&mut self.block, None).is_err() {
            // It still has the block before.
            self.block.mute();
        }
        self.block.data()
    }
}

#[cfg(test)]
pub mod tests {
    use super::{
        super::{Microphone, BLOCK},
        *,
    };
    use opus_rs::{Application, OpusEncoder};
    use serde_json::Value;
    use std::{f32::consts::TAU, sync::Arc, time::Duration};

    /// How loud the voice of these tests is at its peaks.
    const PEAK: f32 = 8_000.0;
    /// The position of its first packet. It starts again from zero a second
    /// later.
    const FIRST: u32 = u32::MAX - RATE;

    /// A tone in packets of this many samples, a second of it.
    pub fn voice(samples: usize) -> Vec<Arc<[u8]>> {
        let mut encoder =
            OpusEncoder::new(RATE as i32, 1, Application::RestrictedLowDelay).unwrap();
        encoder.bitrate_bps = 96_000;
        let tone: Vec<_> = (0..RATE)
            .map(|at| PEAK / 32_768.0 * (at as f32 * 500.0 * TAU / RATE as f32).sin())
            .collect();
        let encode = |samples: &[f32]| {
            let mut data = vec![0; 1_276];
            let length = encoder.encode(samples, samples.len(), &mut data).unwrap();
            data[..length].into()
        };
        tone.chunks(samples).map(encode).collect()
    }

    /// The packet with this number.
    pub fn packet(voice: &[Arc<[u8]>], samples: usize, number: usize) -> Packet {
        Packet {
            number: 65_500 + number as u64,
            position: u64::from(FIRST) + (number * samples) as u64,
            data: voice[number % voice.len()].clone(),
        }
    }

    pub fn loudness(samples: &[i16]) -> f32 {
        let sum: f32 = samples
            .iter()
            .map(|&sample| f32::from(sample).powi(2))
            .sum();
        (2.0 * sum / samples.len() as f32).sqrt()
    }

    /// How much later than its best the network hands over a packet, in
    /// milliseconds, by its number, when it was sent, and a random number below
    /// 1. None if the packet is lost.
    type Network = fn(usize, f64, f64) -> Option<f64>;

    const EVEN: Network = |_, _, _| Some(0.0);
    const JITTER: Network = |_, _, random| Some(30.0 * random);
    const LOSS: Network = |_, _, random| (random > 0.01).then_some(0.0);
    const THREE_TOGETHER: Network = |number, _, _| Some(10.0 * (2 - number % 3) as f64);
    /// Nothing comes for a while, and then all of it at once.
    const STALL: Network = |_, sent, _| {
        let is_stuck = (20_000.0..20_120.0).contains(&sent);
        Some(if is_stuck { 20_120.0 - sent } else { 0.0 })
    };
    const LONG_STALL: Network = |_, sent, _| {
        let is_stuck = (20_000.0..21_000.0).contains(&sent);
        Some(if is_stuck { 21_000.0 - sent } else { 0.0 })
    };
    /// The first of these, but then it comes only a little faster than it was
    /// said.
    const SLOW_STALL: Network = |_, sent, _| {
        let since = sent - 20_000.0;
        let late = (120.0 - 0.04 * since).max(0.0);
        Some(if since < 0.0 { 0.0 } else { late })
    };
    const SLOWER_FOR_A_WHILE: Network = |_, sent, _| {
        let is_slower = (20_000.0..30_000.0).contains(&sent);
        Some(if is_slower { 40.0 } else { 0.0 })
    };

    /// What programs hear, in milliseconds: how much of the voice they never
    /// hear, how late the rest is at most after the first second, and how late
    /// it is at the end. A packet is late by its own length already.
    fn hear(length: usize, seconds: usize, skew: f64, network: Network) -> [f64; 3] {
        let samples = 48 * length;
        let voice = voice(samples);
        let mut state = 1_u64;
        let mut random = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 40) as f64 / f64::from(1 << 24)
        };
        let packets = (1_001 * seconds).div_ceil(length);
        let mut arrivals: Vec<_> = (0..packets)
            .filter_map(|number| {
                let sent = ((number + 1) * length) as f64 * (1.0 + skew);
                Some((sent + network(number, sent, random())?, number))
            })
            .collect();
        arrivals.sort_by(|(one, _), (other, _)| one.total_cmp(other));
        let mut arrivals = arrivals.into_iter().peekable();
        let (mut microphone, session) = Microphone::new();
        microphone.turn(true, true, Value::Null);
        let received = session.requests.recv().unwrap().voice.unwrap();
        let start = Instant::now();
        let mut speech = Speech::new(start);
        let mut late = Vec::new();
        for tick in 0..100 * seconds {
            // The ticks know nothing of the packets.
            let now = 10.0 * tick as f64 + 3.0;
            while let Some((_, number)) = arrivals.next_if(|(at, _)| *at <= now) {
                microphone.play(packet(&voice, samples, number));
            }
            speech.prepare(start + TICK * tick as u32, 1, received.take().unwrap());
            assert_eq!(speech.next_block().len(), BLOCK);
            let position = speech.block.timestamp.wrapping_sub(FIRST);
            late.push(now - f64::from(position) / 48.0 * (1.0 + skew));
        }
        let count = speech.neteq.lifetime_statistics();
        let heard = count.total_samples_received + count.removed_samples_for_acceleration
            - count.concealed_samples
            - count.inserted_samples_for_deceleration;
        let position = speech.block.timestamp.wrapping_sub(FIRST) + BLOCK as u32;
        let lost = (f64::from(position) - heard as f64) / 48.0;
        let most = late[100..].iter().copied().fold(0.0, f64::max);
        [lost, most, late[late.len() - 1]]
    }

    /// How much of the voice programs never hear on each network, and how soon
    /// they hear it in good time again.
    #[test]
    fn little_is_lost_and_little_stays_late() {
        for (length, seconds, skew, network, most) in [
            (10, 60, 0.0, EVEN, [1.0, 20.0, 20.0]),
            (20, 60, 0.0, EVEN, [1.0, 40.0, 40.0]),
            (10, 60, 0.0, THREE_TOGETHER, [1.0, 40.0, 40.0]),
            (10, 60, 0.0, JITTER, [1.0, 60.0, 60.0]),
            (20, 60, 0.0, JITTER, [1.0, 70.0, 70.0]),
            (10, 23, 0.0, STALL, [50.0, 150.0, 60.0]),
            (20, 23, 0.0, STALL, [50.0, 160.0, 70.0]),
            (10, 24, 0.0, LONG_STALL, [950.0, 150.0, 60.0]),
            (10, 25, 0.0, SLOW_STALL, [50.0, 150.0, 60.0]),
            (20, 25, 0.0, SLOW_STALL, [50.0, 160.0, 70.0]),
            (10, 33, 0.0, SLOWER_FOR_A_WHILE, [1.0, 70.0, 60.0]),
            (10, 100, 1e-3, EVEN, [1.0, 40.0, 40.0]),
            (10, 100, -1e-3, EVEN, [1.0, 60.0, 60.0]),
            (10, 100, 1e-3, JITTER, [1.0, 80.0, 80.0]),
            (10, 100, -1e-3, JITTER, [1.0, 80.0, 80.0]),
            (10, 60, 0.0, LOSS, [700.0, 40.0, 40.0]),
            (20, 60, 0.0, LOSS, [700.0, 60.0, 60.0]),
        ] {
            let heard = hear(length, seconds, skew, network);
            assert!(
                heard.iter().zip(most).all(|(is, most)| *is < most),
                "{heard:?} instead of {most:?} with packets of {length} ms, a clock off by {skew}"
            );
        }
    }

    /// It is the voice itself that programs hear, from packets of either length.
    #[test]
    fn programs_hear_what_was_said() {
        for samples in [BLOCK, 2 * BLOCK] {
            let voice = voice(samples);
            let mut speech = Speech::new(Instant::now());
            let mut heard = Vec::new();
            for number in 0..voice.len() {
                speech.add(&packet(&voice, samples, number));
                for _ in 0..samples / BLOCK {
                    heard.extend(speech.next_block());
                }
            }
            let settled = loudness(&heard[heard.len() / 2..]);
            assert!((settled / PEAK - 1.0).abs() < 0.05, "{settled} of {PEAK}");
        }
    }

    #[test]
    fn pcm_room_tracks_clock_drift_and_mismatched_buffers() {
        let tone: Arc<[u8]> = (0..BLOCK)
            .flat_map(|at| ((PEAK * (at as f32 * TAU / 48.0).sin()).round() as i16).to_be_bytes())
            .collect();
        for (output_block, input_block, rate) in [
            (64, BLOCK, 48_000.0),
            (2_048, BLOCK, 48_000.0),
            (512, 512, 48_000.0 * 0.999),
            (512, 768, 48_000.0 * 1.001),
        ] {
            let start = Instant::now();
            let mut speech = Speech::pcm(start);
            let capacity = output_block + 2 * BLOCK;
            let mut ring = VecDeque::with_capacity(capacity);
            let mut heard = Vec::new();
            let mut captured = 0;
            for callback in 1..=60 * RATE as usize / output_block {
                let elapsed = (callback * output_block) as f64 / f64::from(RATE);
                let samples = (elapsed * rate) as usize / input_block * input_block;
                heard.extend((0..output_block).map(|_| ring.pop_front().unwrap_or(0)));
                let blocks = (capacity - ring.len()) / BLOCK;
                if blocks == 0 {
                    continue;
                }
                let packets = (captured..samples / BLOCK)
                    .map(|number| Packet {
                        number: number as u64,
                        position: (number * BLOCK) as u64,
                        data: Arc::clone(&tone),
                    })
                    .collect();
                captured = samples / BLOCK;
                speech.prepare(start + Duration::from_secs_f64(elapsed), blocks, packets);
                for _ in 0..blocks {
                    ring.extend(speech.next_block());
                }
                if elapsed >= 1.0 {
                    let played = (speech.block.timestamp as f64 - ring.len() as f64) / rate;
                    assert!(elapsed - played < 0.12);
                }
            }
            let tenth = RATE as usize / 10;
            assert!(heard[..2 * tenth]
                .iter()
                .any(|&sample| f32::from(sample).abs() > PEAK / 2.0));
            for window in heard[2 * tenth..].chunks_exact(tenth) {
                let waves = window
                    .windows(2)
                    .filter(|pair| pair[0] < 0 && pair[1] >= 0)
                    .count();
                assert!(
                    waves.abs_diff(100) <= 5,
                    "{output_block}/{input_block} at {rate} Hz"
                );
            }
        }
    }
}
