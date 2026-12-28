//! How a connection ends. Nothing signs the close frame, so the viewer only
//! shows what it says.

use std::{error::Error, fmt};
use tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};

/// The most that the reason in a close frame can have, in bytes.
const LONGEST_REASON: usize = 123;

/// The ends that a viewer tells apart by their code. After each of them it
/// connects again only when its user says so. Every other end has the code 1011
/// and a reason for the user, and the viewer tries again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// The viewer is not known, or did not sign its offer. It does not learn
    /// which of the two.
    NotKnown,
    /// No code is valid, or the viewer has another one.
    NoCode,
    /// Another viewer took the place.
    TakenOver,
}

impl fmt::Display for End {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotKnown => "the viewer is not known",
            Self::NoCode => "the viewer has no valid code",
            Self::TakenOver => "another viewer takes its place",
        })
    }
}

impl Error for End {}

/// The end of the connection for this reason, which the viewer shows. Advice
/// after a semicolon is left out where it does not fit, since half a command
/// helps nobody. The log has it.
pub fn end(error: &(dyn Error + 'static)) -> CloseFrame {
    let code = error.downcast_ref().map(|end| match end {
        End::NotKnown => 4401,
        End::NoCode => 4403,
        End::TakenOver => 4409,
    });
    if let Some(code) = code {
        return frame(code.into(), "");
    }
    let reason = error.to_string();
    let mut shown = &reason[..reason.floor_char_boundary(LONGEST_REASON)];
    if shown.len() < reason.len() {
        shown = shown.rsplit_once("; ").map_or(shown, |(why, _)| why);
    }
    frame(CloseCode::Error, shown)
}

/// The end of the connection after an answer that says it all.
pub fn answered() -> CloseFrame {
    frame(CloseCode::Normal, "")
}

fn frame(code: CloseCode, reason: &str) -> CloseFrame {
    let reason = reason.into();
    CloseFrame { code, reason }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_says_as_much_as_a_close_frame_holds() {
        let shown = |reason: &str| {
            let CloseFrame { code, reason } = end(&*Box::<dyn Error>::from(reason));
            assert_eq!(code, CloseCode::Error);
            reason.to_string()
        };
        let reason = "no display shows a picture";
        assert_eq!(shown(reason), reason);
        // A character of two bytes would be cut in half.
        let long = format!("{}ü and more", "x".repeat(LONGEST_REASON - 1));
        assert_eq!(shown(&long), "x".repeat(LONGEST_REASON - 1));
        let advice = format!("{reason}; run this: {long}");
        assert_eq!(shown(&advice), reason);
    }
}
