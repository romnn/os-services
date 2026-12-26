//! The accessibility service: the windows on the display that the KVM shows
//! and the controls of the focused window, as the accessibility interface of
//! the OS describes them. A program that operates the target through the
//! KVM reads them next to a picture of the display. Each record has its
//! rectangle in that picture, so the program knows what a control is and
//! where to click.
//!
//! The service only reads. Clicks and keys go through the KVM's mouse and
//! keyboard. The KVM allows the service with `accessibility_enabled` in
//! session.config.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "macos", test))]
mod switch;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod tree;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

use crate::protocol::{AccessibilityRequest, AccessibilityStatus, AccessibilityTree};
use std::sync::{Arc, Mutex, PoisonError};

/// This build can read the controls of the target. On Linux it can only on
/// an X11 session: on Wayland, AT-SPI gives no positions on the screen.
#[cfg(not(target_os = "linux"))]
pub fn supported() -> bool {
    cfg!(any(target_os = "macos", windows))
}
#[cfg(target_os = "linux")]
pub use linux::{on_x11, on_x11 as supported};
#[cfg(target_os = "macos")]
pub use macos::{ask_for_access, has_access};

/// Prepares the target for the service when the KVM allows it. On macOS
/// the user must allow the program to read other applications, and this
/// asks for it; reads can switch applications on again after a withdrawal.
/// On Linux, this tells the applications that a reader is present.
pub fn allowed_by_kvm() {
    #[cfg(target_os = "macos")]
    {
        platform::ask_for_access();
        platform::open_switch();
    }
    #[cfg(target_os = "linux")]
    platform::announce_client();
}

/// Keeps the answer of a read from a KVM that withdrew the service after
/// the read started. The read runs on its own thread, so it can end after
/// the withdrawal.
#[derive(Clone, Default)]
pub struct Withdrawals(Arc<Mutex<u32>>);

impl Withdrawals {
    /// Counts a withdrawal and runs `withdraw`, which tells the KVM. No
    /// answer of an earlier read goes out during it or after it. On macOS,
    /// the applications that the reads switched on are switched off, and a
    /// read that is still running switches none on. Each answer of an
    /// application has a timeout of 0.4 s, so each one that hangs holds
    /// this up for at most 0.8 s.
    pub fn withdraw(&self, withdraw: impl FnOnce()) {
        let mut count = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *count += 1;
        withdraw();
        #[cfg(target_os = "macos")]
        platform::switch_off_all();
    }

    /// `reply` for a request that arrives now: it sends nothing after a
    /// later withdrawal.
    pub fn until_withdrawn<T>(
        &self,
        reply: impl Fn(T) + Send + 'static,
    ) -> impl Fn(T) + Send + 'static {
        let count = self.0.clone();
        let started = *count.lock().unwrap_or_else(PoisonError::into_inner);
        move |answer| {
            let count = count.lock().unwrap_or_else(PoisonError::into_inner);
            if *count == started {
                reply(answer);
            }
        }
    }
}

/// Answers accessibility.get through `reply`, with one or more messages.
/// `picked` is the display that the user picked for capture. The read runs
/// on its own thread, so a slow application does not hold up the session.
/// One read runs at a time. A request during a read is answered Busy, also
/// while an application that hangs holds a read past the KVM's wait.
pub fn get(
    request: AccessibilityRequest,
    picked: Option<String>,
    enabled: bool,
    reply: impl Fn(AccessibilityTree) + Send + 'static,
) {
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    if enabled && supported() {
        return reader::start(request, picked, reply);
    }
    let _ = (picked, enabled);
    reply(refusal(
        request.request_id,
        AccessibilityStatus::Unsupported,
    ));
}

