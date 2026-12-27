//! The viewer's voice, as a microphone for the programs of this computer. It
//! is there only while the viewer has its microphone on, and a thread of its
//! own serves it: the sound server can be slow or gone, and the network does
//! not wait.

#[cfg(not(target_os = "linux"))]
mod absent;
#[cfg(target_os = "linux")]
mod linux;

#[cfg(not(target_os = "linux"))]
use absent as platform;
#[cfg(target_os = "linux")]
use linux as platform;

/// Starts the thread. None on a system where the service cannot add a
/// microphone, and then no viewer is offered it.
pub use platform::start;
use serde_json::Value;
use std::{
    collections::VecDeque,
    mem,
    sync::{mpsc, Arc, Mutex, Weak},
};

/// The packets that wait for the thread at most, half a second of them: the
/// sound server has no longer for an answer. After that the oldest go, as only
/// the newest are still worth hearing.
const MOST_WAITING: usize = 50;

/// The way to the thread that serves the microphone.
pub struct Microphones {
    /// The thread serves one viewer after another.
    pub sessions: mpsc::Sender<Session>,
    /// Whether there is a sound server to add a microphone to now.
    pub is_available: fn() -> bool,
}

/// The network's end of a viewer's microphone, which is off at first.
pub struct Microphone {
    requests: mpsc::Sender<Request>,
    answers: mpsc::Receiver<Answer>,
    /// What waits for the thread while it is on. Programs hear nothing any more
    /// once this is dropped.
    waiting: Option<Arc<Mutex<VecDeque<Packet>>>>,
}

/// The answer to one of the viewer's calls.
pub struct Answer {
    /// The ID of the call.
    pub call: Value,
    /// Whether it was done.
    pub done: bool,
}

/// The thread's end.
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "no thread serves a microphone here")
)]
pub struct Session {
    requests: mpsc::Receiver<Request>,
    answers: mpsc::Sender<Answer>,
}

/// To turn the microphone on, with this voice, or off. The thread carries one
/// out after the other, so the voice of the one before has ended by then.
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "no thread serves a microphone here")
)]
struct Request {
    call: Value,
    voice: Option<Voice>,
}

struct Voice(Weak<Mutex<VecDeque<Packet>>>);

/// One packet of Opus. They come as the network has them: out of order, some
/// twice and some never.
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "no thread serves a microphone here")
)]
pub struct Packet {
    /// How many the viewer sent before it.
    pub number: u64,
    /// The place of its first sample in the viewer's recording, in samples of
    /// 48 kHz.
    pub position: u64,
    pub data: Arc<[u8]>,
}

impl Microphones {
    /// The microphone of a viewer. None when the thread is gone, and then the
    /// viewer is offered none.
    pub fn open(&self) -> Option<Microphone> {
        let (microphone, session) = Microphone::new();
        if self.sessions.send(session).is_err() {
            eprintln!("direct: no microphone for this viewer: its thread is gone");
            return None;
        }
        Some(microphone)
    }
}

impl Microphone {
    pub fn new() -> (Self, Session) {
        let (requests, wanted) = mpsc::channel();
        let (sender, answers) = mpsc::channel();
        let microphone = Self {
            requests,
            answers,
            waiting: None,
        };
        let session = Session {
            requests: wanted,
            answers: sender,
        };
        (microphone, session)
    }

    /// Turns it on or off, which answers the viewer's `call`.
    pub fn turn(&mut self, on: bool, call: Value) {
        // This ends the voice before at once, with what still waits of it.
        self.waiting = on.then(Arc::default);
        let voice = self.waiting.as_ref().map(Arc::downgrade).map(Voice);
        let _ = self.requests.send(Request { call, voice });
    }

    /// The next answer to a call, if there is one.
    pub fn answer(&self) -> Option<Answer> {
        self.answers.try_recv().ok()
    }

    /// Hands on a packet of the voice, while the microphone is on.
    pub fn play(&self, packet: Packet) {
        if let Some(waiting) = &self.waiting {
            let mut waiting = waiting.lock().unwrap();
            if waiting.len() == MOST_WAITING {
                waiting.pop_front();
            }
            waiting.push_back(packet);
        }
    }
}

#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "no thread serves a microphone here")
)]
impl Voice {
    fn is_on(&self) -> bool {
        self.0.strong_count() > 0
    }

    /// The packets that came since the last time.
    fn take(&self) -> VecDeque<Packet> {
        let waiting = self.0.upgrade();
        waiting.map_or_else(VecDeque::new, |waiting| {
            mem::take(&mut *waiting.lock().unwrap())
        })
    }
}
