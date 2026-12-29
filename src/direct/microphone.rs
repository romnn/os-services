//! The viewer's voice, as a microphone for the programs of this computer. They
//! hear it only while the viewer has its microphone on, and a thread of its own
//! serves it: the sound system can be slow or gone, and the network does not wait.
//!
//! Each system has a [`platform::Output`], which programs record from:
//!
//! - Native PulseAudio makes a temporary microphone (`linux`). PipeWire
//!   already owns one and clocks the voice itself (`pipewire`).
//! - macOS and Windows take one only from a driver that an administrator
//!   installed, so it plays into that (`macos`, `windows`).
//!
//! The output says when it takes more of the voice. If its clock falls behind,
//! [`Speech`] skips what would keep the viewer late.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
pub(super) mod pipewire;
mod speech;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

#[cfg(target_os = "macos")]
pub use macos::{driver, local::Local, RoomExclusion};
use mio::Waker;
use platform::Output;
use serde_json::Value;
use speech::Speech;
use std::{
    collections::VecDeque,
    error::Error,
    mem,
    sync::{mpsc, Arc, Mutex, Weak},
    thread::{self, Scope},
    time::{Duration, Instant},
};

/// The samples of a second, on the one channel that a voice has.
const RATE: u32 = 48_000;
/// The samples of a block, which is 10 ms.
pub(super) const BLOCK: usize = RATE as usize / 100;
const TICK: Duration = Duration::from_millis(10);
/// Windows takes a block each period. Keep one more for a late wakeup,
/// even if the shared engine allocated room for much more.
#[cfg(any(windows, test))]
const WINDOWS_BUFFER: usize = 2 * BLOCK;

#[cfg(any(windows, test))]
fn windows_blocks(padding: usize) -> usize {
    WINDOWS_BUFFER.saturating_sub(padding) / BLOCK
}

/// How long to wait before the output is opened again.
const REOPEN_DELAY: Duration = Duration::from_millis(250);
/// How long the output can be gone, as while the sound system starts anew, before the
/// viewer hears why programs do not hear it any more.
const PATIENCE: Duration = Duration::from_secs(5);
/// The packets that wait for the thread at most, half a second of them: the
/// sound server has no longer for an answer. After that the oldest go, as only
/// the newest are still worth hearing.
const MOST_WAITING: usize = 50;

/// The way to the thread that serves the microphone.
pub struct Microphones {
    /// The thread serves one viewer after another.
    pub sessions: mpsc::Sender<Session>,
    /// What someone has to do before programs can hear a viewer. None when they
    /// can now.
    pub missing: fn() -> Option<&'static str>,
}

/// The network's end of a viewer's microphone, which is off at first.
pub struct Microphone {
    requests: mpsc::Sender<Request>,
    news: mpsc::Receiver<News>,
    /// What waits for the thread while it is on. Programs hear nothing any more
    /// once this is dropped.
    waiting: Option<Arc<Mutex<VecDeque<Packet>>>>,
}

/// What the viewer hears of its microphone.
pub enum News {
    /// The answer to the call with this ID, and why it was not done, if so.
    Answer {
        call: Value,
        result: Result<(), String>,
    },
    /// Programs do not hear this voice any more, although nobody turned it off.
    Ended { voice: Voice, reason: String },
}

/// The thread's end.
pub struct Session {
    requests: mpsc::Receiver<Request>,
    news: mpsc::Sender<News>,
}

/// To turn the microphone on, with this voice, or off. The thread carries one
/// out after the other, so the voice of the one before has ended by then.
struct Request {
    call: Value,
    voice: Option<Voice>,
}

/// The viewer's voice since it turned its microphone on, until it turns it off or is
/// gone.
#[derive(Clone)]
pub struct Voice {
    waiting: Weak<Mutex<VecDeque<Packet>>>,
    /// Whether the viewer knows when the service ends the voice.
    can_end: bool,
    #[cfg(target_os = "macos")]
    lost_screen: Arc<std::sync::atomic::AtomicBool>,
}

