//! Makes an even voice of the packets that come from the viewer, and hands it to
//! the sound server (`tunnel`).

mod tunnel;

use super::{Answer, Microphones, Packet, Request, Session, Voice};
use crate::direct::pulse;
use mio::Waker;
use neteq::{
    api::config::SmartFlushingConfig, AudioFrame, Config, NetEq, RtpHeader, RtpPacketInfo,
    SdpAudioFormat,
};
use std::{
    error::Error,
    sync::mpsc,
    thread::{self, Scope},
    time::{Duration, Instant},
};
use tunnel::Tunnel;

/// The samples of a second, on the one channel that a voice has.
const RATE: u32 = 48_000;
/// The sound server gets a block of the voice this often.
const TICK: Duration = Duration::from_millis(10);
/// The samples of a block.
const BLOCK: usize = RATE as usize / 100;
/// How long the voice is held back at most in case the next packet is late, in
/// milliseconds. With a network that is worse than that, programs hear breaks
/// at first, and from then on the voice as late as it takes.
const MOST_DELAY: i32 = 20;
/// How much of the voice waits here at most, in milliseconds. When the network
/// hands over more at once, after it stood still, programs do not hear the
/// oldest of it: they would be late by that for seconds.
const MOST_LATE: i32 = 100;
/// How long to wait before the sound server is asked again.
const REOPEN_DELAY: Duration = Duration::from_millis(250);

pub fn start<'scope>(
    scope: &'scope Scope<'scope, '_>,
    waker: &'scope Waker,
) -> Option<Microphones> {
    let (sessions, wanted) = mpsc::channel();
    scope.spawn(|| run(wanted, waker));
    Some(Microphones {
        sessions,
        is_available: pulse::is_available,
    })
}

/// Serves the viewers one after the other. `waker` tells the network of each
/// answer.
fn run(sessions: mpsc::Receiver<Session>, waker: &Waker) {
    for Session { requests, answers } in sessions {
        for Request { call, voice } in requests {
            let answer = |done| {
                // The viewer can be gone by now.
                let _ = answers.send(Answer { call, done });
                let _ = waker.wake();
            };
            match voice {
                Some(voice) => give(&voice, answer),
                None => answer(true),
            }
        }
    }
}

/// Gives programs the voice until the viewer turns its microphone off. Says
/// with `answer` whether they have it.
fn give(voice: &Voice, answer: impl FnOnce(bool)) {
    let mut tunnel = match Tunnel::open(|| voice.is_on()) {
        Ok(tunnel) => tunnel,
        Err(error) => {
            eprintln!("direct: no microphone for programs: {error}");
            return answer(false);
        }
    };
    answer(true);
    eprintln!("direct: the viewer's microphone is on");
    while let Err(error) = play(tunnel, voice) {
        eprintln!("direct: the microphone is gone: {error}");
        match reopen(voice) {
            Some(reopened) => tunnel = reopened,
            None => break,
        }
    }
    eprintln!("direct: the viewer's microphone is off");
}

/// Waits until the sound server is back, as after a restart. None once the
/// viewer turned its microphone off.
fn reopen(voice: &Voice) -> Option<Tunnel> {
    while voice.is_on() {
        thread::sleep(REOPEN_DELAY);
        if let Ok(tunnel) = Tunnel::open(|| voice.is_on()) {
            return Some(tunnel);
        }
    }
    None
}

/// Plays the voice until the viewer turns its microphone off. An error when
/// the sound server is gone. The microphone is gone after either.
fn play(mut tunnel: Tunnel, voice: &Voice) -> Result<(), Box<dyn Error>> {
    // What came before the microphone was there is too old.
    voice.take();
    let mut speech = None;
    let mut tick = Instant::now();
    while voice.is_on() {
        tunnel.answer_waiting()?;
        // The next program that records hears nothing of what comes before it.
        let packets = voice.take();
        if tunnel.is_recording() {
            let speech = speech.get_or_insert_with(Speech::new);
            packets.iter().for_each(|packet| speech.add(packet));
            tunnel.write(speech.next_block())?;
        } else {
            speech = None;
        }
        // No block makes up for a tick that was missed: the sound server would
        // be late by that block from then on.
        tick = Instant::now().max(tick + TICK);
        thread::sleep(tick.saturating_duration_since(Instant::now()));
    }
    Ok(())
}

/// The voice at the pace of this computer. NetEq decodes it, makes up what is
/// missing, and plays a little faster or slower to follow the network and the
/// viewer's clock.
struct Speech {
    neteq: NetEq,
    block: AudioFrame,
}

