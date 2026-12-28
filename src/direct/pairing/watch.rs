//! Looks again and again whether the connected viewer is still known, on a thread
//! of its own: the disk can be slow, and the network does not wait.

use super::{Guest, Store};
use mio::Waker;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};

/// The time between two looks.
const LOOK: Duration = Duration::from_secs(1);

/// The network's end. Nobody looks any more once it is dropped.
pub struct Watch {
    removed: Arc<AtomicBool>,
    _viewer: mpsc::Sender<()>,
}

/// The thread's end.
pub struct Session {
    guest: Guest,
    removed: Arc<AtomicBool>,
    viewer: mpsc::Receiver<()>,
}

impl Watch {
    pub fn new(guest: Guest) -> (Self, Session) {
        let removed = Arc::new(AtomicBool::new(false));
        let (sender, viewer) = mpsc::channel();
        let watch = Self {
            removed: removed.clone(),
            _viewer: sender,
        };
        let session = Session {
            guest,
            removed,
            viewer,
        };
        (watch, session)
    }

    /// Whether the viewer may no longer be here.
    pub fn is_removed(&self) -> bool {
        self.removed.load(Ordering::Relaxed)
    }
}

/// Serves the sessions one after the other. `waker` tells the network when one is
/// over.
pub fn run(sessions: mpsc::Receiver<Session>, store: &Store, waker: &Waker) {
    for session in sessions {
        let Session {
            mut guest,
            removed,
            viewer,
        } = session;
        // It ends early when the viewer leaves.
        while viewer.recv_timeout(LOOK) == Err(mpsc::RecvTimeoutError::Timeout) {
            let Some(still) = store.known().still(guest) else {
                removed.store(true, Ordering::Relaxed);
                let _ = waker.wake();
                break;
            };
            guest = still;
        }
    }
}
