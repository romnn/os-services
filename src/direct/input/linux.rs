//! Input for a Linux desktop. An X server takes it from every program
//! (`x11`). A Wayland compositor does not, but it takes that of every input
//! device, so there the thread makes one of its own (`uinput`).

mod uinput;
mod x11;

use super::Device;
use crate::services::accessibility::on_x11;
use std::error::Error;

/// The way into the desktop that runs.
pub fn open() -> Result<Box<dyn Device>, Box<dyn Error>> {
    Ok(if on_x11() {
        Box::new(x11::XServer::open(None)?)
    } else {
        Box::new(uinput::Uinput::open()?)
    })
}