impl Speech {
    /// The number of Opus here. There is no other.
    const OPUS: u8 = 111;

    fn new() -> Self {
        let config = Config {
            max_delay_ms: MOST_DELAY,
            smart_flushing: Some(SmartFlushingConfig {
                target_level_threshold_ms: MOST_LATE,
                ..SmartFlushingConfig::default()
            }),
            ..Config::default()
        };
        let mut neteq = NetEq::builder(config).build();
        // Opus is always called stereo, and comes out as one channel.
        let opus = SdpAudioFormat::new("opus", RATE as i32, 2);
        neteq.register_payload_type(Self::OPUS.into(), &opus);
        Self {
            neteq,
            block: AudioFrame::new(),
        }
    }

    fn add(&mut self, packet: &Packet) {
        let header = RtpHeader {
            payload_type: Self::OPUS,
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

    /// The next 10 ms, which are silent as long as there is no voice.
    fn next_block(&mut self) -> &[i16] {
        if self.neteq.get_audio(&mut self.block, None).is_err() {
            // It still has the block before.
            self.block.mute();
        }
        self.block.data()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::Microphone,
        tunnel::tests::{record, Recorder},
        *,
    };
    use opus_rs::{Application, OpusEncoder};
    use serde_json::Value;
    use std::{f32::consts::TAU, iter, sync::Arc};

    /// How loud the voice of these tests is at its peaks.
    const PEAK: f32 = 8_000.0;
    /// The position of its first packet. It starts again from zero a second
    /// later.
    const FIRST: u32 = u32::MAX - RATE;

    /// A tone in packets of this many samples, a second of it.
    fn voice(samples: usize) -> Vec<Arc<[u8]>> {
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
    fn packet(voice: &[Arc<[u8]>], samples: usize, number: usize) -> Packet {
        Packet {
            number: 65_500 + number as u64,
            position: u64::from(FIRST) + (number * samples) as u64,
            data: voice[number % voice.len()].clone(),
        }
    }

    fn loudness(samples: &[i16]) -> f32 {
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
        microphone.turn(true, Value::Null);
        let received = session.requests.recv().unwrap().voice.unwrap();
        let mut speech = Speech::new();
        let mut late = Vec::new();
        for tick in 0..100 * seconds {
            // The ticks know nothing of the packets.
            let now = 10.0 * tick as f64 + 3.0;
            while let Some((_, number)) = arrivals.next_if(|(at, _)| *at <= now) {
                microphone.play(packet(&voice, samples, number));
            }
            received.take().iter().for_each(|packet| speech.add(packet));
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
            let mut speech = Speech::new();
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

    /// Neither what came while the sound server was gone is played once it is
    /// back, nor what came while no program recorded.
    #[test]
    fn nothing_old_is_played() {
        let (tunnel, mut recorder) = record();
        let (mut microphone, session) = Microphone::new();
        microphone.turn(true, Value::Null);
        let voice = voice(BLOCK);
        let mut numbers = 0..;
        let mut talk = |microphone: &Microphone| {
            for number in numbers.by_ref().take(10) {
                microphone.play(packet(&voice, BLOCK, number));
            }
        };
        talk(&microphone);
        let received = session.requests.recv().unwrap().voice.unwrap();
        thread::scope(|scope| {
            let playing = scope.spawn(move || play(tunnel, &received).unwrap());
            let hears = |recorder: &mut Recorder, sound: bool| {
                let block = || recorder.next_block().unwrap().unwrap();
                let heard: Vec<_> = iter::repeat_with(block).take(10).flatten().collect();
                assert_eq!(loudness(&heard) > 0.0, sound);
            };
            hears(&mut recorder, false);
            talk(&microphone);
            hears(&mut recorder, true);
            recorder.pause(true);
            talk(&microphone);
            while voice.iter().any(|packet| Arc::strong_count(packet) > 1) {
                thread::sleep(TICK);
            }
            recorder.pause(false);
            hears(&mut recorder, false);
            drop(microphone);
            playing.join().unwrap();
        });
    }

    /// A call that turns the microphone off ends a voice that the thread has not
    /// come to yet.
    #[test]
    fn turning_it_off_ends_the_voice_before() {
        let (mut microphone, session) = Microphone::new();
        microphone.turn(true, 1.into());
        microphone.turn(false, 2.into());
        drop(microphone);
        let requests: Vec<_> = session.requests.iter().collect();
        let on = |request: &Request| request.voice.as_ref().map(Voice::is_on);
        assert_eq!(
            requests.iter().map(on).collect::<Vec<_>>(),
            [Some(false), None]
        );
        assert_eq!(requests[1].call, 2);
    }
}
