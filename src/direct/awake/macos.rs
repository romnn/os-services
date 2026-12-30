//! Power assertions, which macOS drops with the process.

use super::REASON;
use core_foundation::{
    base::TCFType as _,
    string::{CFString, CFStringRef},
};
use std::{
    thread,
    time::{Duration, Instant},
};

/// kIOPMAssertPreventUserIdleDisplaySleep, which keeps the Mac awake too
const KEEP_DISPLAY_ON: &str = "PreventUserIdleDisplaySleep";
/// kIOPMAssertionLevelOn
const ON: u32 = 255;
/// kIOPMUserActiveRemote
const USER_ACTIVE_REMOTE: u32 = 1;
/// How often input tells macOS that the user is active.
const PAUSE: Duration = Duration::from_secs(1);

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMAssertionCreateWithName(
        kind: CFStringRef,
        level: u32,
        name: CFStringRef,
        id: *mut u32,
    ) -> i32;
    fn IOPMAssertionDeclareUserActivity(name: CFStringRef, user: u32, id: *mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

/// What macOS calls an assertion; 0 before there is one.
#[derive(Default)]
struct Assertion(u32);

impl Drop for Assertion {
    fn drop(&mut self) {
        // SAFETY: the ID is this one's own, or 0, which macOS refuses.
        unsafe { IOPMAssertionRelease(self.0) };
    }
}

pub struct Awake {
    _assertion: Assertion,
}

pub struct Keeper;

impl Keeper {
    pub fn start<'scope>(_scope: &'scope thread::Scope<'scope, '_>) -> Self {
        Self
    }

    pub fn keep(&self) -> Awake {
        let mut assertion = Assertion::default();
        let (kind, name) = (
            CFString::from_static_string(KEEP_DISPLAY_ON),
            CFString::from_static_string(REASON),
        );
        // SAFETY: the strings live until the call returns, and it can write to the ID.
        let result = unsafe {
            IOPMAssertionCreateWithName(
                kind.as_concrete_TypeRef(),
                ON,
                name.as_concrete_TypeRef(),
                &mut assertion.0,
            )
        };
        if result != 0 {
            eprintln!("direct: macOS may put an idle Mac to sleep: error {result:#x}");
        }
        Awake {
            _assertion: assertion,
        }
    }
}

/// Tells macOS that somebody uses the Mac, which turns its display on. The events of
/// a program do not. It is one activity for as long as this lives, since macOS writes
/// each new one into its log.
#[derive(Default)]
pub struct Activity {
    assertion: Assertion,
    last: Option<Instant>,
}

impl Activity {
    /// Any number of calls costs one a second.
    pub fn declare(&mut self) {
        if self.last.is_some_and(|last| last.elapsed() < PAUSE) {
            return;
        }
        self.last = Some(Instant::now());
        let name = CFString::from_static_string("A viewer uses the Mac");
        // When it fails, the display stays as it is.
        //
        // SAFETY: the name lives until the call returns, and the ID is the one of the
        // last call, which this one can write to.
        unsafe {
            IOPMAssertionDeclareUserActivity(
                name.as_concrete_TypeRef(),
                USER_ACTIVE_REMOTE,
                &mut self.assertion.0,
            );
        }
    }
}
