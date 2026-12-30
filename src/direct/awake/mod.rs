//! Keeps the computer awake and its display on while a viewer is connected, unless
//! the user turned that off with `keep-awake`.
//!
//! Every system ties the request to something the service holds, so even a crash
//! leaves the user's settings in effect. The user can still lock the screen or put
//! the computer to sleep.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(all(test, target_os = "linux"))]
pub use linux::Request;
#[cfg(target_os = "linux")]
pub use linux::{Awake, Keeper};
#[cfg(target_os = "macos")]
pub use macos::{Activity, Awake, Keeper};
#[cfg(windows)]
pub use windows::{Awake, Keeper};

const REASON: &str = "A viewer sees the screen";
