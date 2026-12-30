//! The shared clipboard. The KVM reads the clipboard for its copy action
//! and writes it for its paste action, while clipboard sharing is on in
//! its settings. Only text crosses to a KVM, and content a password manager
//! marks as concealed is never read. A direct viewer can also request the
//! file list and exchange pictures when the computer allows it.

use crate::protocol::{ClipboardCapabilities, ClipboardStatus, GuestOs, CLIPBOARD_MAX_TEXT};
use jetkvm_desktop_clipboard::{Changes, Clipboard, DecodedPicture, Error, Held};
#[cfg(not(windows))]
use std::sync::{
    atomic::{AtomicBool, Ordering},
    LazyLock,
};
use std::{
    path::PathBuf,
    sync::{mpsc, Arc, Mutex, OnceLock, Weak},
    thread,
    time::{Duration, Instant},
};

/// A clipboard call that hangs (an unresponsive X11 selection owner, a locked
/// Windows clipboard) must not stall the USB control loop. The request is
/// answered as failed and the worker is replaced, leaving the stuck call on
/// the abandoned thread so the next request starts clean.
const CALL_TIMEOUT: Duration = Duration::from_millis(1500);

/// Clipboard handles are not Send on every platform, and arboard serves
/// the X11 selection while a clipboard handle is open. One thread owns
/// all writes until a call hangs and the thread is replaced.
enum Request {
    /// None when the clipboard does not open, else whether the handle has a
    /// primary selection.
    Probe(mpsc::Sender<Option<bool>>),
    /// A probe that logs nothing when the clipboard does not open.
    Recheck(mpsc::Sender<Option<bool>>),
    Files(mpsc::Sender<Option<Vec<PathBuf>>>),
    ReadText(mpsc::Sender<Contents>),
    Snapshot(mpsc::Sender<Contents>),
    Picture {
        picture: DecodedPicture,
        expected: u64,
        access: Access,
        reply: mpsc::Sender<Option<()>>,
    },
    Set {
        text: String,
        access: Access,
        primary: bool,
        reply: mpsc::Sender<ClipboardStatus>,
    },
}

pub struct GetResult {
    pub status: ClipboardStatus,
    pub truncated: bool,
    pub text: String,
    /// The clipboard holds nothing at all, as after a restart of the
    /// computer. The status Empty also stands for a picture or files.
    pub nothing: bool,
    pub count: Option<u64>,
    pub picture: bool,
}

type Contents = Result<(Held, Option<u64>), ClipboardStatus>;

static WORKER: OnceLock<Mutex<mpsc::Sender<Request>>> = OnceLock::new();
static CHANGES: OnceLock<Changes> = OnceLock::new();

/// Advertises access only when the clipboard opens, so a guest without one
/// (a Linux session whose compositor exposes no clipboard, say) sends no
/// capability and the KVM keeps its keystroke and screen-text fallbacks.
///
/// On Linux no one shortcut pastes everywhere: a terminal takes Ctrl+V for
/// a control character. Shift+Insert pastes in both, the primary selection
/// in a terminal and the clipboard elsewhere. A direct viewer can send
/// that shortcut. A KVM must first say it understands the primary flag.
pub fn capabilities(takes_primary: bool) -> ClipboardCapabilities {
    advertised(call(deadline(), Request::Probe, None), takes_primary)
}

/// `capabilities` for the probes that follow a failed start. It logs
/// nothing when the clipboard does not open, so those probes stay quiet.
pub fn recheck(takes_primary: bool) -> ClipboardCapabilities {
    advertised(call(deadline(), Request::Recheck, None), takes_primary)
}

/// The sign-in screen exposes no clipboard.
pub fn unavailable() -> ClipboardCapabilities {
    advertised(None, false)
}

/// The capabilities for a probe's answer. `write` sets the primary
/// selection exactly when these capabilities say so.
fn advertised(probe: Option<bool>, takes_primary: bool) -> ClipboardCapabilities {
    let primary = takes_primary && probe == Some(true);
    ClipboardCapabilities {
        read: probe.is_some(),
        write: probe.is_some(),
        primary,
        os: guest_os(),
    }
}

fn read_text(read: impl FnOnce() -> Result<Held, Error>) -> Option<String> {
    match read() {
        Ok(Held::Text(text)) => Some(text),
        _ => None,
    }
}

/// Where a pending read leaves the writer free, give each selection
/// one reader so a slow owner cannot hold up either write.
#[cfg(not(windows))]
struct Comparison {
    send: mpsc::Sender<mpsc::Sender<String>>,
    busy: Arc<AtomicBool>,
}

