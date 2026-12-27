//! The messages that set a connection up, in the form a JetKVM and its
//! viewers use: JSON on the WebSocket, with the session descriptions in
//! base64.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::error::Error;
use tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};

/// The most that the reason in a close frame can have, in bytes.
const LONGEST_REASON: usize = 123;
/// The code in the close frame for a viewer whose place another one's offer
/// takes. It connects again only when its user says so, or the two would replace
/// each other for as long as they run. Every other end has the code 1011 and a
/// reason for the user, and the viewer tries again.
const TAKEN_OVER: u16 = 4409;

/// A message from the viewer.
#[derive(Debug, PartialEq, Eq)]
pub enum Signal {
    /// The viewer's session description.
    Offer(String),
    /// One address the viewer can be reached at, in the form of an SDP
    /// candidate line.
    Candidate(String),
    /// Nothing this service acts on.
    Other,
}

pub fn decode(text: &str) -> Result<Signal, Box<dyn Error>> {
    let message: Value = serde_json::from_str(text)?;
    let field = |pointer| message.pointer(pointer).and_then(Value::as_str);
    match field("/type") {
        Some("offer") => {
            let encoded = field("/data/sd").ok_or("the offer has no session description")?;
            let description: Value = serde_json::from_slice(&STANDARD.decode(encoded)?)?;
            let sdp = description["sdp"].as_str();
            Ok(Signal::Offer(sdp.ok_or("the offer has no sdp")?.to_owned()))
        }
        Some("new-ice-candidate") => Ok(field("/data/candidate")
            // The empty one says that no more follow.
            .filter(|candidate| !candidate.is_empty())
            .map_or(Signal::Other, |candidate| {
                Signal::Candidate(candidate.to_owned())
            })),
        _ => Ok(Signal::Other),
    }
}

/// The first message to a viewer, which waits for it. The source says that this
/// is a computer and no KVM, before the viewer offers what it takes.
pub fn metadata() -> String {
    let version = crate::protocol::SENDER_VERSION;
    let data = json!({"deviceVersion": version, "source": "guest"});
    json!({"type": "device-metadata", "data": data}).to_string()
}

pub fn answer(sdp: &str) -> String {
    let description = json!({"type": "answer", "sdp": sdp}).to_string();
    json!({"type": "answer", "data": STANDARD.encode(description)}).to_string()
}

/// The end of the connection for this reason, which the viewer shows. Advice
/// after a semicolon is left out where it does not fit, since half a command
/// helps nobody. The log has it.
pub fn end(reason: &str) -> CloseFrame {
    let mut shown = &reason[..reason.floor_char_boundary(LONGEST_REASON)];
    if shown.len() < reason.len() {
        shown = shown.rsplit_once("; ").map_or(shown, |(why, _)| why);
    }
    CloseFrame {
        code: CloseCode::Error,
        reason: shown.into(),
    }
}

/// The end of the connection for a viewer whose place another one takes.
pub fn taken_over() -> CloseFrame {
    CloseFrame {
        code: TAKEN_OVER.into(),
        reason: "".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_message_says_what_this_is() {
        let message: Value = serde_json::from_str(&metadata()).unwrap();
        assert_eq!(message["type"], "device-metadata");
        assert_eq!(message["data"]["source"], "guest");
        assert!(message["data"]["deviceVersion"].is_string());
    }

    #[test]
    fn the_end_says_as_much_as_a_close_frame_holds() {
        let reason = "no display shows a picture";
        assert_eq!(end(reason).reason.as_str(), reason);
        // A character of two bytes would be cut in half.
        let long = format!("{}ü and more", "x".repeat(LONGEST_REASON - 1));
        assert_eq!(end(&long).reason.as_str(), "x".repeat(LONGEST_REASON - 1));
        let advice = format!("{reason}; run this: {long}");
        assert_eq!(end(&advice).reason.as_str(), reason);
    }

    #[test]
    fn decodes_what_a_viewer_sends() {
        let sd = STANDARD.encode(r#"{"type":"offer","sdp":"v=0\r\n"}"#);
        let offer = json!({"type": "offer", "data": {"sd": sd}}).to_string();
        assert_eq!(decode(&offer).unwrap(), Signal::Offer("v=0\r\n".into()));

        let candidate = |line: &str| {
            let data = json!({"candidate": line, "sdpMid": "0"});
            json!({"type": "new-ice-candidate", "data": data}).to_string()
        };
        let line = "candidate:1 1 udp 1 100.64.0.2 5000 typ host";
        assert_eq!(
            decode(&candidate(line)).unwrap(),
            Signal::Candidate(line.into())
        );
        assert_eq!(decode(&candidate("")).unwrap(), Signal::Other);
        assert_eq!(decode(r#"{"type":"ping"}"#).unwrap(), Signal::Other);

        assert!(decode("not json").is_err());
        assert!(decode(r#"{"type":"offer","data":{}}"#).is_err());
    }
}
