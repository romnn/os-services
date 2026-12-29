//! Input for a Linux desktop. An X server takes it from every program
//! (`x11`). A Wayland compositor does not, but it takes that of every input
//! device, so there the thread makes one of its own (`uinput`).

mod place;
mod uinput;
mod x11;

pub use place::Place;

use super::Device;
use crate::services::accessibility::on_x11;
use std::error::Error;

/// Releases input left down by a crash. Under Wayland the kernel removes the
/// virtual devices when the service exits.
pub fn release_leftovers() {
    if on_x11() {
        if let Err(error) = x11::release_leftovers(None) {
            eprintln!("direct: could not release held keys and buttons on the X server: {error}");
        }
    }
}

pub fn open() -> Result<Box<dyn Device>, Box<dyn Error>> {
    Ok(if on_x11() {
        Box::new(x11::XServer::open(None)?)
    } else {
        Box::new(uinput::Uinput::open()?)
    })
}