#[cfg(not(windows))]
impl Comparison {
    fn new(read: impl Fn() -> Result<Held, Error> + Send + 'static) -> Self {
        let (send, requests) = mpsc::channel::<mpsc::Sender<String>>();
        let busy = Arc::new(AtomicBool::new(false));
        let reading = Arc::clone(&busy);
        // If the thread cannot start, the channel closes and writes
        // proceed without a comparison.
        let _ = thread::Builder::new()
            .name("clipboard comparison".into())
            .spawn(move || {
                for reply in requests {
                    let text = read_text(&read);
                    // Clear before replying so the next paste does not race
                    // the thread back to its loop.
                    reading.store(false, Ordering::Release);
                    if let Some(text) = text {
                        let _ = reply.send(text);
                    }
                }
            });
        Self { send, busy }
    }

    fn current(&self) -> Option<String> {
        self.current_within(Duration::from_millis(50))
    }

    fn current_within(&self, wait: Duration) -> Option<String> {
        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        let (send, reply) = mpsc::channel();
        if self.send.send(send).is_err() {
            return None;
        }
        reply.recv_timeout(wait).ok()
    }
}

/// A second clipboard bridge can echo a write back to us. Check each
/// selection separately, since a terminal can change just the primary.
fn write(clipboard: &mut Clipboard, text: &str, primary: bool, access: &Access) -> ClipboardStatus {
    let result = write_selections(
        clipboard,
        primary,
        |clipboard| put(clipboard, text, access, current, Clipboard::copy),
        |clipboard| write_primary(clipboard, text, access),
    );
    match result {
        Ok(()) => ClipboardStatus::Ok,
        Err(err) => {
            eprintln!(
                "ipkvm-os-services: clipboard write failed: {}",
                reason(&err)
            );
            ClipboardStatus::Failed
        }
    }
}

fn write_selections<C>(
    clipboard: &mut C,
    primary: bool,
    regular: impl FnOnce(&mut C) -> Result<(), Error>,
    selection: impl FnOnce(&mut C) -> Result<(), Error>,
) -> Result<(), Error> {
    regular(clipboard)?;
    if primary {
        selection(clipboard)?;
    }
    Ok(())
}

// Windows keeps the clipboard open until the owner renders the text.
// Borrow the same handle for the read and then the write.
#[cfg(windows)]
fn current(clipboard: &mut Clipboard) -> Option<String> {
    read_text(|| clipboard.read(false))
}

#[cfg(not(windows))]
fn current(_: &mut Clipboard) -> Option<String> {
    static REGULAR: LazyLock<Comparison> =
        LazyLock::new(|| Comparison::new(|| Clipboard::open()?.read(false)));
    REGULAR.current()
}

