//! The service cannot capture the sound of a Mac yet.

use super::Sounds;
use mio::Waker;
use std::thread::Scope;

pub fn start<'scope>(_: &'scope Scope<'scope, '_>, _: &'scope Waker) -> Option<Sounds> {
    None
}
