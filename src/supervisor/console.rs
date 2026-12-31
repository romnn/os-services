//! Where the program says something to a user who types a command. A release build is
//! a program without a console, so that none opens at each sign-in: Windows starts
//! it apart from the console that it was typed in.

use std::{
    fs::File,
    io::{self, IsTerminal as _},
    os::windows::io::{IntoRawHandle as _, RawHandle},
};
use winapi::um::{
    consoleapi::{AllocConsole, SetConsoleCtrlHandler},
    processenv::{GetStdHandle, SetStdHandle},
    winbase::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE},
    wincon::{AttachConsole, FreeConsole, ATTACH_PARENT_PROCESS},
};

/// Writes to the console that the command was typed in, if there is one and the
/// output goes nowhere else.
pub fn join() {
    // SAFETY: this only joins the console of the parent process.
    if output().is_null() && unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0 {
        // There is no other place to say that this failed.
        let _ = write_to_console();
    }
}

/// Whether anybody can read what this program prints. Nobody can when it was
/// started from the Run dialog, for example.
pub fn is_there() -> bool {
    !output().is_null()
}

/// Opens a console for a service that runs until the user stops it, unless its
/// output goes to a file or another program. In the console of the command, the
/// shell already reads the next one, and with it Ctrl+C. Returns whether it opened
/// one.
pub fn open_own() -> io::Result<bool> {
    if cfg!(debug_assertions) || !(output().is_null() || io::stdout().is_terminal()) {
        return Ok(false);
    }
    open()?;
    Ok(true)
}

/// Opens a console of its own, wherever the output went before.
pub fn open() -> io::Result<()> {
    // SAFETY: the program leaves the console that it joined, and gets a new one.
    unsafe {
        FreeConsole();
        if AllocConsole() == 0 {
            return Err(io::Error::last_os_error());
        }
        // A program that turned Ctrl+C off did that for all that it starts too.
        SetConsoleCtrlHandler(None, 0);
    }
    write_to_console()
}

fn output() -> RawHandle {
    // SAFETY: this only looks the handle up.
    unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }.cast()
}

/// Points standard output and error at the console of this program.
fn write_to_console() -> io::Result<()> {
    // The streams use it for the life of the process.
    let console = File::options().read(true).write(true).open("CONOUT$")?;
    let console = console.into_raw_handle();
    for stream in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: the handle stays open.
        if unsafe { SetStdHandle(stream, console.cast()) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
