//! Looks again and again whether the connected viewer is still known, on a thread
//! of its own: the disk can be slow, and the network does not wait.

use super::{Guest, Store};
use mio::Waker;
use std::{
    sync::{
        mpsc::{self, RecvTimeoutError},
        Mutex, MutexGuard, PoisonError, Weak,
    },
    time::Duration,
};

/// The time between two looks.
const LOOK: Duration = Duration::from_secs(1);

/// The place that one viewer has, and who that is. Only [`run`] changes it, as the
/// lists change.
pub struct Seat(Mutex<Option<Guest>>);

impl Seat {
    pub fn new(guest: Guest) -> Self {
        Self(Mutex::new(Some(guest)))
    }

    /// Who has the place, or None once the viewer has to go.
    pub fn guest(&self) -> MutexGuard<'_, Option<Guest>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Watches the last of the `seats` until no more can come. `waker` tells the
/// network when its viewer has to go.
pub fn run(seats: mpsc::Receiver<Weak<Seat>>, store: &Store, waker: &Waker) {
    let mut watched = Weak::new();
    loop {
        match seats.recv_timeout(LOOK) {
            Ok(seat) => watched = seat,
            Err(RecvTimeoutError::Timeout) => look(&watched, store, waker),
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Changes nothing when the viewer has left.
fn look(seat: &Weak<Seat>, store: &Store, waker: &Waker) {
    let Some(seat) = seat.upgrade() else { return };
    // The network can read it while this waits for the disk.
    let Some(before) = seat.guest().clone() else {
        return;
    };
    let still = store.known().still(before);
    let has_to_go = still.is_none();
    *seat.guest() = still;
    if has_to_go {
        let _ = waker.wake();
    }
}
