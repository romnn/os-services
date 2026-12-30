//! A power request, which belongs to its handle. Windows ends it with the handle.

use super::REASON;
use std::thread;
use windows::{
    core::{Owned, Result, HSTRING, PWSTR},
    Win32::{
        Foundation::HANDLE,
        System::{
            Power::{
                PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired,
                PowerSetRequest,
            },
            Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0},
        },
    },
};

pub struct Awake {
    _request: Option<Owned<HANDLE>>,
}

pub struct Keeper;

impl Keeper {
    pub fn start<'scope>(_scope: &'scope thread::Scope<'scope, '_>) -> Self {
        Self
    }

    pub fn keep(&self) -> Awake {
        let request = request()
            .inspect_err(|error| {
                eprintln!("direct: Windows may put an idle computer to sleep: {error}")
            })
            .ok();
        Awake { _request: request }
    }
}

fn request() -> Result<Owned<HANDLE>> {
    let reason = HSTRING::from(REASON);
    let context = REASON_CONTEXT {
        // POWER_REQUEST_CONTEXT_VERSION
        Version: 0,
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 {
            SimpleReasonString: PWSTR(reason.as_ptr().cast_mut()),
        },
    };
    // SAFETY: Windows copies the context, which lives until the call returns, and the
    // handle is this request's own.
    unsafe {
        let request = Owned::new(PowerCreateRequest(&context)?);
        PowerSetRequest(*request, PowerRequestSystemRequired)?;
        PowerSetRequest(*request, PowerRequestDisplayRequired)?;
        Ok(request)
    }
}