/// An answer without a tree.
fn refusal(request_id: u32, status: AccessibilityStatus) -> AccessibilityTree {
    AccessibilityTree {
        request_id,
        status,
        more: false,
        truncated: false,
        records: Vec::new(),
    }
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
mod reader {
    use super::{
        platform, refusal,
        tree::{Bounds, Tree, Unread},
    };
    use crate::protocol::{AccessibilityRequest, AccessibilityStatus, AccessibilityTree};
    use crate::video::display::{Display, DisplaySelector};
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        thread,
        time::{Duration, Instant},
    };

    static READING: AtomicBool = AtomicBool::new(false);

    /// Ends the read that the thread holds, also when the thread panics.
    struct ReadInProgress;

    impl Drop for ReadInProgress {
        fn drop(&mut self) {
            READING.store(false, Ordering::Release);
        }
    }

    pub fn start(
        request: AccessibilityRequest,
        picked: Option<String>,
        reply: impl Fn(AccessibilityTree) + Send + 'static,
    ) {
        if READING.swap(true, Ordering::AcqRel) {
            return reply(refusal(request.request_id, AccessibilityStatus::Busy));
        }
        thread::Builder::new()
            .name("accessibility".into())
            .spawn(move || {
                let in_progress = ReadInProgress;
                let messages = answer(&request, picked);
                // The KVM can ask again as soon as it has the last message.
                drop(in_progress);
                messages.into_iter().for_each(reply);
            })
            .expect("spawn the accessibility reader");
    }

    /// The messages that answer one request. The log shows that a read
    /// happened and how large it was, and never what it read.
    fn answer(request: &AccessibilityRequest, picked: Option<String>) -> Vec<AccessibilityTree> {
        let started = Instant::now();
        let limit = match request.time_limit_ms {
            0 => platform::READ_BUDGET,
            limit => platform::READ_BUDGET.min(Duration::from_millis(limit.into())),
        };
        let status = match read(request, picked, started + limit) {
            Ok(tree) => {
                let (windows, elements) = tree.counts();
                let messages = tree.into_messages(request.request_id);
                eprintln!(
                    "ipkvm-os-services: accessibility windows={windows} elements={elements} \
                     truncated={} ms={}",
                    messages[0].truncated,
                    started.elapsed().as_millis()
                );
                return messages;
            }
            Err(Unread::Denied) => {
                eprintln!(
                    "ipkvm-os-services: accessibility not available: this build has no \
                     Accessibility grant"
                );
                AccessibilityStatus::Denied
            }
            Err(Unread::Failed(reason)) => {
                eprintln!("ipkvm-os-services: accessibility failed: {reason}");
                AccessibilityStatus::Failed
            }
        };
        vec![refusal(request.request_id, status)]
    }

    fn read(
        request: &AccessibilityRequest,
        picked: Option<String>,
        deadline: Instant,
    ) -> Result<Tree, Unread> {
        // The KVM's own capture shows the KVM display, whatever display the
        // user picked for the sender's capture.
        let picked = picked.filter(|_| !request.kvm_display);
        let display = shown_display(picked).map_err(Unread::Failed)?;
        let mut tree = Tree::new(display, request, deadline);
        platform::read(&mut tree)?;
        Ok(tree)
    }

    /// The display that the KVM shows, in the coordinates of the controls:
    /// the picked display, or else the KVM display.
    fn shown_display(picked: Option<String>) -> Result<Bounds, String> {
        let displays = Display::all().map_err(|error| error.to_string())?;
        let display = DisplaySelector::new(picked)
            .select(displays)
            .map_err(|error| error.to_string())?
            .ok_or("the display is not connected")?;
        platform::display_bounds(&display)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_kvm_that_did_not_allow_the_service_gets_no_tree() {
        let (answers, answered) = mpsc::channel();
        let request = AccessibilityRequest {
            request_id: 3,
            kvm_display: false,
            picture: (1280, 720),
            area: None,
            max_elements: 100,
            time_limit_ms: 0,
        };
        get(request, None, false, move |tree| {
            let _ = answers.send(tree);
        });
        assert_eq!(
            answered.try_iter().collect::<Vec<_>>(),
            [refusal(3, AccessibilityStatus::Unsupported)]
        );
    }

    #[test]
    fn an_answer_does_not_follow_the_withdrawal_of_the_service() {
        let (answers, answered) = mpsc::channel();
        let withdrawals = Withdrawals::default();
        let send = move |answer| answers.send(answer).unwrap();
        let before = withdrawals.until_withdrawn(send.clone());
        before(1);
        withdrawals.withdraw(|| send(2));
        before(3);
        // The KVM allowed the service again: the read from before the
        // withdrawal still has no answer, and a new read has one.
        let after = withdrawals.until_withdrawn(send.clone());
        before(4);
        after(5);
        assert_eq!(answered.try_iter().collect::<Vec<_>>(), [1, 2, 5]);
    }
}
