//! USB clipboard requests share a queue so a read sees the preceding
//! write even when the previous owner takes time to supply its text.

use super::worker::{ServiceReplier, Worker};
use crate::protocol::{ClipboardReply, ClipboardStatus, Registration, ServiceReply};
use crate::services::clipboard::{capabilities, recheck, Access, CALL_TIMEOUT};
use std::{
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};

/// Admit a copy and a follow-up request even if they arrive in the
/// same pass before the clipboard thread has run.
const QUEUE_SIZE: usize = 2;

/// A desktop that is still starting may open its clipboard later.
/// Space out the probes and stop after about six minutes.
const RETRY_WAITS: [u64; 10] = [2, 4, 8, 16, 32, 60, 60, 60, 60, 60];

pub(super) struct Clipboard {
    calls: Option<mpsc::SyncSender<Call>>,
    sharing: Option<Arc<()>>,
    /// How long a request can take from its arrival on.
    timeout: Duration,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self {
            calls: None,
            sharing: None,
            timeout: CALL_TIMEOUT,
        }
    }
}

pub(super) enum Operation {
    Get,
    Set(String),
}

struct Call {
    request_id: u32,
    operation: Operation,
    access: Access,
}

impl Clipboard {
    pub(super) fn register(&mut self, takes_primary: bool, wire: ServiceReplier) {
        self.start(
            wire,
            move |calls, wire| open(takes_primary, calls, wire),
            Access::set,
        );
    }

    fn start(
        &mut self,
        wire: ServiceReplier,
        open: impl FnOnce(&mpsc::Receiver<Call>, &ServiceReplier) -> Option<bool> + Send + 'static,
        mut set: impl FnMut(Access, String, bool) -> ClipboardStatus + Send + 'static,
    ) {
        let (send, calls) = mpsc::sync_channel(QUEUE_SIZE);
        thread::Builder::new()
            .name("usb-clipboard".into())
            .spawn(move || {
                let primary = open(&calls, &wire);
                for call in calls {
                    wire.reply(ServiceReply::Clipboard(call.answer(primary, &mut set)));
                }
            })
            .expect("spawn USB clipboard thread");
        self.calls = Some(send);
    }

    pub(super) fn enable(&mut self, enabled: bool) {
        if enabled {
            self.sharing.get_or_insert_with(Arc::default);
        } else {
            self.sharing = None;
        }
    }

    pub(super) fn request(&self, request_id: u32, operation: Operation, worker: &Worker) {
        let failure = match (&self.sharing, &self.calls) {
            (Some(grant), Some(calls)) => {
                let call = Call {
                    request_id,
                    operation,
                    access: Access::shared(grant, Instant::now() + self.timeout),
                };
                match calls.try_send(call) {
                    Ok(()) => return,
                    Err(
                        mpsc::TrySendError::Full(call) | mpsc::TrySendError::Disconnected(call),
                    ) => call.operation.refuse(request_id, ClipboardStatus::Failed),
                }
            }
            _ => operation.refuse(request_id, ClipboardStatus::Unsupported),
        };
        worker.reply(ServiceReply::Clipboard(failure));
    }
}

/// Register again only when a later probe opens the clipboard. Until
/// then, answer any requests without touching the desktop.
fn open(takes_primary: bool, calls: &mpsc::Receiver<Call>, wire: &ServiceReplier) -> Option<bool> {
    let allowed = capabilities(takes_primary);
    wire.register(Registration::Clipboard(allowed));
    if allowed.read {
        return Some(allowed.primary);
    }
    eprintln!("ipkvm-os-services: clipboard not available at session start; trying again");
    for wait in RETRY_WAITS {
        let next = Instant::now() + Duration::from_secs(wait);
        while let Some(left) = next.checked_duration_since(Instant::now()) {
            match calls.recv_timeout(left) {
                Ok(call) => wire.reply(ServiceReply::Clipboard(
                    call.operation
                        .refuse(call.request_id, ClipboardStatus::Unsupported),
                )),
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(mpsc::RecvTimeoutError::Timeout) => break,
            }
        }
        let allowed = recheck(takes_primary);
        if allowed.read {
            eprintln!("ipkvm-os-services: clipboard available now; registering it again");
            wire.register(Registration::Clipboard(allowed));
            return Some(allowed.primary);
        }
    }
    eprintln!("ipkvm-os-services: clipboard still not available; stopped trying");
    None
}

impl Call {
    fn answer(
        self,
        primary: Option<bool>,
        set: impl FnOnce(Access, String, bool) -> ClipboardStatus,
    ) -> ClipboardReply {
        let Self {
            request_id,
            operation,
            access,
        } = self;
        let Some(primary) = primary else {
            return operation.refuse(request_id, ClipboardStatus::Unsupported);
        };
        if !access.active() {
            return operation.refuse(request_id, ClipboardStatus::Failed);
        }
        match operation {
            Operation::Get => {
                let result = access.get();
                ClipboardReply::Content {
                    request_id,
                    status: result.status,
                    truncated: result.truncated,
                    text: result.text,
                }
            }
            Operation::Set(text) => ClipboardReply::Status {
                request_id,
                status: set(access, text, primary),
            },
        }
    }
}

impl Operation {
    fn refuse(&self, request_id: u32, status: ClipboardStatus) -> ClipboardReply {
        match self {
            Self::Get => ClipboardReply::Content {
                request_id,
                status,
                truncated: false,
                text: String::new(),
            },
            Self::Set(_) => ClipboardReply::Status { request_id, status },
        }
    }
}

#[cfg(test)]
impl Clipboard {
    /// Hold the clipboard open on the first read, as Windows does
    /// while the previous owner supplies its text.
    /// No request expires before the test ends.
    pub(super) fn hold_first_read(
        &mut self,
        wire: ServiceReplier,
    ) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (started, reading) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        self.timeout = Duration::from_secs(3_600);
        self.start(
            wire,
            |_, _| Some(false),
            crate::services::clipboard::exclusive(started, wait),
        );
        (reading, release)
    }
}
