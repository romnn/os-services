//! The pointer of a Mac, whichever program has it.

use super::{Look, Session, Shape};
use core_graphics::display::CGDisplay;
use mio::Waker;
use std::{
    sync::mpsc,
    thread::{self, Scope},
    time::Duration,
};

/// How often to look: macOS tells nobody of a change. A shape comes about as fast
/// as a picture then, and an animated pointer has hardly more images in a second.
const PAUSE: Duration = Duration::from_millis(33);
/// The longest side of an image in pixels. The arrow has 80 on a Retina display,
/// and a user can make it four times as large.
const MOST_PIXELS: u32 = 512;

extern "C" {
    fn guest_pointer_shows() -> bool;
    fn guest_pointer_image(
        scale: f64,
        pixels: *mut u8,
        most: u32,
        width: *mut u32,
        height: *mut u32,
        x: *mut u32,
        y: *mut u32,
    ) -> bool;
}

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
    let mut last = None;
    while !session.abandoned() {
        let now = look();
        if last.as_ref() != Some(&now) {
            session.tell(&now);
            let _ = waker.wake();
            last = Some(now);
        }
        thread::sleep(PAUSE);
    }
}

fn look() -> Look {
    // SAFETY: it only asks the system.
    if !unsafe { guest_pointer_shows() } {
        return Look::Hidden;
    }
    shape().map_or(Look::Unknown, Look::Shape)
}

fn shape() -> Option<Shape> {
    // The pictures show the main display, in its pixels.
    let mode = CGDisplay::main().display_mode()?;
    let scale = mode.pixel_width() as f64 / mode.width() as f64;
    let mut pixels = vec![0; MOST_PIXELS as usize * MOST_PIXELS as usize * 4];
    let (mut width, mut height, mut x, mut y) = (0, 0, 0, 0);
    // SAFETY: `pixels` has room for so many, and all live until the call returns.
    let drawn = unsafe {
        guest_pointer_image(
            scale,
            pixels.as_mut_ptr(),
            MOST_PIXELS,
            &mut width,
            &mut height,
            &mut x,
            &mut y,
        )
    };
    pixels.truncate(width as usize * height as usize * 4);
    drawn.then_some(Shape {
        width,
        height,
        hot_spot: (x, y),
        pixels,
    })
}
