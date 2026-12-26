//! The sound that the computer plays, for a viewer, on a thread of its own:
//! the sound server can be slow or gone, and the network does not wait.
//!
//! The computer's own speakers go on playing. The sound is captured in full
//! quality and sent in Opus.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;

/// Starts the thread that captures the sound. None on a system where the service
/// cannot do that, and then no viewer is offered any.
pub use platform::start;
use std::sync::{mpsc, Arc, Weak};

/// The packets that wait for the network at most. Later ones are dropped, since
/// sound that comes late is worse than a gap.
const MOST_WAITING: usize = 8;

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
#[cfg_attr(
    target_os = "macos",
    expect(dead_code, reason = "no thread serves the sound of a Mac yet")
)]
pub struct Session {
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
    pub fn new() -> (Self, Session) {
        let (sender, packets) = mpsc::sync_channel(MOST_WAITING);
        let viewer = Arc::new(());
        let session = Session {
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