/// One packet of Opus. They come as the network has them: out of order, some
/// twice and some never.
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
        let (sender, news) = mpsc::channel();
        let microphone = Self {
            requests,
            news,
            waiting: None,
        };
        let session = Session {
            requests: wanted,
            news: sender,
        };
        (microphone, session)
    }

    /// Turns it on or off, which answers the viewer's `call`.
    pub fn turn(&mut self, on: bool, notify_ended: bool, call: Value) {
        // Ends the voice before, which nothing plays any more from here on.
        self.waiting = on.then(Arc::default);
        let voice = self.waiting.as_ref().map(|waiting| Voice {
            waiting: Arc::downgrade(waiting),
            can_end: notify_ended,
            #[cfg(target_os = "macos")]
            lost_screen: Arc::default(),
        });
        let _ = self.requests.send(Request { call, voice });
    }

    /// The next that the viewer has to hear, if there is something.
    pub fn news(&mut self) -> Option<News> {
        loop {
            let news = self.news.try_recv().ok()?;
            if let News::Ended { voice, .. } = &news {
                // The viewer turned it off meanwhile, and maybe on again.
                if !voice.is_on() {
                    continue;
                }
                self.waiting = None;
            }
            return Some(news);
        }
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

impl Voice {
    pub(super) fn is_on(&self) -> bool {
        self.waiting.strong_count() > 0
    }

    fn still_wanted(&self) -> Result<(), &'static str> {
        self.is_on().then_some(()).ok_or("the viewer turned it off")
    }

    /// The packets that came since the last time. None once it has ended.
    fn take(&self) -> Option<VecDeque<Packet>> {
        let waiting = self.waiting.upgrade()?;
        let packets = mem::take(&mut *waiting.lock().unwrap());
        Some(packets)
    }
}

/// Starts the thread that serves the microphone.
pub fn start<'scope>(scope: &'scope Scope<'scope, '_>, waker: &'scope Waker) -> Microphones {
    let (sessions, wanted) = mpsc::channel();
    scope.spawn(|| run(wanted, waker));
    Microphones {
        sessions,
        missing: platform::missing,
    }
}

/// Serves the viewers one after the other. `waker` tells the network of what there is
/// for the viewer.
fn run(sessions: mpsc::Receiver<Session>, waker: &Waker) {
    for Session { requests, news } in sessions {
        let tell = |what| {
            // The viewer can be gone by now.
            let _ = news.send(what);
            let _ = waker.wake();
        };
        for Request { call, voice } in requests {
            let answer = |result| tell(News::Answer { call, result });
            match voice {
                Some(voice) => {
                    if let Err(reason) = give(&voice, answer) {
                        tell(News::Ended { voice, reason });
                    }
                }
                None => answer(Ok(())),
            }
        }
    }
}

/// Gives programs the voice until the viewer turns its microphone off. Says with
/// `answer` whether they have it, and returns why they lost it, if they did.
fn give(voice: &Voice, answer: impl FnOnce(Result<(), String>)) -> Result<(), String> {
    if !voice.is_on() {
        answer(Ok(()));
        return Ok(());
    }
    let output = match Output::open(voice) {
        Ok(output) => output,
        Err(error) => {
            eprintln!("direct: no microphone for programs: {error}");
            answer(Err(error.to_string()));
            return Ok(());
        }
    };
    answer(Ok(()));
    eprintln!("direct: the viewer's microphone is on");
    let mut deadline = None;
    let mut result = play(output, voice, &mut deadline);
    while let Err(error) = result {
        // A change of user ends this voice even if the driver comes back.
        #[cfg(target_os = "macos")]
        voice.check_screen()?;
        let until = deadline.get_or_insert_with(|| {
            eprintln!("direct: the microphone is gone: {error}");
            Instant::now() + PATIENCE
        });
        if voice.can_end && Instant::now() >= *until {
            return Err(error.to_string());
        }
        thread::sleep(REOPEN_DELAY);
        if !voice.is_on() {
            break;
        }
        result = Output::open(voice).and_then(|output| play(output, voice, &mut deadline));
    }
    eprintln!("direct: the viewer's microphone is off");
    Ok(())
}

