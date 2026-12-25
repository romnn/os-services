//! The clipboard for a viewer, on a thread of its own: the program that holds
//! it can take a while to hand it over, and the network does not wait.

use crate::protocol::{ClipboardReply, ClipboardStatus, ControlRecord};
use crate::services::clipboard;
use mio::Waker;
use serde_json::{json, Value};
use std::{
    sync::{mpsc, Arc},
    thread,
};

/// The network's end of a viewer's clipboard. The thread ends once it is
/// dropped.
pub struct Clipboard {
    calls: mpsc::Sender<Call>,
    output: mpsc::Receiver<Output>,
}

struct Call {
    id: Value,
    record: ControlRecord,
}

pub enum Output {
    /// What the viewer can do with the clipboard. This comes first, and only
    /// once.
    Allows(Value),
    /// The answer to a call.
    Answer(Value),
}

impl Clipboard {
    /// Starts the thread. `waker` tells the network of each output.
    pub fn open(waker: Arc<Waker>) -> Self {
        let (calls, received) = mpsc::channel();
        let (sender, output) = mpsc::channel();
        thread::spawn(move || {
            // A viewer has no use for the primary selection: it does not type
            // the shortcut that pastes it, as a KVM does.
            let opened = clipboard::capabilities(false);
            let allows = json!({"read": opened.read, "write": opened.write});
            let answers = received.into_iter().map(answer).map(Output::Answer);
            for output in std::iter::once(Output::Allows(allows)).chain(answers) {
                if sender.send(output).is_err() {
                    return;
                }
                let _ = waker.wake();
            }
        });
        Self { calls, output }
    }

    /// Takes a viewer's call if it is for the clipboard.
    pub fn take(&self, method: &str, id: &Value, params: &Value) -> bool {
        let Some(record) = record(method, params) else {
            return false;
        };
        let id = id.clone();
        self.calls.send(Call { id, record }).is_ok()
    }

    /// The next output, if there is one.
    pub fn next(&self) -> Option<Output> {
        self.output.try_recv().ok()
    }
}

/// What a KVM would send to the service for this call. The answers come in
/// the order of the calls, so the record needs no ID of its own.
fn record(method: &str, params: &Value) -> Option<ControlRecord> {
    let request_id = 0;
    match method {
        "guestClipboardGet" => Some(ControlRecord::ClipboardGet { request_id }),
        "guestClipboardSet" => {
            let text = params["text"].as_str()?.to_owned();
            Some(ControlRecord::ClipboardSet { request_id, text })
        }
        _ => None,
    }
}

fn answer(Call { id, record }: Call) -> Value {
    let result = clipboard::answer(&record, true).map(result);
    json!({"jsonrpc": "2.0", "id": id, "result": result})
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
    fn only_calls_for_the_clipboard_are_taken() {
        let get = ControlRecord::ClipboardGet { request_id: 0 };
        assert_eq!(record("guestClipboardGet", &json!({})), Some(get));
        let set = ControlRecord::ClipboardSet {
            request_id: 0,
            text: "a \"text\"\n".into(),
        };
        let params = json!({"text": "a \"text\"\n"});
        assert_eq!(record("guestClipboardSet", &params), Some(set));

        assert_eq!(record("guestClipboardSet", &json!({})), None);
        assert_eq!(record("getVideoState", &json!({})), None);
    }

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
