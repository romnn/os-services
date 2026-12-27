//! The check for a secret on Windows. It reads the text too, while it holds the
//! clipboard open: no other program can put a secret there in between.

use super::Checked;
use clipboard_win::{
    count_formats, formats::CF_UNICODETEXT, is_format_avail, raw, register_format, Clipboard,
    ErrorCode, Unicode,
};
use std::{error::Error, thread, time::Duration};
use windows::Win32::Foundation::{SetLastError, ERROR_SUCCESS};

/// The formats that mark a secret by being there: the one of Windows, and the
/// older one of KeePass and others, which asks the programs that watch the
/// clipboard to look away.
const MARKS: [&str; 2] = [
    "ExcludeClipboardContentFromMonitorProcessing",
    "Clipboard Viewer Ignore",
];

/// The formats of Windows that mark one unless their value is 1, which allows
/// what they are about.
const PERMISSIONS: [&str; 2] = ["CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"];

/// arboard would open the clipboard anew, so it does not read here.
pub fn checked(_: &mut arboard::Clipboard) -> Result<Checked, Box<dyn Error>> {
    let _open = open()?;
    if marked()? {
        return Ok(Checked::Secret);
    }
    // SAFETY: this only forgets an earlier error, which would make one of a count of
    // zero.
    unsafe { SetLastError(ERROR_SUCCESS) };
    // Zero as after a start of Windows.
    if count_formats().ok_or_else(ErrorCode::last_system)? == 0 {
        return Ok(Checked::Nothing);
    }
    if !is_format_avail(CF_UNICODETEXT) {
        return Ok(Checked::Read(None));
    }
    Ok(Checked::Read(Some(clipboard_win::get(Unicode)?)))
}

fn marked() -> Result<bool, Box<dyn Error>> {
    let format = |name| register_format(name).ok_or("no format for the mark of a secret");
    for name in MARKS {
        if is_format_avail(format(name)?.get()) {
            return Ok(true);
        }
    }
    for name in PERMISSIONS {
        let format = format(name)?.get();
        if is_format_avail(format) && !allows(format) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the value of a permission is 1 for sure.
fn allows(format: u32) -> bool {
    let mut value = [0; 4];
    matches!(raw::get(format, &mut value), Ok(4)) && u32::from_ne_bytes(value) == 1
}

/// Opens the clipboard, which only one program at a time can. Another one holds
/// it for a moment, so this tries as often as arboard does.
fn open() -> Result<Clipboard, ErrorCode> {
    for _ in 0..5 {
        if let Ok(open) = Clipboard::new() {
            return Ok(open);
        }
        thread::sleep(Duration::from_millis(5));
    }
    Clipboard::new()
}
