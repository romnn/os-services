//! The shared clipboard. The KVM reads the clipboard for its copy action
//! and writes it for its paste action, while clipboard sharing is on in
//! its settings. Only text crosses to a KVM, and content a password manager
//! marks as concealed is never read. A direct viewer can also request the
//! file list when the computer allows it.

use crate::protocol::{
    ClipboardCapabilities, ClipboardReply, ClipboardStatus, ControlRecord, GuestOs,
    CLIPBOARD_MAX_TEXT,
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex, OnceLock,
    },
    thread,
    time::Duration,
};

/// A clipboard call that hangs (an unresponsive X11 selection owner, a locked
/// Windows clipboard) must not stall the USB control loop. The request is
/// answered as failed and the worker is replaced, leaving the stuck call on
/// the abandoned thread so the next request starts clean.
const CALL_TIMEOUT: Duration = Duration::from_millis(1500);

/// Clipboard handles are not Send on every platform, and on X11 the pasted
/// text lives only as long as the handle that set it. One thread owns the
/// handle and serves every request until a call hangs and it is replaced.
enum Request {
    /// None when the clipboard does not open, else whether the handle has a
    /// primary selection.
    Probe(mpsc::Sender<Option<bool>>),
    /// A probe that logs nothing when the clipboard does not open.
    Recheck(mpsc::Sender<Option<bool>>),
    Get(mpsc::Sender<GetResult>),
    Files(mpsc::Sender<Option<Vec<PathBuf>>>),
    Set(String, mpsc::Sender<ClipboardStatus>),
}

pub struct GetResult {
    pub status: ClipboardStatus,
    pub truncated: bool,
    pub text: String,
    /// The clipboard holds nothing at all, as after a restart of the
    /// computer. The status Empty also stands for a picture or files.
    pub nothing: bool,
}

static WORKER: OnceLock<Mutex<mpsc::Sender<Request>>> = OnceLock::new();

/// A write also sets the primary selection: the capability this session
/// registered with.
static WRITES_PRIMARY: AtomicBool = AtomicBool::new(false);

/// Advertises access only when the clipboard opens, so a guest without one
/// (a Linux session whose compositor exposes no clipboard, say) sends no
/// capability and the KVM keeps its keystroke and screen-text fallbacks.
///
/// On Linux no one shortcut pastes everywhere: a terminal takes Ctrl+V for
/// a control character. Shift+Insert pastes in both, the primary selection
/// in a terminal and the clipboard elsewhere, so for a KVM that takes the
/// flag (`kvm_takes_primary`) a write sets both.
pub fn capabilities(kvm_takes_primary: bool) -> ClipboardCapabilities {
    advertised(call(Request::Probe, None), kvm_takes_primary)
}

/// `capabilities` for the probes that follow a failed start. It logs
/// nothing when the clipboard does not open, so those probes stay quiet.
pub fn recheck(kvm_takes_primary: bool) -> ClipboardCapabilities {
    advertised(try_call(Request::Recheck).flatten(), kvm_takes_primary)
}