/// Plays the voice until the viewer turns its microphone off or the output is gone.
fn play(
    mut output: Output,
    voice: &Voice,
    deadline: &mut Option<Instant>,
) -> Result<(), Box<dyn Error>> {
    // What came before the output was there is too old.
    voice.take();
    let mut speech = None;
    loop {
        let wanted = output.wait()?;
        // It can have ended during that wait.
        let Some(packets) = voice.take() else {
            return Ok(());
        };
        // An idle microphone is working. The next program that records hears
        // nothing of what came before it.
        let Some((now, blocks)) = wanted else {
            *deadline = None;
            speech = None;
            continue;
        };
        // The first batch fills an empty queue. Only the next one shows that the
        // driver took some of it.
        if speech.is_some() {
            *deadline = None;
        }
        let speech = speech.get_or_insert_with(|| Speech::new(now));
        speech.prepare(now, blocks, packets);
        for _ in 0..blocks {
            let block = speech.next_block();
            if !voice.is_on() {
                return Ok(());
            }
            #[cfg(target_os = "macos")]
            voice.check_screen()?;
            output.write(block)?;
        }
    }
}

#[cfg(test)]
impl Session {
    pub fn accept_voice(&self) -> Voice {
        let Request { call, voice } = self.requests.recv_timeout(PATIENCE).unwrap();
        let _ = self.news.send(News::Answer {
            call,
            result: Ok(()),
        });
        voice.unwrap()
    }

    /// Turns the microphone on, and loses it at once for this `reason`.
    pub fn lose(&self, reason: &str) {
        let voice = self.accept_voice();
        assert!(voice.can_end);
        self.news
            .send(News::Ended {
                voice,
                reason: reason.into(),
            })
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_its_thread_there_is_no_microphone() {
        let microphones = Microphones {
            sessions: mpsc::channel().0,
            missing: || None,
        };
        assert!(microphones.open().is_none());
    }

    /// A viewer that ignores the notification keeps recording through the outage.
    #[test]
    fn only_a_new_viewer_can_be_told_to_stop() {
        let (mut microphone, session) = Microphone::new();
        for notify in [false, true] {
            microphone.turn(true, notify, Value::Null);
            let voice = session.requests.recv().unwrap().voice.unwrap();
            assert_eq!(voice.can_end, notify);
        }
    }

    /// What ended an old voice says nothing of the one that the viewer has now.
    #[test]
    fn only_the_voice_of_now_is_said_to_have_ended() {
        let (mut microphone, session) = Microphone::new();
        for is_turned_on_again in [false, true] {
            microphone.turn(true, true, 1.into());
            session.lose("the driver is gone");
            if is_turned_on_again {
                microphone.turn(true, true, 2.into());
            }
            assert!(matches!(microphone.news(), Some(News::Answer { .. })));
            let ended = matches!(microphone.news(), Some(News::Ended { .. }));
            assert_eq!(ended, !is_turned_on_again);
            assert_eq!(microphone.waiting.is_some(), is_turned_on_again);
        }
    }

    /// A call that turns the microphone off ends a voice that the thread has not
    /// come to yet.
    #[test]
    fn turning_it_off_ends_the_voice_before() {
        let (mut microphone, session) = Microphone::new();
        microphone.turn(true, true, 1.into());
        microphone.turn(false, false, 2.into());
        let cancelled = session.requests.recv().unwrap().voice.unwrap();
        assert!(!cancelled.is_on());
        give(&cancelled, |answer| answer.unwrap()).unwrap();
        let off = session.requests.recv().unwrap();
        assert!(off.voice.is_none());
        assert_eq!(off.call, 2);
    }
}
