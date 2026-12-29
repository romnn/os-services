//! The pointer of an X11 session, through XFixes. The server tells when the
//! cursor changes, so the thread sleeps without polling and opens an X11
//! connection only while a viewer draws the pointer. Wayland is not here yet,
//! so `start` returns `None` there.

use super::{Look, Session, Shape};
use crate::services::accessibility::on_x11;
use mio::Waker;
use nix::poll::{PollFd, PollFlags, PollTimeout};
use std::{
    error::Error,
    os::fd::{AsFd as _, BorrowedFd},
    sync::mpsc,
    thread::Scope,
};
use x11rb::{
    connection::Connection as _,
    errors::ReplyError,
    protocol::{
        xfixes::{ConnectionExt as _, CursorNotifyMask},
        ErrorKind, Event,
    },
    rust_connection::RustConnection,
};

/// The longest side of a cursor image in pixels, matching `video::x11`.
const MOST_PIXELS: u32 = 1024;

pub fn start<'scope>(
    scope: &'scope Scope<'scope, '_>,
    waker: &'scope Waker,
) -> Option<mpsc::Sender<Session>> {
    if !on_x11() {
        return None;
    }
    let (sessions, wanted) = mpsc::channel();
    scope.spawn(move || {
        for session in wanted {
            tell(&session, waker);
        }
    });
    Some(sessions)
}

/// Tells the viewer of each cursor change until it stops drawing the pointer.
fn tell(session: &Session, waker: &Waker) {
    if let Err(err) = watch(None, session, waker) {
        eprintln!("direct: cannot watch the X11 pointer: {err}");
        if session.height().is_some() {
            session.tell(&Look::Unknown);
            let _ = waker.wake();
        }
    }
}

fn watch(display: Option<&str>, session: &Session, waker: &Waker) -> Result<(), Box<dyn Error>> {
    if session.height().is_none() {
        return Ok(());
    }
    let (connection, screen) = x11rb::connect(display)?;
    let root = connection.setup().roots[screen].root;
    connection.xfixes_query_version(5, 0)?.reply()?;
    connection
        .xfixes_select_cursor_input(root, CursorNotifyMask::DISPLAY_CURSOR)?
        .check()?;
    let mut last = None;
    let mut dirty = true;
    while session.height().is_some() {
        if dirty {
            dirty = false;
            let now = read_cursor(&connection)?;
            if last.as_ref() != Some(&now) {
                session.tell(&now);
                let _ = waker.wake();
                last = Some(now);
            }
        }
        if take_events(&connection)? {
            dirty = true;
            continue;
        }
        wait(connection.stream().as_fd(), session.stop_fd())?;
    }
    Ok(())
}

/// Drains queued X11 events and returns whether the cursor changed.
fn take_events(connection: &RustConnection) -> Result<bool, Box<dyn Error>> {
    let mut changed = false;
    while let Some(event) = connection.poll_for_event()? {
        match event {
            Event::XfixesCursorNotify(_) => changed = true,
            Event::Error(err) => return Err(format!("the X server: {err:?}").into()),
            _ => {}
        }
    }
    Ok(changed)
}

/// Waits until the X11 socket is readable or the viewer stops drawing the pointer.
fn wait(x11: BorrowedFd<'_>, stop: Option<BorrowedFd<'_>>) -> Result<(), Box<dyn Error>> {
    let x11 = PollFd::new(x11, PollFlags::POLLIN);
    let result = match stop {
        Some(stop) => {
            let mut fds = [x11, PollFd::new(stop, PollFlags::POLLIN)];
            nix::poll::poll(&mut fds, PollTimeout::NONE)
        }
        None => {
            let mut fds = [x11];
            nix::poll::poll(&mut fds, PollTimeout::from(100_u16))
        }
    };
    match result {
        Ok(_) | Err(nix::errno::Errno::EINTR) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn read_cursor(connection: &RustConnection) -> Result<Look, Box<dyn Error>> {
    let image = match connection.xfixes_get_cursor_image()?.reply() {
        Ok(image) => image,
        Err(ReplyError::X11Error(err)) if err.error_kind == ErrorKind::Cursor => {
            return Ok(Look::Hidden);
        }
        Err(err) => return Err(err.into()),
    };
    Ok(look_from_image(
        image.width.into(),
        image.height.into(),
        image.xhot.into(),
        image.yhot.into(),
        &image.cursor_image,
    ))
}

/// Converts premultiplied ARGB pixels from XFixes into a [`Look`].
fn look_from_image(width: u32, height: u32, xhot: u32, yhot: u32, pixels: &[u32]) -> Look {
    if width == 0 || height == 0 {
        return Look::Hidden;
    }
    let count = (width as usize).checked_mul(height as usize);
    if width > MOST_PIXELS || height > MOST_PIXELS || count != Some(pixels.len()) {
        return Look::Unknown;
    }
    let rgba = pixels
        .iter()
        .flat_map(|&pixel| {
            [
                (pixel >> 16) as u8,
                (pixel >> 8) as u8,
                pixel as u8,
                (pixel >> 24) as u8,
            ]
        })
        .collect();
    Look::of(Shape {
        width,
        height,
        hot_spot: (xhot.min(width - 1), yhot.min(height - 1)),
        pixels: rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::pointer::Pointer;
    use std::{os::unix::net::UnixStream, thread, time::Instant};

    #[test]
    fn xfixes_argb_becomes_premultiplied_rgba_with_clamped_hotspot() {
        // Premultiplied red, half-alpha green, blue, and clear.
        let pixels = [0xffff_0000, 0x8000_8000, 0xff00_00ff, 0x0000_0000];
        let look = look_from_image(2, 2, 5, 1, &pixels);
        assert_eq!(
            look,
            Look::Shape(Shape {
                width: 2,
                height: 2,
                hot_spot: (1, 1),
                pixels: vec![255, 0, 0, 255, 0, 128, 0, 128, 0, 0, 255, 255, 0, 0, 0, 0,],
            })
        );
    }

    #[test]
    fn clear_or_empty_xfixes_images_are_hidden() {
        assert_eq!(look_from_image(0, 0, 0, 0, &[]), Look::Hidden);
        assert_eq!(look_from_image(2, 1, 0, 0, &[0, 0x00ff_ffff]), Look::Hidden);
    }

    #[test]
    fn oversized_or_mismatched_xfixes_images_are_unknown() {
        assert_eq!(
            look_from_image(MOST_PIXELS + 1, 1, 0, 0, &[]),
            Look::Unknown
        );
        assert_eq!(look_from_image(2, 2, 0, 0, &[0xffff_ffff]), Look::Unknown);
    }

    #[test]
    fn dropping_the_pointer_wakes_the_x11_wait_immediately() {
        let (_peer, quiet_x11) = UnixStream::pair().unwrap();
        let (pointer, session) = Pointer::new(1080);
        let started = Instant::now();
        thread::scope(|scope| {
            let waiting = scope.spawn(move || wait(quiet_x11.as_fd(), session.stop_fd()).unwrap());
            drop(pointer);
            waiting.join().unwrap();
        });
        assert!(started.elapsed().as_secs() < 5);
    }
}
