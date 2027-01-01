//! Notes when each step of a voice happens, to find the one that loses its beginning.
//! It keeps them until the viewer turns the microphone off, as printing takes time.

use std::{
    sync::{
        atomic::{AtomicU32, Ordering},
        Mutex,
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

/// Far more than the first second of a voice has.
const MOST: usize = 2_000;

/// None while the microphone is off.
static NOTES: Mutex<Option<Vec<(f64, String)>>> = Mutex::new(None);
/// How often macOS asked for samples, as the thread that it asks on must not wait.
pub static CALLBACKS: AtomicU32 = AtomicU32::new(0);

pub fn begin() {
    *NOTES.lock().unwrap() = Some(Vec::with_capacity(MOST));
    note("asked".into());
}

pub fn note(what: String) {
    let at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    if let Some(notes) = NOTES.lock().unwrap().as_mut() {
        if notes.len() < MOST {
            notes.push((at.as_secs_f64(), what));
        }
    }
}

pub fn callbacks() -> u32 {
    CALLBACKS.load(Ordering::Relaxed)
}

/// Prints them on a thread of its own, as the network does not wait.
pub fn print() {
    let notes = NOTES.lock().unwrap().take();
    let lines = notes.into_iter().flatten();
    let lines: String = lines
        .map(|(at, what)| format!("trial {at:.6} {what}\n"))
        .collect();
    thread::spawn(move || eprint!("{lines}"));
}
