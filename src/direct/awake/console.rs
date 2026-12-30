//! The kernel blanks a text console independently of logind.

use super::Request;
use crate::direct::logind;
use std::{
    fs,
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    time::Duration,
};
use zruntime::SharedRuntime;

pub(super) fn inhibit(viewer: &Request) {
    let Some(seconds) = fs::read_to_string("/sys/module/kernel/parameters/consoleblank")
        .ok()
        .and_then(|value| value.trim().parse::<std::num::NonZeroU32>().ok())
    else {
        return;
    };
    let period = Duration::from_secs(u64::from(seconds.get())) / 2;
    let Ok(runtime) = SharedRuntime::current() else {
        return;
    };
    let task = zruntime::spawn(async move {
        loop {
            let _ = refresh();
            runtime.sleep(period).await;
        }
    });
    let _ = viewer.try_send(Box::new(task));
}

/// Recheck the owner and mode each time, since the user can switch terminals
/// or start a graphical desktop while the viewer is connected.
fn refresh() -> io::Result<()> {
    let active = fs::read_to_string(logind::TERMINAL)?;
    let mut terminal = fs::File::options()
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(format!("/dev/{}", active.trim()))?;
    // SAFETY: getuid only reads the user ID of this process.
    if terminal.metadata()?.uid() != unsafe { libc::getuid() } {
        return Ok(());
    }

    const KDGETMODE: libc::Ioctl = 0x4b3b;
    const KD_TEXT: libc::c_int = 0;
    let mut mode: libc::c_int = 0;
    // SAFETY: KDGETMODE writes one integer to the supplied address.
    if unsafe { libc::ioctl(terminal.as_raw_fd(), KDGETMODE, &mut mode) } == 0 && mode == KD_TEXT {
        // Unblank the screen without changing the timeout or typing a key.
        terminal.write_all(b"\x1b[13]")?;
    }
    Ok(())
}
