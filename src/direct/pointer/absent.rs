//! The captures of Linux and Windows draw the pointer into each picture.

use super::Session;
use mio::Waker;
use std::{sync::mpsc, thread::Scope};

pub fn start<'scope>(
    _: &'scope Scope<'scope, '_>,
    _: &'scope Waker,
) -> Option<mpsc::Sender<Session>> {
    None
}
