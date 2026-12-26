//! The two permissions without which a Mac shows a viewer nothing, or takes
//! nothing from it. macOS gives them to an app: to IP-KVM OS Services when it
//! starts by itself, and to the terminal when the user starts it there.

use crate::{macos::screen_recording, services::accessibility};

const SCREEN: &str = "Screen & System Audio Recording";
const INPUT: &str = "Accessibility (in macOS 27 Device Control and Data Access, from 27.3 on \
                     System & App Protection Override)";

/// Asks for both, and says what is missing. The user is at the Mac when the
/// service starts for the first time, and maybe not when a viewer connects.
pub fn ask() {
    for missing in [screen(), input()].into_iter().filter_map(Result::err) {
        eprintln!("direct: {missing}");
    }
}

/// An error while this program may not capture the screen. The first one makes
/// macOS ask the user.
pub fn screen() -> Result<(), String> {
    if screen_recording::granted() {
        return Ok(());
    }
    screen_recording::request_once();
    Err(missing("see the screen", SCREEN))
}

/// An error while this program may not use the keyboard and the mouse. The
/// first one makes macOS ask the user.
pub fn input() -> Result<(), String> {
    if accessibility::has_access() {
        return Ok(());
    }
    accessibility::ask_for_access();
    Err(missing("use the keyboard and the mouse", INPUT))
}

/// What to say while this program cannot do `what`, which a pane of the
/// settings allows.
fn missing(what: &str, pane: &str) -> String {
    format!(
        "macOS does not let this program {what} yet. In System Settings > Privacy & Security > \
         {pane}, turn on IP-KVM OS Services, or the terminal that you started it in. Then start \
         it again"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_learns_where_to_allow_what_is_missing() {
        let message = missing("see the screen", SCREEN);
        assert!(message.contains("see the screen yet"), "{message}");
        let pane = "Privacy & Security > Screen & System Audio Recording,";
        assert!(message.contains(pane), "{message}");
        // Each version of macOS has another name for this one.
        let message = missing("use the keyboard and the mouse", INPUT);
        for pane in [
            "Privacy & Security > Accessibility",
            "Device Control and Data Access",
            "System & App Protection Override",
        ] {
            assert!(message.contains(pane), "{message}");
        }
    }
}