/// The capabilities for a probe's answer. `write` sets the primary
/// selection exactly when these capabilities say so.
fn advertised(probe: Option<bool>, kvm_takes_primary: bool) -> ClipboardCapabilities {
    let primary = kvm_takes_primary && probe == Some(true);
    WRITES_PRIMARY.store(primary, Ordering::Release);
    ClipboardCapabilities {
        read: probe.is_some(),
        write: probe.is_some(),
        primary,
        os: guest_os(),
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
use linux::primary_supported;

#[cfg(any(target_os = "macos", windows))]
fn primary_supported() -> bool {
    false
}

/// Sets the clipboard, and the primary selection when the session
/// registered it. A KVM that pastes with Shift+Insert needs both, so a
/// failed write of the primary selection answers Failed. The clipboard
/// still takes the text, for a paste by hand.
fn write(clipboard: &mut arboard::Clipboard, text: String) -> ClipboardStatus {
    #[cfg(not(any(target_os = "macos", windows)))]
    let primary = if WRITES_PRIMARY.load(Ordering::Acquire) {
        use arboard::{LinuxClipboardKind, SetExtLinux};
        clipboard
            .set()
            .clipboard(LinuxClipboardKind::Primary)
            .text(text.clone())
    } else {
        Ok(())
    };
    #[cfg(any(target_os = "macos", windows))]
    let primary: Result<(), arboard::Error> = Ok(());
    match (clipboard.set_text(text), primary) {
        (Ok(()), Ok(())) => ClipboardStatus::Ok,
        (Ok(()), Err(err)) => {
            eprintln!("ipkvm-os-services: primary selection write failed: {err}");
            ClipboardStatus::Failed
        }
        (Err(err), _) => {
            eprintln!("ipkvm-os-services: clipboard write failed: {err}");
            status_for(&err)
        }
    }
}

fn guest_os() -> GuestOs {
    if cfg!(windows) {
        GuestOs::Windows
    } else if cfg!(target_os = "macos") {
        GuestOs::MacOs
    } else {
        GuestOs::Linux
    }
}

/// Answers a clipboard control record; any other record yields None. While
/// sharing is off on the KVM it sends no requests; one that arrives anyway
/// is answered Unsupported and no text leaves the guest.
pub fn answer(record: &ControlRecord, enabled: bool) -> Option<ClipboardReply> {
    match record {
        ControlRecord::ClipboardGet { request_id } => {
            let result = get(enabled);
            Some(ClipboardReply::Content {
                request_id: *request_id,
                status: result.status,
                truncated: result.truncated,
                text: result.text,
            })
        }
        ControlRecord::ClipboardSet { request_id, text } => Some(ClipboardReply::Status {
            request_id: *request_id,
            status: set(text.clone(), enabled),
        }),
        _ => None,
    }
}

/// Reads the clipboard if sharing is `enabled`.
pub fn get(enabled: bool) -> GetResult {
    let result = if enabled {
        call(Request::Get, without_text(ClipboardStatus::Failed))
    } else {
        without_text(ClipboardStatus::Unsupported)
    };
    log_answer("get", result.status, result.text.len());
    result
}

/// The entire selection for a direct copy, or None if the desktop could
/// not supply it in time.
pub fn files() -> Option<Vec<PathBuf>> {
    call(Request::Files, None)
}

#[cfg(any(target_os = "macos", windows))]
fn file_list(clipboard: &mut arboard::Clipboard) -> Option<Vec<PathBuf>> {
    clipboard.get().file_list().ok()
}

/// Writes the clipboard if sharing is `enabled`.
pub fn set(text: String, enabled: bool) -> ClipboardStatus {
    let bytes = text.len();
    let status = if enabled {
        call(|reply| Request::Set(text, reply), ClipboardStatus::Failed)
    } else {
        ClipboardStatus::Unsupported
    };
    log_answer("set", status, bytes);
    status
}

/// The log shows whether a copy or a paste reached the sender. The text
/// itself is never logged.
fn log_answer(direction: &str, status: ClipboardStatus, bytes: usize) {
    eprintln!("ipkvm-os-services: clipboard {direction} status={status:?} bytes={bytes}");
}

/// The wait, in seconds, before each of the ten probes that follow a failed
/// probe at the session's start. A desktop that is still starting opens its
/// clipboard a few seconds later, so the first waits are short. Each probe
/// that times out stalls the session for CALL_TIMEOUT and leaves a stuck
/// thread, so the waits grow and the probes stop after about six minutes.
const RETRY_WAITS: [u64; 10] = [2, 4, 8, 16, 32, 60, 60, 60, 60, 60];

/// When to probe again for a clipboard that did not open at the session's
/// start. The default has no probe due.
#[derive(Default)]
pub struct Retry {
    next: Option<std::time::Instant>,
    failed: usize,
}

impl Retry {
    pub fn due(&self, now: std::time::Instant) -> bool {
        self.next.is_some_and(|next| now >= next)
    }

    /// Records a failed probe at `now`; false when no probe follows.
    pub fn failed(&mut self, now: std::time::Instant) -> bool {
        self.next = RETRY_WAITS
            .get(self.failed)
            .map(|&wait| now + Duration::from_secs(wait));
        self.failed += 1;
        self.next.is_some()
    }
}

/// Runs one request on the worker and yields `fallback` when no answer
/// arrives in time, replacing the worker so the next request starts clean.
/// A worker that died takes the same path: its reply channel closes at once.
fn call<T>(request: impl FnOnce(mpsc::Sender<T>) -> Request, fallback: T) -> T {
    try_call(request).unwrap_or_else(|| {
        eprintln!("ipkvm-os-services: clipboard worker did not answer; replacing it");
        fallback
    })
}

/// `call` without the log line: None when no answer arrives in time.
fn try_call<T>(request: impl FnOnce(mpsc::Sender<T>) -> Request) -> Option<T> {
    let worker = WORKER.get_or_init(|| Mutex::new(spawn()));
    dispatch(worker, request, spawn)
}

fn dispatch<T>(
    worker: &Mutex<mpsc::Sender<Request>>,
    request: impl FnOnce(mpsc::Sender<T>) -> Request,
    replace: impl FnOnce() -> mpsc::Sender<Request>,
) -> Option<T> {
    // Keep the lock until the worker answers or is replaced. A write queued
    // behind a stalled file read could otherwise run long after its timeout.
    let mut worker = worker
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (reply, result) = mpsc::channel();
    let _ = worker.send(request(reply));
    match result.recv_timeout(CALL_TIMEOUT) {
        Ok(value) => Some(value),
        Err(_) => {
            *worker = replace();
            None
        }
    }
}

fn spawn() -> mpsc::Sender<Request> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || serve(rx))
        .expect("spawn clipboard thread");
    tx
}

