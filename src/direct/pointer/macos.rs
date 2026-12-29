//! The pointer of a Mac, whichever program has it.

use super::{Look, Shape};
use core_graphics::{
    display::CGDisplay,
    event::CGEvent,
    event_source::{CGEventSource, CGEventSourceStateID},
};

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

pub fn poll() -> impl FnMut(usize) -> Look {
    |_| look()
}

fn look() -> Look {
    // SAFETY: it only asks the system.
    if !unsafe { guest_pointer_shows() } {
        return Look::Hidden;
    }
    shape().map_or(Look::Unknown, Look::of)
}

fn shape() -> Option<Shape> {
    // The pictures have the pixels of the display that they show, which is where the
    // viewer moves the pointer.
    let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState).ok()?;
    let place = CGEvent::new(source).ok()?.location();
    let (displays, _) = CGDisplay::displays_with_point(place, 1).ok()?;
    let mode = CGDisplay::new(*displays.first()?).display_mode()?;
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
