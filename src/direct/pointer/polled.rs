//! The thread that looks at the pointer, for the systems that tell nobody when it
//! changes.

use super::{platform, Session};
use mio::Waker;
use std::{
    sync::mpsc,
    thread::{self, Scope},
    time::Duration,
};

/// How often to look. A shape comes about as fast as a picture then, and an animated
/// pointer has hardly more images in a second.
const PAUSE: Duration = Duration::from_millis(33);

pub fn start<'scope>(
    scope: &'scope Scope<'scope, '_>,
    waker: &'scope Waker,
) -> Option<mpsc::Sender<Session>> {
    let (sessions, wanted) = mpsc::channel();
    scope.spawn(move || {
        for session in wanted {
            tell(&session, waker);
        }
    });
    Some(sessions)
}

/// Tells of each change until the viewer is gone.
fn tell(session: &Session, waker: &Waker) {
    let mut look = platform::poll();
    let mut last = None;
    while let Some(height) = session.height() {
        let now = look(height);
        if last.as_ref() != Some(&now) {
            session.tell(&now);
            let _ = waker.wake();
            last = Some(now);
        }
        thread::sleep(PAUSE);
    }
}