fn serve(requests: mpsc::Receiver<Request>) {
    let mut clipboard: Option<arboard::Clipboard> = None;
    // Whether that handle has a primary selection. The check can wait for
    // the compositor for ever, so it runs here: a caller gives up after
    // CALL_TIMEOUT and replaces this thread.
    let mut primary = false;
    for request in requests {
        if clipboard.is_none() {
            clipboard = match arboard::Clipboard::new() {
                Ok(handle) => {
                    primary = primary_supported();
                    Some(handle)
                }
                Err(err) => {
                    if !matches!(request, Request::Recheck(_)) {
                        eprintln!("ipkvm-os-services: clipboard unavailable: {err}");
                    }
                    None
                }
            };
        }
        match request {
            Request::Probe(reply) | Request::Recheck(reply) => {
                let _ = reply.send(clipboard.is_some().then_some(primary));
            }
            Request::Get(reply) => {
                let result = match clipboard.as_mut() {
                    Some(handle) => read(handle),
                    None => without_text(ClipboardStatus::Unsupported),
                };
                let _ = reply.send(result);
            }
            Request::Files(reply) => {
                let _ = reply.send(clipboard.as_mut().and_then(file_list));
            }
            Request::Set(text, reply) => {
                let status = match clipboard.as_mut() {
                    Some(handle) => write(handle, text),
                    None => ClipboardStatus::Unsupported,
                };
                let _ = reply.send(status);
            }
        }
    }
}

/// What the concealed-content check found. Password managers flag secrets so
/// clipboard tools leave them alone.
enum Checked {
    /// The clipboard holds nothing.
    Nothing,
    /// A password manager marked the content as secret.
    Secret,
    /// Not marked. The text, if there is one, is from the content that was
    /// checked: another program can copy a secret at any time.
    Read(Option<String>),
}

/// Why a text is not given that may not be the one that was checked.
#[cfg(not(windows))]
const CHANGED: &str = "another program changed the clipboard meanwhile";

/// A clipboard whose mark cannot be checked is not read either.
fn read(clipboard: &mut arboard::Clipboard) -> GetResult {
    let text = match checked(clipboard) {
        Ok(Checked::Nothing) => {
            return GetResult {
                nothing: true,
                ..without_text(ClipboardStatus::Empty)
            }
        }
        Ok(Checked::Secret) => return without_text(ClipboardStatus::Denied),
        Ok(Checked::Read(text)) => text.unwrap_or_default(),
        Err(err) => {
            eprintln!("ipkvm-os-services: clipboard read failed: {err}");
            return without_text(ClipboardStatus::Failed);
        }
    };
    if text.is_empty() {
        return without_text(ClipboardStatus::Empty);
    }
    let (text, truncated) = truncate(text);
    GetResult {
        status: ClipboardStatus::Ok,
        truncated,
        text,
        nothing: false,
    }
}

/// The text that arboard reads, if there is one.
#[cfg(not(windows))]
fn text(clipboard: &mut arboard::Clipboard) -> Result<Option<String>, arboard::Error> {
    match clipboard.get_text() {
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        text => text.map(Some),
    }
}

pub fn without_text(status: ClipboardStatus) -> GetResult {
    GetResult {
        status,
        truncated: false,
        text: String::new(),
        nothing: false,
    }
}

/// Denied is reserved for concealed content, so every OS error, a locked
/// clipboard included, reports as Failed.
fn status_for(err: &arboard::Error) -> ClipboardStatus {
    match err {
        arboard::Error::ClipboardNotSupported => ClipboardStatus::Unsupported,
        _ => ClipboardStatus::Failed,
    }
}

/// Cuts at the last character boundary that fits the wire limit.
fn truncate(mut text: String) -> (String, bool) {
    let end = crate::protocol::truncate_utf8(&text, CLIPBOARD_MAX_TEXT).len();
    let truncated = end < text.len();
    text.truncate(end);
    (text, truncated)
}

