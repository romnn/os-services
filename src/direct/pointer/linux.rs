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
        xproto::{self as x, ConnectionExt as _},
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
    let probe = connection.generate_id()?;
    let (cls, aux) = (x::WindowClass::INPUT_ONLY, x::CreateWindowAux::new());
    // An unmapped window can never hold a grab, so probing disturbs nobody.
    connection
        .create_window(0, probe, root, 0, 0, 1, 1, 0, cls, 0, &aux)?
        .check()?;
    let (mut last, mut hidden, mut caught, mut dirty) = (None, false, false, true);
    while session.height().is_some() {
        dirty |= take_events(&connection)?;
        if dirty || hidden {
            let look = if std::mem::take(&mut dirty) {
                read_cursor(&connection)?
            } else {
                Look::Hidden
            };
            hidden = look == Look::Hidden;
            caught = hidden && is_caught(&connection, root, probe, caught)?;
            let now = if caught { Look::Caught } else { look };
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
        wait(connection.stream().as_fd(), session.stop_fd(), hidden)?;
    }
    Ok(())
}

fn grab_status(
    c: &RustConnection,
    w: x::Window,
    cur: u32,
) -> Result<x::GrabStatus, Box<dyn Error>> {
    let (m, n, t) = (x::GrabMode::ASYNC, x11rb::NONE, x11rb::CURRENT_TIME);
    Ok(
        c.grab_pointer(false, w, x::EventMask::NO_EVENT, m, m, n, cur, t)?
            .reply()?
            .status,
    )
}

/// Whether another client holds the pointer without a newly pressed button.
fn is_caught(
    c: &RustConnection,
    r: x::Window,
    p: x::Window,
    was: bool,
) -> Result<bool, Box<dyn Error>> {
    let s = grab_status(c, p, x11rb::NONE)?;
    let grabbed = matches!(s, x::GrabStatus::ALREADY_GRABBED | x::GrabStatus::FROZEN);
    if !grabbed || was {
        return Ok(grabbed);
    }
    use x::KeyButMask as M;
    let buttons = M::BUTTON1 | M::BUTTON2 | M::BUTTON3 | M::BUTTON4 | M::BUTTON5;
    Ok(!c.query_pointer(r)?.reply()?.mask.intersects(buttons))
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
fn wait(
    x11: BorrowedFd<'_>,
    stop: Option<BorrowedFd<'_>>,
    poll: bool,
) -> Result<(), Box<dyn Error>> {
    let x11 = PollFd::new(x11, PollFlags::POLLIN);
    let result = match stop {
        Some(stop) => {
            let mut fds = [x11, PollFd::new(stop, PollFlags::POLLIN)];
            let timeout = if poll {
                PollTimeout::from(100_u16)
            } else {
                PollTimeout::NONE
            };
            nix::poll::poll(&mut fds, timeout)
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
            let waiting =
                scope.spawn(move || wait(quiet_x11.as_fd(), session.stop_fd(), false).unwrap());
            drop(pointer);
            waiting.join().unwrap();
        });
        assert!(started.elapsed().as_secs() < 5);
    }

    #[test]
    #[ignore = "takes over the X server that IPKVM_TEST_DISPLAY names"]
    fn a_client_that_hides_and_grabs_the_pointer_is_caught() -> Result<(), Box<dyn Error>> {
        use x11rb::wrapper::ConnectionExt as _;
        let display = std::env::var("IPKVM_TEST_DISPLAY")?;
        let (c, screen) = x11rb::connect(Some(&display))?;
        let root = c.setup().roots[screen].root;
        let [pix, gc, blank] = [c.generate_id()?, c.generate_id()?, c.generate_id()?];
        c.create_pixmap(1, pix, root, 1, 1)?;
        c.create_gc(gc, pix, &Default::default())?;
        c.put_image(x::ImageFormat::XY_BITMAP, pix, gc, 1, 1, 0, 0, 0, 1, &[0])?;
        c.create_cursor(blank, pix, pix, 0, 0, 0, 0, 0, 0, 0, 0)?;
        c.sync()?;
        let waker = Waker::new(mio::Poll::new()?.registry(), mio::Token(0))?;
        let (mut pointer, session) = Pointer::new(1080);
        let check = |p: &mut Pointer, want| {
            let ok = (0..200).any(|_| {
                p.next(true).is_some_and(|v| (v["caught"] == true) == want) || {
                    thread::sleep(std::time::Duration::from_millis(10));
                    false
                }
            });
            assert!(ok, "caught != {want}");
        };
        thread::scope(|scope| -> Result<(), Box<dyn Error>> {
            scope.spawn(|| watch(Some(&display), &session, &waker).unwrap());
            assert_eq!(grab_status(&c, root, blank)?, x::GrabStatus::SUCCESS);
            check(&mut pointer, true);
            c.ungrab_pointer(x11rb::CURRENT_TIME)?.check()?;
            check(&mut pointer, false);
            drop(pointer);
            Ok(())
        })
    }
}
