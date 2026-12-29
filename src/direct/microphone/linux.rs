//! The sound server makes a microphone, for as long as it is connected (`tunnel`).

mod tunnel;

use super::{Voice, BLOCK, RATE, TICK};
use crate::direct::pulse;
use std::{error::Error, thread, time::Instant};
use tunnel::Tunnel;

/// What someone has to do before programs can hear a viewer, if anything.
pub fn missing() -> Option<&'static str> {
    (!pulse::is_available()).then_some(
        "Programs there cannot hear you, as no sound server answers on that computer. PipeWire \
         and PulseAudio are ones",
    )
}

/// The microphone, which is gone when this drops.
pub struct Output {
    tunnel: Tunnel,
    /// The last tick accounted for, even while no program records.
    tick: Instant,
}

impl Output {
    pub fn open(voice: &Voice) -> Result<Self, Box<dyn Error>> {
        Tunnel::open(voice).map(Self::new)
    }

    fn new(tunnel: Tunnel) -> Self {
        Self {
            tunnel,
            tick: Instant::now(),
        }
    }

    /// Returns the latest tick and the number of blocks due. None while no
    /// program records.
    pub fn wait(&mut self) -> Result<Option<(Instant, usize)>, Box<dyn Error>> {
        thread::sleep((self.tick + TICK).saturating_duration_since(Instant::now()));
        self.tunnel.answer_waiting()?;
        let blocks = blocks_due(&mut self.tick, Instant::now());
        Ok(self.tunnel.is_recording().then_some((self.tick, blocks)))
    }

    pub fn write(&mut self, block: &[i16]) -> Result<(), Box<dyn Error>> {
        self.tunnel.write(block)
    }
}

/// On a late wakeup the previous write and the current one are both due.
/// Count them together so the decoder skips only the ticks before those two.
fn blocks_due(tick: &mut Instant, now: Instant) -> usize {
    let ticks = ((now - *tick).as_millis() / TICK.as_millis()) as u32;
    *tick += TICK * ticks;
    ticks.min(2) as usize
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            play,
            speech::tests::{loudness, packet, voice},
            Microphone, Speech, PATIENCE,
        },
        tunnel::tests::{record, Recorder},
        *,
    };
    use serde_json::Value;
    use std::{iter, sync::Arc, time::Duration};

    #[test]
    fn a_late_wakeup_plays_both_due_blocks_and_keeps_the_third() {
        let start = Instant::now();
        let mut tick = start;
        let tone = voice(BLOCK);
        let packets = || (0..3).map(|n| packet(&tone, BLOCK, n)).collect();
        let mut on_time = Speech::new(start);
        let mut late = Speech::new(start);

        // The wakeup for 10 ms came at 21 ms. Both writes use the same
        // packets as they would have at 10 and 20 ms.
        let blocks = blocks_due(&mut tick, start + Duration::from_millis(21));
        assert_eq!(blocks, 2);
        assert_eq!(tick, start + 2 * TICK);
        late.prepare(tick, blocks, packets());
        on_time.prepare(start + TICK, 1, packets());
        assert_eq!(late.next_block(), on_time.next_block());
        on_time.prepare(start + 2 * TICK, 1, Default::default());
        assert_eq!(late.next_block(), on_time.next_block());

        let blocks = blocks_due(&mut tick, start + 3 * TICK);
        assert_eq!(blocks, 1);
        late.prepare(tick, blocks, Default::default());
        on_time.prepare(start + 3 * TICK, 1, Default::default());
        assert_eq!(late.next_block(), on_time.next_block());
    }

    #[test]
    fn a_long_stall_leaves_only_two_writes_due() {
        let start = Instant::now();
        let mut tick = start;
        assert_eq!(blocks_due(&mut tick, start + 25 * TICK), 2);
        assert_eq!(tick, start + 25 * TICK);
        assert_eq!(blocks_due(&mut tick, start + 26 * TICK), 1);
    }

    #[test]
    fn an_idle_microphone_ends_an_outage_but_opening_alone_does_not() {
        let (mut microphone, session) = Microphone::new();
        microphone.turn(true, true, Value::Null);
        let voice = session.requests.recv().unwrap().voice.unwrap();
        let until = Instant::now() + PATIENCE;
        let mut deadline = Some(until);

        // The sound server disappears before it answers.
        let (tunnel, recorder) = record();
        drop(recorder);
        assert!(play(Output::new(tunnel), &voice, &mut deadline).is_err());
        assert_eq!(deadline, Some(until));

        // It comes back while nobody records, then disappears again.
        let (tunnel, recorder) = record();
        thread::scope(|scope| {
            scope.spawn(recorder.pause_for_one_tick());
            assert!(play(Output::new(tunnel), &voice, &mut deadline).is_err());
        });
        assert_eq!(deadline, None);
    }

    /// Neither what came while the sound server was gone is played once it is
    /// back, nor what came while no program recorded.
    #[test]
    fn nothing_old_is_played() {
        let (tunnel, mut recorder) = record();
        let (mut microphone, session) = Microphone::new();
        microphone.turn(true, true, Value::Null);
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
            let playing = scope.spawn(move || {
                let mut deadline = Some(Instant::now() + PATIENCE);
                play(Output::new(tunnel), &received, &mut deadline).unwrap();
                assert!(deadline.is_none());
            });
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
}
