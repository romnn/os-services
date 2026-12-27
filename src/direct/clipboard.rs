//! The clipboard for a viewer, on a thread of its own: the program that holds
//! it can take a while to hand it over, and the network does not wait.

use crate::protocol::{ClipboardCapabilities, ClipboardStatus};
use crate::services::clipboard::{self, GetResult};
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
    request: Request,
}

enum Request {
    Get,
    Set(String),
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
        self.call(id, Request::Get);
    }

    pub fn set(&self, id: Value, text: String) {
        self.call(id, Request::Set(text));
    }

    fn call(&self, id: Value, request: Request) {
        let _ = self.calls.send(Call { id, request });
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
        for Call { id, request } in &session.calls {
            let result = match request {
                Request::Get => content(clipboard::get(true)),
                Request::Set(text) => json!({"status": name(clipboard::set(text, true))}),
            };
            session.put(Output::Result { id, result }, waker);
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

/// The result that a KVM gives the viewer for this content, and `nothing`, for
/// which the protocol with a KVM has no place. It lets the viewer send a text
/// again that the computer lost in a restart, without replacing a picture or
/// files.
fn content(content: GetResult) -> Value {
    let GetResult {
        status,
        truncated,
        text,
        nothing,
    } = content;
    json!({"status": name(status), "truncated": truncated, "text": text, "nothing": nothing})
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
    use crate::services::clipboard::without_text;

    #[test]
    fn the_viewer_gets_the_result_of_a_kvm_and_whether_nothing_is_there() {
        let text = GetResult {
            truncated: true,
            text: "text".into(),
            ..without_text(ClipboardStatus::Ok)
        };
        let expected = json!({"status": "ok", "truncated": true, "text": "text", "nothing": false});
        assert_eq!(content(text), expected);

        let empty = GetResult {
            nothing: true,
            ..without_text(ClipboardStatus::Empty)
        };
        let expected = json!({"status": "empty", "truncated": false, "text": "", "nothing": true});
        assert_eq!(content(empty), expected);

        // Empty alone is a picture or files.
        use ClipboardStatus::{Denied, Empty, Failed};
        for status in [Empty, Denied, Failed] {
            assert_eq!(content(without_text(status))["nothing"], json!(false));
        }
    }
}
