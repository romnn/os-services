//! The clipboard for a viewer, on a thread of its own: the program that holds
//! it can take a while to hand it over, and the network does not wait.

use super::viewer::LARGEST_MESSAGE;
use crate::protocol::{ClipboardCapabilities, ClipboardStatus};
use crate::services::clipboard::{self, Access, GetResult};
use mio::Waker;
use serde_json::{json, Value};
use std::sync::mpsc;

/// The most that a result can have of a message. The rest is for the ID that the
/// viewer gave its call.
const LONGEST_RESULT: usize = LARGEST_MESSAGE - 1024;

/// The network's end of a viewer's clipboard.
pub struct Clipboard {
    calls: mpsc::Sender<Call>,
    output: mpsc::Receiver<Output>,
}

/// The thread's end of a viewer's clipboard.
pub struct Session {
    calls: mpsc::Receiver<Call>,
    pub(super) output: mpsc::Sender<Output>,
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
        // A viewer can send Shift+Insert itself. A Linux terminal pastes
        // the primary selection on that shortcut.
        let allowed = clipboard::capabilities(true);
        session.put(Output::Opened(allowed), waker);
        for Call { id, request } in &session.calls {
            let access = Access::default();
            let result = match request {
                Request::Get => content(access.snapshot()),
                Request::Set(text) => {
                    json!({"status": name(access.set(text, allowed.primary))})
                }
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
///
/// A text that is too long, as the escapes of JSON can make it, is left out: its
/// start must never pass for the whole.
fn content(content: GetResult) -> Value {
    let GetResult {
        status,
        truncated,
        text,
        nothing,
        count,
        picture,
        formatted,
    } = content;
    let status = name(status);
    let mut whole = json!({"status": status, "truncated": false, "text": text, "nothing": nothing});
    if truncated || whole.to_string().len() > LONGEST_RESULT {
        whole["truncated"] = json!(true);
        whole["text"] = json!("");
        whole["nothing"] = json!(false);
    }
    if let Some(count) = count {
        whole["count"] = json!(count);
        whole["picture"] = json!(picture);
        whole["formatted"] = json!(formatted);
    }
    whole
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
    fn the_viewer_gets_a_text_whole_or_not_at_all() {
        // The longest text that a message with a KVM can have.
        let longest = crate::protocol::CLIPBOARD_MAX_TEXT;
        // Of the last one, each character has an escape of six bytes.
        let [plain, quotes, escapes] = ["a", "\"", "\u{1b}"].map(|text| text.repeat(longest));
        for (text, was_cut, kept) in [
            (&plain, false, &plain),
            (&quotes, false, &quotes),
            (&escapes, false, &String::new()),
            (&plain, true, &String::new()),
        ] {
            let result = content(GetResult {
                truncated: was_cut,
                text: text.clone(),
                ..without_text(ClipboardStatus::Ok)
            });
            let expected = json!({
                "status": "ok", "truncated": text != kept, "text": kept, "nothing": false,
            });
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn a_picture_reply_reports_its_count_without_pixels() {
        let picture = GetResult {
            count: Some(12),
            picture: true,
            ..without_text(ClipboardStatus::Empty)
        };
        assert_eq!(
            content(picture),
            json!({
                "status": "empty", "truncated": false, "text": "", "nothing": false,
                "count": 12, "picture": true, "formatted": false,
            })
        );
    }

    #[test]
    fn the_viewer_learns_whether_nothing_is_there() {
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
