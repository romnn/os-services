//! macOS and Windows let only a driver that an administrator installs add a
//! microphone.

use super::Microphones;
use mio::Waker;
use std::thread::Scope;

pub fn start<'scope>(_: &'scope Scope<'scope, '_>, _: &'scope Waker) -> Option<Microphones> {
    None
}
