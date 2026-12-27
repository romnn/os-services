//! What the displays of a Windows computer show in place of the user's desktop. No
//! program of the user can see that, or enter input there.

use super::video::Dark;
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::HANDLE,
        System::{
            RemoteDesktop::{
                WTSActive, WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx,
                WTSINFOEXW, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK,
            },
            StationsAndDesktops::{GetThreadDesktop, GetUserObjectInformationW, UOI_IO},
            Threading::GetCurrentThreadId,
        },
    },
};

/// Why the user's desktop is not on the displays; None while it is.
pub fn hides_the_desktop() -> Option<Dark> {
    let session = Session::own();
    let reason = if !session.at_the_screen {
        "another user has the screen, or nobody; the picture comes back with your own desktop"
    } else if session.locked {
        "the computer is locked; someone has to unlock it there, or through a KVM"
    } else if !takes_input() {
        "Windows asks for permission; someone has to answer at the computer, or through a KVM"
    } else {
        return None;
    };
    Some(Dark {
        reason,
        takes_input: false,
    })
}

/// Whether this user is the one at the screen, who may have locked it.
pub fn is_the_users() -> bool {
    Session::own().at_the_screen
}

/// The sign-in that this program belongs to.
struct Session {
    at_the_screen: bool,
    locked: bool,
}

impl Session {
    fn own() -> Self {
        let (mut answer, mut length) = (PWSTR::null(), 0);
        // SAFETY: Windows answers with this structure, in memory that this frees.
        unsafe {
            let (own, which) = (WTS_CURRENT_SESSION, WTSSessionInfoEx);
            let asked = WTSQuerySessionInformationW(None, own, which, &mut answer, &mut length);
            if asked.is_err() {
                // The service for this is not there yet, as shortly after the sign-in.
                let (at_the_screen, locked) = (false, false);
                return Self {
                    at_the_screen,
                    locked,
                };
            }
            let info = answer.0.cast::<WTSINFOEXW>();
            let info = (&raw const (*info).Data.WTSInfoExLevel1).read_unaligned();
            WTSFreeMemory(answer.0.cast());
            Self {
                at_the_screen: info.SessionState == WTSActive,
                locked: info.SessionFlags == WTS_SESSIONSTATE_LOCK as i32,
            }
        }
    }
}

/// Whether the keyboard and the mouse of the computer act on the desktop of this
/// program. They do not while Windows shows one of its own, as for a question that
/// only an administrator may answer.
fn takes_input() -> bool {
    let mut takes = 0_u32;
    // SAFETY: the desktop is that of this thread, which stays open, and `takes` is
    // the BOOL that this asks for.
    let asked = unsafe {
        GetThreadDesktop(GetCurrentThreadId()).and_then(|desktop| {
            let (value, size) = ((&raw mut takes).cast(), size_of_val(&takes) as u32);
            GetUserObjectInformationW(HANDLE(desktop.0), UOI_IO, Some(value), size, None)
        })
    };
    asked.is_ok() && takes != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs a user at an unlocked screen"]
    fn the_desktop_is_there() {
        assert_eq!(hides_the_desktop(), None);
        assert!(is_the_users());
    }
}
