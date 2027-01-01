//! The sound that the computer plays, for a viewer, on a thread of its own:
//! the sound server can be slow or gone, and the network does not wait.
//!
//! The sound is captured in full quality (`linux`, `macos`, `windows`) and sent in
//! Opus (`encoder`).
//!
//! A Mac silences its speakers while a viewer is connected, when permitted.
//! PipeWire switches both devices with the connection instead (`pipewire`).

mod encoder;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

use crate::video::clock::now_us;
pub(super) use encoder::Encoder;
use mio::Waker;
use platform::Capture;
use std::{
    collections::VecDeque,
    error::Error,
    sync::{mpsc, Arc, Mutex, Weak},
    thread::{self, Scope},
    time::{Duration, Instant},
};

/// The samples of a second for each of the two channels. Opus counts in this
/// rate whatever it encodes.
const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// Keep only the newest packets while the network is busy. A gap is better
/// than sound that comes late.
const MOST_WAITING: usize = 8;
/// How long to wait before the capture is opened again.
const REOPEN_DELAY: Duration = Duration::from_millis(250);
/// The Mac tap delivers samples even when nothing plays.
/// Without them the viewer may be missing sound, so release the speakers.
const STOPPED: Duration = Duration::from_secs(3);

/// The way to the thread that captures the sound.
pub struct Sounds {
    /// The thread serves one viewer after another.
    pub sessions: mpsc::Sender<Session>,
    /// Whether there is something to capture now. The thread finds what comes
    /// later too.
    pub is_available: fn() -> bool,
}

/// The network's end of a viewer's sound. The capture ends once it is
/// dropped.
pub struct Sound(Arc<Mutex<VecDeque<Packet>>>);

/// The thread's end of a viewer's sound.
pub struct Session {
    #[cfg(target_os = "macos")]
    refusal: Arc<crate::macos::screen_capture::Refusal>,
    playback: Weak<Mutex<VecDeque<Packet>>>,
}

/// One encoded packet.
pub struct Packet {
    /// When its first sample was played, in samples of 48 kHz on the clock of
    /// the pictures.
    pub position: u64,
    pub data: Vec<u8>,
}

impl Sound {
    pub fn new(
        #[cfg(target_os = "macos")] refusal: Arc<crate::macos::screen_capture::Refusal>,
    ) -> (Self, Session) {
        let playback = Arc::default();
        let session = Session {
            #[cfg(target_os = "macos")]
            refusal,
            playback: Arc::downgrade(&playback),
        };
        (Self(playback), session)
    }

    /// The next packet, if there is one.
    pub fn next(&self) -> Option<Packet> {
        self.0.lock().unwrap().pop_front()
    }
}

/// Starts the thread that captures the sound. None on a system where the service
/// cannot do that, and then no viewer is offered any.
pub fn start<'scope>(scope: &'scope Scope<'scope, '_>, waker: &'scope Waker) -> Option<Sounds> {
    let is_available = platform::is_available;
    // A sound server can start later, but a macOS stays too old.
    if cfg!(target_os = "macos") && !is_available() {
        return None;
    }
    #[cfg(target_os = "macos")]
    super::permissions::ask_for_the_sound();
    let (sessions, heard) = mpsc::channel();
    scope.spawn(move || run(heard, waker));
    Some(Sounds {
        sessions,
        is_available,
    })
}

/// Serves the sessions one after the other. `waker` tells the network of each
/// batch of packets.
fn run(sessions: mpsc::Receiver<Session>, waker: &Waker) {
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
        let mut silent = cfg!(target_os = "macos");
        let mut last = String::new();
        while self.is_alive() {
            #[cfg(target_os = "macos")]
            let capture = Capture::open(silent, &|| self.is_alive(), &self.refusal);
            #[cfg(not(target_os = "macos"))]
            let capture = Capture::open();
            let capture = capture.inspect(|capture| {
                eprintln!("direct: capturing the sound of {}", capture.output());
                encoder.restart();
            });
            let Err(error) = capture
                .and_then(|mut capture| self.send(&mut capture, silent, &mut encoder, waker))
            else {
                break;
            };
            if !self.is_alive() {
                break;
            }
            if silent {
                // A failed tap can interrupt playback. Try again only when a
                // new capture session starts.
                eprintln!("direct: the speakers play too: {error}");
                silent = false;
                continue;
            }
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

    /// Sends what the computer plays until the session ends. An error when the
    /// capture ends before that, as when another output becomes the default.
    fn send(
        &self,
        capture: &mut Capture,
        silent: bool,
        encoder: &mut Encoder,
        waker: &Waker,
    ) -> Result<(), Box<dyn Error>> {
        let mut samples = Vec::new();
        let mut heard = Instant::now();
        while self.is_alive() {
            let before = samples.len();
            if !capture.read(&mut samples)? {
                // After a shorter gap the positions stay behind the clock, which
                // does no harm: a viewer only finds lost packets with them.
                samples.clear();
                encoder.restart();
            }
            if silent {
                if samples.len() > before {
                    heard = Instant::now();
                } else if heard.elapsed() >= STOPPED {
                    return Err("the capture stopped delivering sound".into());
                }
            }
            self.encode(encoder, &mut samples, waker)?;
        }
        Ok(())
    }

    pub(super) fn encode(
        &self,
        encoder: &mut Encoder,
        samples: &mut Vec<f32>,
        waker: &Waker,
    ) -> Result<(), &'static str> {
        let packets = encoder.encode(samples, now_us())?;
        if !packets.is_empty() {
            self.queue(packets);
            let _ = waker.wake();
        }
        Ok(())
    }

    fn queue(&self, packets: Vec<Packet>) {
        let Some(playback) = self.playback.upgrade() else {
            return;
        };
        let mut playback = playback.lock().unwrap();
        for packet in packets {
            if playback.len() == MOST_WAITING {
                playback.pop_front();
            }
            playback.push_back(packet);
        }
    }

    /// False once the viewer leaves, goes silent or the user stops sharing.
    pub fn is_alive(&self) -> bool {
        #[cfg(target_os = "macos")]
        if self.refusal.reason().is_some() {
            return false;
        }
        self.playback.strong_count() > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn after_a_stall_the_network_gets_the_newest_packets_in_order() {
        let (sound, session) = Sound::new(
            #[cfg(target_os = "macos")]
            Arc::default(),
        );
        let batch = |positions: std::ops::Range<u64>| {
            positions
                .map(|position| Packet {
                    position,
                    data: Vec::new(),
                })
                .collect()
        };
        let limit = MOST_WAITING as u64;
        session.queue(batch(0..limit));
        session.queue(batch(limit..limit + 3));
        let waiting = std::iter::from_fn(|| sound.next().map(|packet| packet.position));
        assert!(waiting.eq(3..limit + 3));
    }
}
