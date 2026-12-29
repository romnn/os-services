//! What the displays of a Windows computer show in place of the user's desktop. No
//! program of the user can see that, or enter input there.

use super::video::Dark;
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::HANDLE,
        System::{
            RemoteDesktop::{
                ProcessIdToSessionId, WTSActive, WTSDisconnected, WTSEnumerateSessionsW,
                WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW,
                WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSION_INFOW,
            },
            StationsAndDesktops::{GetThreadDesktop, GetUserObjectInformationW, UOI_IO},
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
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

/// Whether this user has the screen, possibly locked, and nobody else is signed in.
pub fn only_user() -> windows::core::Result<bool> {
    let (mut own, mut sessions, mut count) = (0, std::ptr::null_mut(), 0);
    // SAFETY: Windows fills the session ID and gives us `count` entries that
    // stay valid until we free the list.
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut own)?;
        WTSEnumerateSessionsW(None, 0, 1, &mut sessions, &mut count)?;
        let alone =
            count > 0 && alone_at_screen(own, std::slice::from_raw_parts(sessions, count as usize));
        WTSFreeMemory(sessions.cast());
        Ok(alone)
    }
}

fn alone_at_screen(own: u32, sessions: &[WTS_SESSION_INFOW]) -> bool {
    // Session zero belongs to services. A disconnected user can still play sound.
    sessions
        .iter()
        .filter(|s| s.SessionId != 0 && (s.State == WTSActive || s.State == WTSDisconnected))
        .map(|s| (s.SessionId, s.State))
        .eq([(own, WTSActive)])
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
    }

    #[test]
    fn only_a_sign_out_gives_the_user_the_sound_back() {
        use windows::Win32::System::RemoteDesktop::{WTSConnected, WTSListen};

        let session = |id, state| WTS_SESSION_INFOW {
            SessionId: id,
            State: state,
            ..Default::default()
        };
        let mut sessions = [
            session(0, WTSDisconnected),
            session(1, WTSActive),
            session(65_536, WTSListen),
            session(2, WTSConnected),
        ];
        assert!(alone_at_screen(1, &sessions));
        assert!(!alone_at_screen(2, &sessions));
        sessions[3].State = WTSActive;
        assert!(!alone_at_screen(1, &sessions));
        sessions[3].State = WTSDisconnected;
        assert!(!alone_at_screen(1, &sessions));
        assert!(alone_at_screen(1, &sessions[..3]));
        assert!(!alone_at_screen(2, &sessions[2..]));
    }
}
