//! The sound that the computer plays, for a viewer, on a thread of its own:
//! the sound server can be slow or gone, and the network does not wait.
//!
//! The sound is captured in full quality (`linux`, `macos`, `windows`) and sent in
//! Opus (`encoder`).
//!
//! A Mac can silence its speakers while the viewer holds the sound. The viewer
//! learns if the speakers play too. PipeWire switches both devices with the
//! audio session instead (`pipewire`).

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
pub struct Sound(Arc<Mutex<Playback>>);

#[derive(Default)]
struct Playback {
    played: bool,
    speakers: Option<bool>,
    packets: VecDeque<Packet>,
}

/// The thread's end of a viewer's sound.
pub struct Session {
    #[cfg(target_os = "macos")]
    refusal: Arc<crate::macos::screen_capture::Refusal>,
    playback: Weak<Mutex<Playback>>,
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

    /// Whether the viewer plays it, so that the speakers here can be silent.
    pub fn set_played(&self, played: bool) {
        self.0.lock().unwrap().played = played;
    }

    /// The result of taking the speakers, also if the capture later fails.
    pub fn speakers(&self) -> Option<bool> {
        self.0.lock().unwrap().speakers.take()
    }

    /// The next packet, if there is one.
    pub fn next(&self) -> Option<Packet> {
        self.0.lock().unwrap().packets.pop_front()
    }
}

/// Starts the thread that captures the sound. None on a system where the service
/// cannot do that, and then no viewer is offered any.
pub fn start<'scope>(
    scope: &'scope Scope<'scope, '_>,
    waker: &'scope Waker,
    keep_speakers_on: bool,
) -> Option<Sounds> {
    let is_available = platform::is_available;
    // A sound server can start later, but a macOS stays too old.
    if cfg!(target_os = "macos") && !is_available() {
        return None;
    }
    #[cfg(target_os = "macos")]
    if !keep_speakers_on {
        super::permissions::ask_for_the_sound();
    }
    let (sessions, heard) = mpsc::channel();
    scope.spawn(move || run(heard, waker, keep_speakers_on));
    Some(Sounds {
        sessions,
        is_available,
    })
}

/// Serves the sessions one after the other. `waker` tells the network of each
/// batch of packets.
fn run(sessions: mpsc::Receiver<Session>, waker: &Waker, keep_speakers_on: bool) {
    for session in sessions {
        #[cfg(target_os = "macos")]
        let open =
            |silent, wanted: &dyn Fn() -> bool| Capture::open(silent, wanted, &session.refusal);
        #[cfg(not(target_os = "macos"))]
        let open = Capture::open;
        if let Err(error) = session.serve(waker, keep_speakers_on, open) {
            eprintln!("direct: the sound ended: {error}");
            session.report_speakers(true, waker);
        }
    }
}

impl Session {
    /// Captures the sound until the viewer is gone, and starts over whenever
    /// a capture ends.
    fn serve(
        &self,
        waker: &Waker,
        keep_speakers_on: bool,
        mut open: impl FnMut(bool, &dyn Fn() -> bool) -> Result<Capture, Box<dyn Error>>,
    ) -> Result<(), &'static str> {
        let mut encoder = Encoder::new()?;
        let mut can_silence = cfg!(target_os = "macos") && !keep_speakers_on;
        if !can_silence {
            self.report_speakers(true, waker);
        }
        let mut last = String::new();
        // Keep the ordinary recording until the other one actually starts.
        // A missing permission or an unsuitable sound server costs no restart.
        let mut ordinary = None;
        let silence = |allowed| self.played().map(|played| allowed && played);
        while let Some(silent) = silence(can_silence) {
            let wanted = || silence(can_silence) == Some(silent);
            let resume = if silent { None } else { ordinary.take() };
            let recording = match resume {
                Some(recording) => Ok(recording),
                None => open(silent, &wanted).map(|capture| {
                    drop(ordinary.take());
                    eprintln!("direct: capturing the sound of {}", capture.output());
                    if silent {
                        self.report_speakers(false, waker);
                    }
                    encoder.restart();
                    (capture, Vec::new())
                }),
            };
            let captured = recording
                .and_then(|recording| self.send(recording, silent, &wanted, &mut encoder, waker));
            let error = match captured {
                Ok(recording) => {
                    ordinary = (!silent).then_some(recording);
                    continue;
                }
                Err(error) => error,
            };
            if !wanted() {
                continue;
            }
            if silent {
                // A failed switch can interrupt playback.
                // Try again only when a new capture session starts.
                eprintln!("direct: the speakers play too: {error}");
                self.report_speakers(true, waker);
                can_silence = false;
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

    /// Sends what the computer plays while it is `wanted`. An error when the
    /// capture ends before that, as when another output becomes the default.
    fn send(
        &self,
        (mut capture, mut samples): (Capture, Vec<f32>),
        silent: bool,
        wanted: &dyn Fn() -> bool,
        encoder: &mut Encoder,
        waker: &Waker,
    ) -> Result<(Capture, Vec<f32>), Box<dyn Error>> {
        let mut heard = Instant::now();
        while wanted() {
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
        Ok((capture, samples))
    }

    pub(super) fn encode(
        &self,
        encoder: &mut Encoder,
        samples: &mut Vec<f32>,
        waker: &Waker,
    ) -> Result<(), &'static str> {
        let packets = encoder.encode(samples)?;
        if !packets.is_empty() {
            self.queue(packets);
            let _ = waker.wake();
        }
        Ok(())
    }

    pub fn report_speakers(&self, playing: bool, waker: &Waker) {
        if let Some(playback) = self.playback.upgrade() {
            playback.lock().unwrap().speakers = Some(playing);
            let _ = waker.wake();
        }
    }

    fn queue(&self, packets: Vec<Packet>) {
        let Some(playback) = self.playback.upgrade() else {
            return;
        };
        let mut playback = playback.lock().unwrap();
        for packet in packets {
            if playback.packets.len() == MOST_WAITING {
                playback.packets.pop_front();
            }
            playback.packets.push_back(packet);
        }
    }

    /// None when the viewer leaves or the user stops sharing.
    pub fn played(&self) -> Option<bool> {
        #[cfg(target_os = "macos")]
        if self.refusal.reason().is_some() {
            return None;
        }
        Some(self.playback.upgrade()?.lock().unwrap().played)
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
