//! Input for a Linux desktop. An X server takes it from every program
//! (`x11`). A Wayland compositor does not, but it takes that of every input
//! device, so there the thread makes one of its own (`uinput`).

mod place;
mod uinput;
mod x11;

pub use place::Place;
pub use x11::{watch_input, WATCH_INPUT};

use super::Device;
use crate::direct::Stage;
use crate::services::accessibility::on_x11;
use std::error::Error;

fn uses_x11(stage: &Stage) -> bool {
    stage.has_desktop() && on_x11()
}

/// Releases input left down by a crash. Under Wayland the kernel removes the
/// virtual devices when the service exits.
pub fn release_leftovers(stage: &Stage) {
    if uses_x11(stage) {
        if let Err(error) = x11::release_leftovers(None) {
            eprintln!("direct: could not release held keys and buttons on the X server: {error}");
        }
    }
}

pub fn open(stage: Stage) -> Result<Box<dyn Device>, Box<dyn Error>> {
    Ok(if uses_x11(&stage) {
        Box::new(x11::XServer::open(None)?)
    } else {
        Box::new(uinput::Uinput::open(stage)?)
    })
}
