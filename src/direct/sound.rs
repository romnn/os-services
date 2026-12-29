//! The sound that the computer plays, for a viewer, on a thread of its own:
//! the sound server can be slow or gone, and the network does not wait.
//!
//! The computer's own speakers go on playing. The sound is captured in full
//! quality (`linux`, `macos`, `windows`) and sent in Opus (`encoder`).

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

use encoder::Encoder;
use mio::Waker;
use platform::Capture;
use std::{
    error::Error,
    sync::{mpsc, Arc, Weak},
    thread::{self, Scope},
    time::Duration,
};

/// The samples of a second for each of the two channels. Opus counts in this
/// rate whatever it encodes.
const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// The packets that wait for the network at most. Later ones are dropped, since
/// sound that comes late is worse than a gap.
const MOST_WAITING: usize = 8;
/// How long to wait before the capture is opened again.
const REOPEN_DELAY: Duration = Duration::from_millis(250);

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
pub struct Sound {
    /// Tells the thread that the viewer is there, which `packets` does not
    /// while the computer is silent.
    _viewer: Arc<()>,
    packets: mpsc::Receiver<Packet>,
}

/// The thread's end of a viewer's sound.
pub struct Session {
    #[cfg(target_os = "macos")]
    refusal: Arc<crate::macos::screen_capture::Refusal>,
    viewer: Weak<()>,
    packets: mpsc::SyncSender<Packet>,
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
        let (sender, packets) = mpsc::sync_channel(MOST_WAITING);
        let viewer = Arc::new(());
        let session = Session {
            #[cfg(target_os = "macos")]
            refusal,
            viewer: Arc::downgrade(&viewer),
            packets: sender,
        };
        let sound = Self {
            _viewer: viewer,
            packets,
        };
        (sound, session)
    }

    /// The next packet, if there is one.
    pub fn next(&self) -> Option<Packet> {
        self.packets.try_recv().ok()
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
    let (sessions, heard) = mpsc::channel();
    scope.spawn(|| run(heard, waker));
    Some(Sounds {
        sessions,
        is_available,
    })
}

/// Serves the sessions one after the other. `waker` tells the network of each
/// packet.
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
        let mut last = String::new();
        while !self.abandoned() {
            let Err(error) = self.capture(&mut encoder, waker) else {
                break;
            };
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

    /// Captures what the computer plays until the viewer is gone. An error when
    /// the capture ends before that, as when another output becomes the
    /// default.
    fn capture(&self, encoder: &mut Encoder, waker: &Waker) -> Result<(), Box<dyn Error>> {
        let mut capture = Capture::open(
            #[cfg(target_os = "macos")]
            &self.refusal,
        )?;
        eprintln!("direct: capturing the sound of {}", capture.output());
        encoder.restart();
        let mut samples = Vec::new();
        while !self.abandoned() {
            if !capture.read(&mut samples)? {
                // After a shorter gap the positions stay behind the clock, which
                // does no harm: a viewer only finds lost packets with them.
                samples.clear();
                encoder.restart();
            }
            for packet in encoder.encode(&mut samples)? {
                if self.packets.try_send(packet).is_ok() {
                    let _ = waker.wake();
                }
            }
        }
        Ok(())
    }

    fn abandoned(&self) -> bool {
        #[cfg(target_os = "macos")]
        if self.refusal.reason().is_some() {
            return true;
        }
        self.viewer.strong_count() == 0
    }
}
