//! Looks again and again whether the connected viewer may stay, on a thread of its
//! own: the disk can be slow, and the network does not wait.

use super::{Guest, Identities, Identity, Store};
use crate::direct::signaling::End;
use mio::Waker;
use std::{
    sync::{
        mpsc::{self, RecvTimeoutError},
        Arc, Mutex, MutexGuard, PoisonError, Weak,
    },
    time::Duration,
};

/// The time between two looks.
const LOOK: Duration = Duration::from_secs(1);

/// The place that one viewer has, and who that is.
pub struct Seat {
    /// Only [`run`] changes it, as the files change.
    guest: Mutex<Result<Guest, End>>,
    /// Who this computer was when the viewer came.
    identity: Arc<Identity>,
}

impl Seat {
    pub fn new(guest: Guest, identity: Arc<Identity>) -> Self {
        Self {
            guest: Mutex::new(Ok(guest)),
            identity,
        }
    }

    /// Who has the place, or why the viewer has to go.
    pub fn guest(&self) -> MutexGuard<'_, Result<Guest, End>> {
        self.guest.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Watches the last of the `seats` until no more can come. `waker` tells the
/// network when its viewer has to go.
pub fn run(
    seats: mpsc::Receiver<Weak<Seat>>,
    store: &Store,
    identities: &Identities,
    waker: &Waker,
) {
    let mut watched = Weak::new();
    loop {
        match seats.recv_timeout(LOOK) {
            Ok(seat) => watched = seat,
            Err(RecvTimeoutError::Timeout) => look(&watched, store, identities, waker),
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Changes nothing when the viewer has left.
fn look(seat: &Weak<Seat>, store: &Store, identities: &Identities, waker: &Waker) {
    let Some(seat) = seat.upgrade() else { return };
    // The network can read it while this waits for the disk.
    let Ok(before) = seat.guest().clone() else {
        return;
    };
    let name = before.name.clone();
    let still = store.known().still(before).ok_or(End::NotKnown);
    let still = still.and_then(|guest| {
        identities.read_and_check(&seat.identity)?;
        Ok(guest)
    });
    let reason = still.as_ref().err().copied();
    *seat.guest() = still;
    if let Some(reason) = reason {
        eprintln!("direct: {name} has to go: {reason}");
        let _ = waker.wake();
    }
}
