//! The pointer of Windows, whichever program has it.

use super::{inverting, Look, Shape};
use crate::video::ram::cursor::Surface;

pub fn poll() -> impl FnMut() -> Look {
    let mut surface = Surface::new();
    move || {
        let Ok(surface) = &mut surface else {
            return Look::Unknown;
        };
        look(surface)
    }
}

fn look(surface: &mut Surface) -> Look {
    match surface.on_black_and_white() {
        Ok(Some(drawn)) => Look::of(Shape {
            width: drawn.width as u32,
            height: drawn.height as u32,
            hot_spot: drawn.hot_spot,
            pixels: inverting::image(drawn.on_black, drawn.on_white, drawn.width),
        }),
        Ok(None) => Look::Hidden,
        // The program that has it can end between two questions.
        Err(_) => Look::Unknown,
    }
}
