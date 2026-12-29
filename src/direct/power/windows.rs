use super::Action;
use windows::{
    core::{Error, Owned, Result},
    Win32::{
        Foundation::{GetLastError, HANDLE, LUID},
        Security::{
            AdjustTokenPrivileges, ImpersonateSelf, LookupPrivilegeValueW, SecurityImpersonation,
            LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES,
            TOKEN_PRIVILEGES,
        },
        System::{
            Power::SetSuspendState,
            Shutdown::{ExitWindowsEx, EWX_POWEROFF, EWX_REBOOT, SHTDN_REASON_FLAG_PLANNED},
            Threading::{GetCurrentThread, OpenThreadToken},
        },
    },
};

pub(super) fn request(action: Action) -> Result<()> {
    enable_shutdown()?;
    // SAFETY: the calls take only flags. Windows asks applications before
    // closing them, and sleep leaves wake events enabled.
    unsafe {
        match action {
            Action::Restart => ExitWindowsEx(EWX_REBOOT, SHTDN_REASON_FLAG_PLANNED),
            Action::Shutdown => ExitWindowsEx(EWX_POWEROFF, SHTDN_REASON_FLAG_PLANNED),
            Action::Sleep => {
                if SetSuspendState(false, false, false) {
                    Ok(())
                } else {
                    Err(Error::from_thread())
                }
            }
        }
    }
}

/// The privilege belongs only to the thread of this request. Its copy
/// of the user's token goes away when the thread ends.
fn enable_shutdown() -> Result<()> {
    let mut token = Owned::<HANDLE>::default();
    let mut privilege = LUID::default();
    // SAFETY: the thread opens its own token. Both outputs live through
    // the calls, and the token stays open until the adjustment is done.
    unsafe {
        ImpersonateSelf(SecurityImpersonation)?;
        OpenThreadToken(
            GetCurrentThread(),
            TOKEN_ADJUST_PRIVILEGES,
            false,
            &mut *token,
        )?;
        LookupPrivilegeValueW(None, SE_SHUTDOWN_NAME, &mut privilege)?;
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: privilege,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        AdjustTokenPrivileges(*token, false, Some(&privileges), 0, None, None)?;
        // Even success can mean the user lacks the privilege.
        GetLastError().ok()
    }
}