/// The pasteboard counts the changes of its owner, so it tells whether arboard
/// read what was checked.
#[cfg(target_os = "macos")]
fn checked(clipboard: &mut arboard::Clipboard) -> Result<Checked, Box<dyn std::error::Error>> {
    use std::os::raw::{c_int, c_long};
    extern "C" {
        fn PasteboardCheck() -> c_int;
        fn PasteboardChanges() -> c_long;
    }
    let changes = unsafe { PasteboardChanges() };
    let text = match unsafe { PasteboardCheck() } {
        0 => return Ok(Checked::Nothing),
        1 => return Ok(Checked::Secret),
        2 => text(clipboard)?,
        _ => return Err("the pasteboard does not list its types".into()),
    };
    if unsafe { PasteboardChanges() } != changes {
        return Err(CHANGED.into());
    }
    Ok(Checked::Read(text))
}

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::checked;

#[cfg(not(any(target_os = "macos", windows)))]
mod linux;
#[cfg(not(any(target_os = "macos", windows)))]
use linux::{checked, file_list};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_during_a_stalled_file_read_goes_to_the_replacement() {
        let (first, stalled) = mpsc::channel();
        let (replacement, ready) = mpsc::channel();
        let worker = Mutex::new(first);
        thread::scope(|scope| {
            let read = scope.spawn(|| dispatch(&worker, Request::Files, || replacement));
            let Request::Files(late) = stalled.recv_timeout(CALL_TIMEOUT).unwrap() else {
                panic!("expected a file read");
            };
            let write = scope.spawn(|| {
                dispatch(
                    &worker,
                    |reply| Request::Set("new".into(), reply),
                    || panic!("the replacement should answer"),
                )
            });

            let Request::Set(text, reply) = ready.recv_timeout(2 * CALL_TIMEOUT).unwrap() else {
                panic!("expected a text write");
            };
            assert_eq!(text, "new");
            reply.send(ClipboardStatus::Ok).unwrap();
            assert_eq!(write.join().unwrap(), Some(ClipboardStatus::Ok));
            assert!(read.join().unwrap().is_none());

            // When the old worker resumes, there is no write left to replay.
            assert!(late.send(None).is_err());
            assert!(matches!(
                stalled.try_recv(),
                Err(mpsc::TryRecvError::Disconnected)
            ));
        });
    }

    #[test]
    fn truncates_on_character_boundary() {
        // A three-byte character never divides the limit evenly, so the cut
        // must step back to the previous boundary.
        let text = "€".repeat(CLIPBOARD_MAX_TEXT / 3 + 1);
        let (cut, truncated) = truncate(text);
        assert!(truncated);
        assert_eq!(cut.len(), CLIPBOARD_MAX_TEXT - CLIPBOARD_MAX_TEXT % 3);
        assert!(cut.chars().all(|c| c == '€'));

        let (kept, truncated) = truncate("short".to_owned());
        assert!(!truncated);
        assert_eq!(kept, "short");
    }

    #[test]
    fn probes_ten_more_times_over_six_minutes_after_a_failed_start() {
        // The control loop asks whether a probe is due on each pass; here
        // every pass is 100 ms apart and every probe fails.
        let start = std::time::Instant::now();
        let mut retry = Retry::default();
        assert!(!retry.due(start));
        retry.failed(start);
        let mut probes = vec![Duration::ZERO];
        let mut stopped = 0;
        let mut elapsed = Duration::ZERO;
        while elapsed < Duration::from_secs(60 * 60) {
            elapsed += Duration::from_millis(100);
            if retry.due(start + elapsed) {
                probes.push(elapsed);
                if !retry.failed(start + elapsed) {
                    stopped += 1;
                }
            }
        }

        // The probe at the session's start and ten more, the last 362 s
        // after the first; the retry stops once.
        assert_eq!(probes.len(), 11);
        assert_eq!(probes[1], Duration::from_secs(2));
        assert_eq!(probes[10], Duration::from_secs(362));
        assert_eq!(stopped, 1);
        // A desktop that starts slowly gets short waits first; later waits
        // are never shorter than the one before.
        let waits: Vec<_> = probes.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert!(waits.windows(2).all(|pair| pair[1] >= pair[0]));
    }

    #[test]
    fn refuses_requests_while_sharing_is_off() {
        assert_eq!(
            answer(&ControlRecord::ClipboardGet { request_id: 3 }, false),
            Some(ClipboardReply::Content {
                request_id: 3,
                status: ClipboardStatus::Unsupported,
                truncated: false,
                text: String::new(),
            })
        );
        assert_eq!(
            answer(
                &ControlRecord::ClipboardSet {
                    request_id: 4,
                    text: "secret".into(),
                },
                false,
            ),
            Some(ClipboardReply::Status {
                request_id: 4,
                status: ClipboardStatus::Unsupported,
            })
        );
    }
}
