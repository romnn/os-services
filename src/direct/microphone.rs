//! The viewer's voice, as a microphone for the programs of this computer. They
//! hear it only while the viewer has its microphone on, and a thread of its own
//! serves it: the sound system can be slow or gone, and the network does not wait.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
pub(super) mod pipewire;
#[cfg(unix)]
mod speech;
pub mod trial;

#[cfg(target_os = "macos")]
pub use macos::{driver, local::Local};
use mio::Waker;
use serde_json::Value;
#[cfg(target_os = "macos")]
use std::thread::Thread;
use std::{
    collections::VecDeque,
    sync::{mpsc, Arc, Mutex, Weak},
    thread::Scope,
    time::Duration,
};
#[cfg(unix)]
use {speech::Speech, std::mem};

/// The samples of a second, on the one channel that a voice has.
#[cfg(unix)]
const RATE: u32 = 48_000;
/// The samples of a block, which is 10 ms.
#[cfg(unix)]
pub(super) const BLOCK: usize = RATE as usize / 100;
#[cfg(unix)]
const TICK: Duration = Duration::from_millis(10);

/// How long to wait before the output is opened again.
#[cfg(target_os = "macos")]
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
    /// The macOS thread serves one viewer after another.
    pub sessions: Option<mpsc::Sender<Session>>,
    #[cfg(target_os = "macos")]
    pub worker: Thread,
    /// What someone has to do before programs can hear a viewer. None when they
    /// can now.
    pub missing: fn() -> Option<&'static str>,
}

/// The network's end of a viewer's microphone, which is off at first.
pub struct Microphone {
    requests: mpsc::Sender<Request>,
    #[cfg(target_os = "macos")]
    worker: WakeWorker,
    news: mpsc::Receiver<News>,
    /// What waits for the thread while it is on. Programs hear nothing any more
    /// once this is dropped.
    waiting: Option<Active>,
    /// Requests sent to the thread whose answers have not been read yet.
    pending: usize,
}

struct Active {
    packets: Arc<Mutex<VecDeque<Packet>>>,
    notify_ended: bool,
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

#[cfg(target_os = "macos")]
struct WakeWorker(Thread);

#[cfg(target_os = "macos")]
impl Drop for WakeWorker {
    fn drop(&mut self) {
        // The sender has already dropped, so the worker sees the disconnect.
        self.0.unpark();
    }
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
        let (microphone, session) = Microphone::channel(
            #[cfg(target_os = "macos")]
            self.worker.clone(),
        );
        if self.sessions.as_ref()?.send(session).is_err() {
            eprintln!("direct: no microphone for this viewer: its thread is gone");
            return None;
        }
        Some(microphone)
    }
}

impl Microphone {
    #[cfg(any(target_os = "linux", test))]
    pub fn new() -> (Self, Session) {
        Self::channel(
            #[cfg(target_os = "macos")]
            std::thread::current(),
        )
    }

    fn channel(#[cfg(target_os = "macos")] worker: Thread) -> (Self, Session) {
        let (requests, wanted) = mpsc::channel();
        let (sender, news) = mpsc::channel();
        let microphone = Self {
            requests,
            #[cfg(target_os = "macos")]
            worker: WakeWorker(worker),
            news,
            waiting: None,
            pending: 0,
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
        self.waiting = on.then(|| Active {
            packets: Arc::default(),
            notify_ended,
        });
        let voice = self.waiting.as_ref().map(|active| Voice {
            waiting: Arc::downgrade(&active.packets),
            can_end: notify_ended,
        });
        self.pending += 1;
        let _ = self.requests.send(Request { call, voice });
        #[cfg(target_os = "macos")]
        self.worker.0.unpark();
    }

    /// Whether an active voice asked to hear if the service ends it.
    pub fn notifies_ended(&self) -> bool {
        self.waiting
            .as_ref()
            .is_some_and(|active| active.notify_ended)
    }

    /// The next that the viewer has to hear, if there is something.
    pub fn news(&mut self) -> Option<News> {
        loop {
            let news = self.news.try_recv().ok()?;
            match &news {
                News::Answer { result, .. } => {
                    self.pending = self.pending.saturating_sub(1);
                    if self.pending == 0 && result.is_err() {
                        self.waiting = None;
                    }
                }
                News::Ended { voice, .. } => {
                    // The viewer turned it off meanwhile, and maybe on again.
                    if !voice.is_on() {
                        continue;
                    }
                    self.waiting = None;
                }
            }
            return Some(news);
        }
    }

    /// Hands on a packet of the voice, while the microphone is on.
    pub fn play(&self, packet: Packet) {
        if let Some(active) = &self.waiting {
            let mut waiting = active.packets.lock().unwrap();
            trial::note(format!("arrived {} {}", packet.number, waiting.len()));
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

    /// The packets that came since the last time. None once it has ended.
    #[cfg(unix)]
    fn take(&self) -> Option<VecDeque<Packet>> {
        let waiting = self.waiting.upgrade()?;
        let packets = mem::take(&mut *waiting.lock().unwrap());
        Some(packets)
    }
}

#[cfg(any(target_os = "linux", windows))]
pub fn start<'scope>(_: &'scope Scope<'scope, '_>, _: &'scope Waker) -> Microphones {
    Microphones {
        sessions: None,
        #[cfg(target_os = "linux")]
        missing: linux::missing,
        #[cfg(windows)]
        missing: || Some("Microphone input from the viewer is not supported on Windows"),
    }
}

/// Starts the thread that serves the microphone.
#[cfg(target_os = "macos")]
pub fn start<'scope>(scope: &'scope Scope<'scope, '_>, waker: &'scope Waker) -> Microphones {
    let (sessions, wanted) = mpsc::channel();
    let worker = scope.spawn(|| {
        for session in wanted {
            macos::serve(session, waker);
        }
    });
    Microphones {
        sessions: Some(sessions),
        worker: worker.thread().clone(),
        missing: macos::missing,
    }
}

#[cfg(test)]
impl Session {
    /// Answers the next request with `Ok(())` and returns its voice.
    pub fn accept(&self) -> Voice {
        let Request { call, voice } = self.requests.recv_timeout(PATIENCE).unwrap();
        let voice = voice.unwrap();
        assert!(voice.can_end);
        self.news
            .send(News::Answer {
                call,
                result: Ok(()),
            })
            .unwrap();
        voice
    }

    /// Turns the microphone on, and loses it at once for this `reason`.
    pub fn lose(&self, reason: &str) {
        let voice = self.accept();
        let reason = reason.into();
        self.news.send(News::Ended { voice, reason }).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_its_thread_there_is_no_microphone() {
        let microphones = Microphones {
            sessions: Some(mpsc::channel().0),
            #[cfg(target_os = "macos")]
            worker: std::thread::current(),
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
            assert_eq!(microphone.notifies_ended(), notify);
        }
        // A failing answer clears the active voice only when no newer request follows.
        session
            .news
            .send(News::Answer {
                call: Value::Null,
                result: Err("no driver".into()),
            })
            .unwrap();
        assert!(matches!(
            microphone.news(),
            Some(News::Answer { result: Err(_), .. })
        ));
        assert!(microphone.notifies_ended());
        session
            .news
            .send(News::Answer {
                call: Value::Null,
                result: Err("no driver".into()),
            })
            .unwrap();
        assert!(matches!(
            microphone.news(),
            Some(News::Answer { result: Err(_), .. })
        ));
        assert!(!microphone.notifies_ended());
        assert!(microphone.waiting.is_none());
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
            assert_eq!(microphone.notifies_ended(), is_turned_on_again);
        }
    }
}
