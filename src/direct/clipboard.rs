//! The clipboard for a viewer, on a thread of its own: the program that holds
//! it can take a while to hand it over, and the network does not wait.

use crate::protocol::{ClipboardCapabilities, ClipboardReply, ClipboardStatus, ControlRecord};
use crate::services::clipboard;
use mio::Waker;
use serde_json::{json, Value};
use std::sync::mpsc;

/// The network's end of a viewer's clipboard.
pub struct Clipboard {
    calls: mpsc::Sender<Call>,
    output: mpsc::Receiver<Output>,
}

/// The thread's end of a viewer's clipboard.
pub struct Session {
    calls: mpsc::Receiver<Call>,
    output: mpsc::Sender<Output>,
}

struct Call {
    /// The ID that the viewer gave its call.
    id: Value,
    record: ControlRecord,
}

pub enum Output {
    /// What the viewer can do with the clipboard. This comes first, and only
    /// once.
    Opened(ClipboardCapabilities),
    /// The result of the viewer's call with this ID.
    Result { id: Value, result: Value },
}

impl Clipboard {
    pub fn new() -> (Self, Session) {
        let (calls, received) = mpsc::channel();
        let (sender, output) = mpsc::channel();
        let session = Session {
            calls: received,
            output: sender,
        };
        (Self { calls, output }, session)
    }

    pub fn get(&self, id: Value) {
        self.call(id, ControlRecord::ClipboardGet { request_id: 0 });
    }

    pub fn set(&self, id: Value, text: String) {
        let request_id = 0;
        self.call(id, ControlRecord::ClipboardSet { request_id, text });
    }

    /// The ID in the record is for a KVM. The viewer's own goes beside it.
    fn call(&self, id: Value, record: ControlRecord) {
        let _ = self.calls.send(Call { id, record });
    }

    /// The next output, if there is one.
    pub fn next(&self) -> Option<Output> {
        self.output.try_recv().ok()
    }
}

/// Serves the sessions one after the other: the service underneath takes one
/// caller at a time. `waker` tells the network of each output.
pub fn run(sessions: mpsc::Receiver<Session>, waker: &Waker) {
    for session in sessions {
        // The primary selection is for a KVM, which types the shortcut that
        // pastes it.
        session.put(Output::Opened(clipboard::capabilities(false)), waker);
        for Call { id, record } in &session.calls {
            if let Some(reply) = clipboard::answer(&record, true) {
                let result = result(reply);
                session.put(Output::Result { id, result }, waker);
            }
        }
    }
}

impl Session {
    /// Hands `output` to the network, unless the viewer is gone.
    fn put(&self, output: Output, waker: &Waker) {
        if self.output.send(output).is_ok() {
            let _ = waker.wake();
        }
    }
}

/// The result that a KVM gives the viewer for this reply.
fn result(reply: ClipboardReply) -> Value {
    match reply {
        ClipboardReply::Content {
            status,
            truncated,
            text,
            ..
        } => json!({"status": name(status), "truncated": truncated, "text": text}),
        ClipboardReply::Status { status, .. } => json!({"status": name(status)}),
    }
}

fn name(status: ClipboardStatus) -> &'static str {
    match status {
        ClipboardStatus::Ok => "ok",
        ClipboardStatus::Unsupported => "unsupported",
        ClipboardStatus::Empty => "empty",
        ClipboardStatus::Denied => "denied",
        ClipboardStatus::Failed => "failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_viewer_gets_the_results_of_a_kvm() {
        let content = ClipboardReply::Content {
            request_id: 0,
            status: ClipboardStatus::Ok,
            truncated: true,
            text: "text".into(),
        };
        let expected = json!({"status": "ok", "truncated": true, "text": "text"});
        assert_eq!(result(content), expected);

        let refused = ClipboardReply::Status {
            request_id: 0,
            status: ClipboardStatus::Failed,
        };
        assert_eq!(result(refused), json!({"status": "failed"}));
    }
}
