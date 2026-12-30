//! A viewer holds the microphone even while it sends no voice. The graph
//! asks for blocks, so a change of voice needs no new device or timer.

use super::{News, Request, Session, Speech, Voice, BLOCK, PATIENCE};
use mio::Waker;
use std::time::Instant;

pub struct Input {
    session: Session,
    voice: Option<Voice>,
    speech: Option<Speech>,
    last: Instant,
}

const MISSING: &str =
    "The PipeWire microphone is unavailable. Check that OS Services and PipeWire are running on that computer.";

impl Input {
    pub fn new(session: Session) -> Self {
        Self {
            session,
            voice: None,
            speech: None,
            last: Instant::now(),
        }
    }

    fn tell(&self, news: News, waker: &Waker) {
        let _ = self.session.news.send(news);
        let _ = waker.wake();
    }

    pub fn update(&mut self, ready: bool, waker: &Waker) -> Option<&[i16]> {
        while let Ok(Request { call, voice }) = self.session.requests.try_recv() {
            self.speech = None;
            let result = if ready || voice.is_none() {
                self.voice = voice;
                Ok(())
            } else {
                Err(MISSING.into())
            };
            self.tell(News::Answer { call, result }, waker);
        }
        if ready {
            self.last = Instant::now();
            self.block()
        } else {
            self.speech = None;
            if let Some(voice) = &self.voice {
                voice.take();
            }
            if let Some(voice) = self
                .voice
                .take_if(|v| v.can_end && self.last.elapsed() >= PATIENCE)
            {
                self.tell(
                    News::Ended {
                        voice,
                        reason: MISSING.into(),
                    },
                    waker,
                );
            }
            None
        }
    }

    fn block(&mut self) -> Option<&[i16]> {
        let voice = self.voice.as_ref()?;
        let packets = voice.take()?;
        let now = Instant::now();
        let speech = self.speech.get_or_insert_with(|| Speech::new(now));
        speech.prepare(now, 1, packets);
        let block = speech.next_block();
        debug_assert_eq!(block.len(), BLOCK);
        voice.is_on().then_some(block)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::microphone::{
        speech::tests::{packet, voice},
        Microphone,
    };
    use mio::{Poll, Token};
    use serde_json::Value;

    #[test]
    fn turning_off_discards_the_decoder_and_the_pending_words() {
        let poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(0)).unwrap();
        let (mut mic, session) = Microphone::new();
        let mut input = Input::new(session);
        assert!(input.block().is_none());
        let tone = voice(BLOCK);
        mic.turn(true, true, Value::Null);
        input.update(true, &waker);
        for n in 0..10 {
            mic.play(packet(&tone, BLOCK, n));
        }
        assert!((0..8).any(|_| input.block().unwrap().iter().any(|&s| s != 0)));
        mic.turn(false, true, Value::Null);
        assert!(input.block().is_none());
        mic.turn(true, true, Value::Null);
        input.update(true, &waker);
        assert!(input.block().unwrap().iter().all(|&s| s == 0));
    }
}
