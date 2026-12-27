//! The check for a secret on Windows. It reads the text too, while it holds the
//! clipboard open: no other program can put a secret there in between.

use super::Checked;
use clipboard_win::{
    formats::CF_UNICODETEXT, is_format_avail, register_format, Clipboard, Unicode,
};
use std::{error::Error, thread, time::Duration};

/// The format that a password manager adds to what it copies.
const MARK: &str = "ExcludeClipboardContentFromMonitorProcessing";

/// arboard would open the clipboard anew, so it does not read here.
pub fn checked(_: &mut arboard::Clipboard) -> Result<Checked, Box<dyn Error>> {
    let _open = open()?;
    let mark = register_format(MARK).ok_or("no format for the mark of a secret")?;
    if is_format_avail(mark.get()) {
        return Ok(Checked::Secret);
    }
    if !is_format_avail(CF_UNICODETEXT) {
        return Ok(Checked::Read(None));
    }
    Ok(Checked::Read(Some(clipboard_win::get(Unicode)?)))
}

/// Opens the clipboard, which only one program at a time can. Another one holds
/// it for a moment, so this tries as often as arboard does.
fn open() -> Result<Clipboard, clipboard_win::ErrorCode> {
    for _ in 0..5 {
        if let Ok(open) = Clipboard::new() {
            return Ok(open);
        }
        thread::sleep(Duration::from_millis(5));
    }
    Clipboard::new()
}
