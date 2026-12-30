//! The pointer of Windows, whichever program has it.

use super::{inverting, Look, Shape};
use crate::video::ram::cursor;
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::{Input::KeyboardAndMouse as kb, WindowsAndMessaging as wm};

pub fn poll() -> impl FnMut(usize) -> Look {
    let (mut read, mut caught) = (look(), false);
    move |height| {
        let now = read(height);
        caught = now == Look::Hidden && is_caught(caught);
        if caught {
            Look::Caught
        } else {
            now
        }
    }
}

fn look() -> impl FnMut(usize) -> Look {
    let mut surface = None;
    move |height| match cursor::on_black_and_white(&mut surface, height) {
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

fn is_caught(was: bool) -> bool {
    use kb::{VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2};
    use wm::{
        SM_CXVIRTUALSCREEN as W, SM_CYVIRTUALSCREEN as H, SM_XVIRTUALSCREEN as X,
        SM_YVIRTUALSCREEN as Y,
    };
    let mut clip = RECT::default();
    // SAFETY: `GetClipCursor` writes a plain rectangle; the other calls only read state.
    if unsafe { wm::GetClipCursor(&mut clip) }.is_err() {
        return false;
    }
    let [l, t, w, h] = [X, Y, W, H].map(|m| unsafe { wm::GetSystemMetrics(m) });
    let clipped = w > 0
        && h > 0
        && (clip.left > l || clip.top > t || clip.right < l + w || clip.bottom < t + h);
    let down = |k: kb::VIRTUAL_KEY| unsafe { kb::GetAsyncKeyState(k.0.into()) < 0 };
    let buttons = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2];
    clipped && (was || !buttons.into_iter().any(down))
}