/// A slow owner can outlive the worker's deadline. Once it answers,
/// the worker must not overwrite a later copy.
fn put<C>(
    clipboard: &mut C,
    text: &str,
    access: &Access,
    read: impl FnOnce(&mut C) -> Option<String>,
    write: impl FnOnce(&mut C, &str) -> Result<(), Error>,
) -> Result<(), Error> {
    if !access.active() {
        return Err(Error::Silent);
    }
    let current = read(clipboard);
    if !access.active() {
        return Err(Error::Silent);
    }
    if current.as_deref() != Some(text) {
        write(clipboard, text)?;
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn write_primary(clipboard: &mut Clipboard, text: &str, access: &Access) -> Result<(), Error> {
    static PRIMARY: LazyLock<Comparison> =
        LazyLock::new(|| Comparison::new(|| Clipboard::open()?.read_primary()));
    put(
        clipboard,
        text,
        access,
        |_| PRIMARY.current(),
        Clipboard::copy_primary,
    )
}

#[cfg(any(target_os = "macos", windows))]
fn write_primary(_: &mut Clipboard, _: &str, _: &Access) -> Result<(), Error> {
    Ok(())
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

fn deadline() -> Instant {
    Instant::now() + CALL_TIMEOUT
}

/// Queueing, reading and writing share one deadline. A USB call also
/// expires when the KVM turns sharing off or the session ends.
pub struct Access {
    deadline: Instant,
    sharing: Option<Weak<()>>,
}

impl Default for Access {
    fn default() -> Self {
        Self {
            deadline: deadline(),
            sharing: None,
        }
    }
}

impl Access {
    pub fn shared(grant: &Arc<()>) -> Self {
        Self {
            sharing: Some(Arc::downgrade(grant)),
            ..Self::default()
        }
    }

    pub fn active(&self) -> bool {
        Instant::now() < self.deadline
            && self
                .sharing
                .as_ref()
                .is_none_or(|grant| grant.strong_count() != 0)
    }

    pub fn get(self) -> GetResult {
        self.read(Request::ReadText)
    }

    pub fn snapshot(self) -> GetResult {
        self.read(Request::Snapshot)
    }

    fn read(self, request: impl FnOnce(mpsc::Sender<Contents>) -> Request) -> GetResult {
        let result = match call(self.deadline, request, Err(ClipboardStatus::Failed)) {
            Ok((held, count)) if self.active() => GetResult {
                count,
                ..content(held)
            },
            Ok(_) => without_text(ClipboardStatus::Failed),
            Err(status) => without_text(status),
        };
        log_answer("get", result.status, result.text.len());
        result
    }

    /// An OK acknowledges this text on every selection the session offered.
    pub fn set(self, text: String, primary: bool) -> ClipboardStatus {
        let bytes = text.len();
        let status = call(
            self.deadline,
            |reply| Request::Set {
                text,
                access: self,
                primary,
                reply,
            },
            ClipboardStatus::Failed,
        );
        log_answer("set", status, bytes);
        status
    }
}

/// The transfer worker reads and encodes pictures with its own clipboard
/// handle so that a slow owner can't hold up text requests.
pub fn read_picture(expected: u64) -> Option<Vec<u8>> {
    let changes = CHANGES.get()?;
    let picture = Clipboard::open()
        .ok()?
        .capture_picture(changes, expected)
        .ok()??;
    let png = picture.into_png().ok()?;
    (changes.count() == expected).then_some(png)
}

pub fn write_picture(expected: u64, png: &[u8], grant: Weak<()>) -> Option<u64> {
    let picture = DecodedPicture::from_png(png).ok()?;
    let changes = CHANGES.get()?;
    let until = deadline();
    call(
        until,
        |reply| Request::Picture {
            picture,
            expected,
            access: Access {
                sharing: Some(grant),
                deadline: until,
            },
            reply,
        },
        None,
    )?;
    // Only the transfer waits for the Linux watcher to report the write.
    while changes.count() == expected && Instant::now() < until {
        thread::sleep(Duration::from_millis(1));
    }
    let count = changes.count();
    (count != expected).then_some(count)
}

/// The entire file selection, if the desktop supplies it in time.
pub fn files() -> Option<Vec<PathBuf>> {
    call(deadline(), Request::Files, None)
}

/// The log shows whether a copy or a paste reached the sender. The text
/// itself is never logged.
fn log_answer(direction: &str, status: ClipboardStatus, bytes: usize) {
    eprintln!("ipkvm-os-services: clipboard {direction} status={status:?} bytes={bytes}");
}

/// Runs one request on the worker and yields `fallback` when no answer
/// arrives in time, replacing the worker so the next request starts clean.
/// A worker that died takes the same path: its reply channel closes at once.
fn call<T>(until: Instant, request: impl FnOnce(mpsc::Sender<T>) -> Request, fallback: T) -> T {
    let worker = WORKER.get_or_init(|| Mutex::new(spawn()));
    dispatch(worker, until, request, fallback, spawn)
}

fn dispatch<T>(
    worker: &Mutex<mpsc::Sender<Request>>,
    until: Instant,
    request: impl FnOnce(mpsc::Sender<T>) -> Request,
    fallback: T,
    replace: impl FnOnce() -> mpsc::Sender<Request>,
) -> T {
    // Keep requests off a stalled worker's queue after the caller times out.
    let mut worker = worker
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(remaining) = until.checked_duration_since(Instant::now()) else {
        return fallback;
    };
    let (reply, result) = mpsc::channel();
    let request = request(reply);
    let quiet = matches!(request, Request::Recheck(_));
    let _ = worker.send(request);
    match result.recv_timeout(remaining) {
        Ok(value) => value,
        Err(_) => {
            if !quiet {
                eprintln!("ipkvm-os-services: clipboard worker did not answer; replacing it");
            }
            *worker = replace();
            fallback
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
    let mut clipboard = None;
    for request in requests {
        if clipboard.is_none() {
            clipboard = match Clipboard::open() {
                Ok(handle) => Some(handle),
                Err(err) => {
                    if !matches!(request, Request::Recheck(_)) {
                        eprintln!("ipkvm-os-services: clipboard unavailable: {}", reason(&err));
                    }
                    None
                }
            };
        }
        match request {
            Request::Probe(reply) | Request::Recheck(reply) => {
                #[cfg(target_os = "linux")]
                let primary = clipboard.as_ref().map(Clipboard::has_primary);
                #[cfg(not(target_os = "linux"))]
                let primary = clipboard.is_some().then_some(false);
                let _ = reply.send(primary);
            }
            Request::ReadText(reply) => {
                let _ = reply.send(read(clipboard.as_mut(), None));
            }
            Request::Snapshot(reply) => {
                let changes = clipboard.as_ref().and_then(changes);
                let _ = reply.send(read(clipboard.as_mut(), changes));
            }
            Request::Files(reply) => {
                let paths = clipboard.as_ref().and_then(|_| file_list());
                let _ = reply.send(paths);
            }
            Request::Picture {
                picture,
                expected,
                access,
                reply,
            } => {
                let written = clipboard.as_mut().and_then(|handle| {
                    publish_picture(expected, &access, CHANGES.get()?.count(), || {
                        handle.copy_picture(picture)
                    })
                });
                let _ = reply.send(written);
            }
            Request::Set {
                text,
                access,
                primary,
                reply,
            } => {
                let status = match clipboard.as_mut() {
                    Some(handle) => write(handle, &text, primary, &access),
                    None => ClipboardStatus::Unsupported,
                };
                let _ = reply.send(status);
            }
        }
    }
}

fn publish_picture(
    expected: u64,
    access: &Access,
    count: u64,
    publish: impl FnOnce() -> Result<(), Error>,
) -> Option<()> {
    if count != expected || !access.active() {
        return None;
    }
    publish().ok()
}

fn changes(handle: &Clipboard) -> Option<&'static Changes> {
    if CHANGES.get().is_none() {
        let _ = CHANGES.set(handle.watch().ok()?);
    }
    CHANGES.get()
}

fn read(handle: Option<&mut Clipboard>, changes: Option<&Changes>) -> Contents {
    let handle = handle.ok_or(ClipboardStatus::Unsupported)?;
    let count = changes.map(Changes::count);
    let held = handle.read(false).map_err(|err| {
        eprintln!("ipkvm-os-services: clipboard read failed: {}", reason(&err));
        ClipboardStatus::Failed
    })?;
    let count = count.filter(|count| changes.map(Changes::count) == Some(*count));
    Ok((held, count))
}

/// An error with what caused it. No error has anything of the content.
fn reason(error: &Error) -> String {
    let cause = std::error::Error::source(error);
    cause.map_or_else(|| error.to_string(), |cause| format!("{error}: {cause}"))
}

/// What the clipboard gives, or why it gives nothing.
fn content(held: Held) -> GetResult {
    match held {
        Held::Nothing => GetResult {
            nothing: true,
            ..without_text(ClipboardStatus::Empty)
        },
        Held::Text(plain) | Held::TooLarge(plain) => {
            let (text, truncated) = truncate(plain);
            GetResult {
                truncated,
                text,
                ..without_text(ClipboardStatus::Ok)
            }
        }
        Held::Secret(_) => without_text(ClipboardStatus::Denied),
        Held::Other => without_text(ClipboardStatus::Empty),
        Held::Picture => GetResult {
            picture: true,
            ..without_text(ClipboardStatus::Empty)
        },
    }
}

pub fn without_text(status: ClipboardStatus) -> GetResult {
    GetResult {
        status,
        truncated: false,
        text: String::new(),
        nothing: false,
        count: None,
        picture: false,
    }
}

/// Cuts at the last character boundary that fits the wire limit.
fn truncate(mut text: String) -> (String, bool) {
    let end = crate::protocol::truncate_utf8(&text, CLIPBOARD_MAX_TEXT).len();
    let truncated = end < text.len();
    text.truncate(end);
    (text, truncated)
}

#[cfg(test)]
pub fn exclusive(
    started: mpsc::Sender<()>,
    wait: mpsc::Receiver<()>,
) -> impl FnMut(Access, String, bool) -> ClipboardStatus {
    let mut clipboard = Arc::new(Mutex::new(String::from("old")));
    move |access, text, _| {
        let result = put(
            &mut clipboard,
            &text,
            &access,
            |clipboard| {
                let held = clipboard.lock().unwrap();
                if *held == "old" {
                    started.send(()).unwrap();
                    wait.recv_timeout(CALL_TIMEOUT).unwrap();
                }
                Some(held.clone())
            },
            |clipboard, text| {
                *clipboard.try_lock().unwrap() = text.into();
                Ok(())
            },
        );
        if result.is_ok() {
            ClipboardStatus::Ok
        } else {
            ClipboardStatus::Failed
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod linux;
#[cfg(not(any(target_os = "macos", windows)))]
use linux::file_list;

#[cfg(any(target_os = "macos", windows))]
fn file_list() -> Option<Vec<PathBuf>> {
    arboard::Clipboard::new().ok()?.get().file_list().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_during_a_stalled_file_read_goes_to_the_replacement() {
        let (first, stalled) = mpsc::channel();
        let (replacement, ready) = mpsc::channel();
        let worker = Mutex::new(first);
        thread::scope(|scope| {
            let read = scope.spawn(|| {
                dispatch(
                    &worker,
                    deadline(),
                    Request::Files,
                    None::<Vec<PathBuf>>,
                    || replacement,
                )
            });
            let Request::Files(late) = stalled.recv_timeout(CALL_TIMEOUT).unwrap() else {
                panic!("expected a file read");
            };
            let write = scope.spawn(|| {
                dispatch(
                    &worker,
                    deadline() + CALL_TIMEOUT,
                    |reply| Request::Set {
                        text: "new".into(),
                        access: Access::default(),
                        primary: false,
                        reply,
                    },
                    ClipboardStatus::Failed,
                    || panic!("the replacement should answer"),
                )
            });

            let Request::Set { text, reply, .. } = ready.recv_timeout(2 * CALL_TIMEOUT).unwrap()
            else {
                panic!("expected a text write");
            };
            assert_eq!(text, "new");
            reply.send(ClipboardStatus::Ok).unwrap();
            assert_eq!(write.join().unwrap(), ClipboardStatus::Ok);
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
    fn shift_insert_needs_support_on_both_ends() {
        assert!(advertised(Some(true), true).primary);
        assert!(!advertised(Some(true), false).primary);
        assert!(!advertised(Some(false), true).primary);
        assert!(!advertised(None, true).primary);
    }

    #[test]
    fn only_unmarked_plain_text_leaves_the_target() {
        let result = content(Held::Text("list".into()));
        assert_eq!(result.status, ClipboardStatus::Ok);
        assert_eq!(result.text, "list");
        assert!(!result.truncated);

        for (held, status) in [
            (Held::Secret(None), ClipboardStatus::Denied),
            (Held::Secret(Some("list".into())), ClipboardStatus::Denied),
            (Held::Other, ClipboardStatus::Empty),
        ] {
            let result = content(held);
            assert_eq!(result.status, status);
            assert!(result.text.is_empty());
            assert!(!result.nothing);
        }
        assert!(content(Held::Nothing).nothing);
        let large = content(Held::TooLarge("x".repeat(64 << 10)));
        assert!(large.truncated);
        assert_eq!(large.text.len(), CLIPBOARD_MAX_TEXT);
    }

    #[test]
    fn only_a_selection_that_already_has_the_requested_text_keeps_its_owner() {
        let access = Access::default();
        for current in [Some("a"), Some("b"), Some("c"), None] {
            let mut written = false;
            put(
                &mut written,
                "a",
                &access,
                |_| current.map(str::to_owned),
                |written, _| {
                    *written = true;
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(written, current != Some("a"));
        }
        assert!(put(&mut (), "a", &access, |_| None, |_, _| Err(Error::Silent)).is_err());
        let expired = Access {
            deadline: Instant::now(),
            sharing: None,
        };
        assert!(put(&mut (), "a", &expired, |_| panic!(), |_, _| panic!()).is_err());
    }

    #[test]
    fn a_failed_write_never_touches_the_primary_selection() {
        let active = &Access::default();
        let failed = write_selections(
            &mut (),
            true,
            |clipboard| {
                put(
                    clipboard,
                    "new",
                    active,
                    |_| None,
                    |_, _| Err(Error::Silent),
                )
            },
            |_| panic!("primary must not be touched after a failed write"),
        );
        assert!(failed.is_err());

        for primary in [true, false] {
            let mut written = Vec::new();
            let set = |name| {
                move |written: &mut Vec<&str>| {
                    put(
                        written,
                        "new",
                        active,
                        |_| None,
                        |written, _| {
                            written.push(name);
                            Ok(())
                        },
                    )
                }
            };
            write_selections(&mut written, primary, set("regular"), set("primary")).unwrap();
            let expected: &[&str] = if primary {
                &["regular", "primary"]
            } else {
                &["regular"]
            };
            assert_eq!(written, expected);
        }
    }

    #[test]
    fn a_queued_picture_yields_to_newer_text_or_a_revoked_grant() {
        let grant = Arc::new(());
        let access = Access::shared(&grant);
        assert!(publish_picture(1, &access, 1, || Ok(())).is_some());
        assert!(publish_picture(1, &access, 2, || panic!("newer text must stay")).is_none());
        drop(grant);
        assert!(publish_picture(1, &access, 1, || panic!("the viewer left")).is_none());
    }

    #[test]
    fn a_damaged_picture_never_reaches_the_clipboard_worker() {
        let grant = Arc::new(());
        assert!(write_picture(1, b"invalid", Arc::downgrade(&grant)).is_none());
    }

    #[test]
    fn a_revoked_write_never_touches_the_primary_selection() {
        let expired = Access {
            deadline: Instant::now(),
            sharing: None,
        };
        let result = write_selections(
            &mut (),
            true,
            |clipboard| put(clipboard, "new", &expired, |_| panic!(), |_, _| panic!()),
            |_| panic!("expired write must not touch primary"),
        );
        assert!(result.is_err());

        for revoke_on_read in [true, false] {
            let grant = Arc::new(());
            let access = Access::shared(&grant);
            let mut grant = Some(grant);
            let result = write_selections(
                &mut grant,
                true,
                |grant| {
                    put(
                        grant,
                        "new",
                        &access,
                        |grant| {
                            if revoke_on_read {
                                grant.take();
                            }
                            Some("old".into())
                        },
                        |grant, _| {
                            assert!(!revoke_on_read);
                            grant.take();
                            Ok(())
                        },
                    )
                },
                |grant| {
                    assert!(!revoke_on_read);
                    put(
                        grant,
                        "new",
                        &access,
                        |_| panic!("revoked write must not read primary"),
                        |_, _| panic!("revoked write must not write primary"),
                    )
                },
            );
            assert!(result.is_err());
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn a_silent_owner_cannot_hold_up_a_write() {
        let (release, wait) = mpsc::channel();
        let slow = Comparison::new(move || {
            let _ = wait.recv_timeout(CALL_TIMEOUT);
            Ok(Held::Text("old".into()))
        });
        let access = Access::default();
        let mut written = false;
        put(
            &mut written,
            "new",
            &access,
            |_| slow.current(),
            |written, _| {
                *written = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(written);
        release.send(()).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn a_second_paste_does_not_wait_on_a_stalled_comparison() {
        use std::sync::atomic::AtomicUsize;

        let (started_tx, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let reads = AtomicUsize::new(0);
        let slow = Comparison::new(move || {
            let number = reads.fetch_add(1, Ordering::Relaxed) + 1;
            if number == 1 {
                let _ = started_tx.send(());
                let _ = wait.recv_timeout(2 * CALL_TIMEOUT);
            }
            Ok(Held::Text(number.to_string()))
        });

        assert_eq!(slow.current(), None);
        started.recv_timeout(CALL_TIMEOUT).unwrap();

        // While the first read hangs, a second paste skips comparison instead
        // of waiting or queueing another read.
        let second = Instant::now();
        assert_eq!(slow.current_within(CALL_TIMEOUT), None);
        assert!(second.elapsed() < CALL_TIMEOUT);

        // Once the stalled read finishes, the next paste reads again without
        // an abandoned comparison running in between, and an immediate next
        // paste does not miss the comparison either.
        release.send(()).unwrap();
        let until = Instant::now() + CALL_TIMEOUT;
        let next = loop {
            if let Some(text) = slow.current_within(CALL_TIMEOUT) {
                break text;
            }
            assert!(Instant::now() < until);
            thread::yield_now();
        };
        assert_eq!(next, "2");
        assert_eq!(slow.current_within(CALL_TIMEOUT).as_deref(), Some("3"));
    }

    #[test]
    fn a_direct_viewer_knows_which_shortcut_pastes() {
        for (os, name) in [
            (GuestOs::Linux, "linux"),
            (GuestOs::Windows, "windows"),
            (GuestOs::MacOs, "macos"),
        ] {
            let mut capabilities = advertised(Some(false), true);
            capabilities.os = os;
            assert_eq!(serde_json::json!(capabilities)["os"], name);
        }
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
}
