//! The two permissions without which a viewer sees and hears nothing of a Mac,
//! or the Mac takes no keys and clicks from it. macOS gives them to an app, and
//! says which one that is. For a service that was started in a terminal, it can
//! be the terminal.

use crate::macos::screen_recording;
use std::sync::Once;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
}

/// Asks for both, and says what is missing. The user is at the Mac when the
/// service starts for the first time, and maybe not when a viewer connects.
pub fn ask() {
    for missing in [screen(), input()].into_iter().filter_map(Result::err) {
        eprintln!("direct: {missing}");
    }
}

/// An error while this program may not capture the screen, which includes the
/// sound. The first one makes macOS ask the user.
pub fn screen() -> Result<(), String> {
    if screen_recording::granted() {
        return Ok(());
    }
    screen_recording::request_once();
    Err(missing(
        "see the screen and hear the sound",
        "Screen & System Audio Recording",
    ))
}

/// An error while this program may not post events of the keyboard and the
/// mouse. The first one makes macOS ask the user.
pub fn input() -> Result<(), String> {
    // SAFETY: this takes nothing, and any thread can call it.
    if unsafe { CGPreflightPostEventAccess() } {
        return Ok(());
    }
    static REQUESTED: Once = Once::new();
    // SAFETY: as above.
    REQUESTED.call_once(|| unsafe {
        CGRequestPostEventAccess();
    });
    Err(missing(
        "use the keyboard and the mouse",
        "Accessibility (in macOS 27 Device Control and Data Access, from 27.3 on System & App \
         Protection Override)",
    ))
}

/// What to say while this program cannot do `what`, which a pane of the
/// settings allows.
fn missing(what: &str, pane: &str) -> String {
    format!(
        "macOS does not let this program {what} yet. In System Settings > Privacy & Security > \
         {pane}, turn on the app that macOS names: IP-KVM OS Services, or the terminal that you \
         started it in. Then start it again"
    )
}
