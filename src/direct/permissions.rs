//! The two permissions without which a Mac shows a viewer nothing, or takes no
//! keys and clicks from it. macOS gives them to an app, and says which one that
//! is. For a service that was started in a terminal, it can be the terminal.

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
    let missing = [screen(), input()].into_iter().filter_map(Result::err);
    let missing: Vec<_> = missing.collect();
    if missing.is_empty() {
        return;
    }
    for missing in missing {
        eprintln!("direct: {missing}");
    }
    eprintln!(
        "direct: in System Settings, turn on the app that macOS names: IP-KVM OS Services, or the \
         terminal that you started it in. Then start it again. Up to macOS 13, the list for the \
         screen is called Screen Recording"
    );
}

/// An error while this program may not capture the screen. The first one makes
/// macOS ask the user. It is short enough for a viewer to get all of it.
pub fn screen() -> Result<(), String> {
    if screen_recording::granted() {
        return Ok(());
    }
    screen_recording::request_once();
    Err(missing("see the screen", "Screen & System Audio Recording"))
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
    format!("macOS does not let this program {what} yet. Allow it in Privacy & Security > {pane}")
}
