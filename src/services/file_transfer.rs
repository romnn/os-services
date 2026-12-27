//! File reception. The browser drops files on the KVM, which relays them
//! over USB; they are written one at a time into the user's Downloads
//! folder. A credit window paces the transfer. A file gets its name once it
//! is complete, and one that is cut off is deleted.

use super::credit::{Credit, WINDOW};
use crate::protocol::{DroppedFile, FileCapabilities, FileRecord, FileReply, FileStatus};
use std::{
    collections::VecDeque,
    fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;

pub fn capabilities(allowed: bool) -> FileCapabilities {
    FileCapabilities {
        receive: allowed && receive_dir().is_some(),
    }
}

/// The file being written. Files are written one at a time, in drop order.
struct Active {
    id: u32,
    name: String,
    size: u64,
    file: NamedTempFile,
    dir: PathBuf,
    received: u64,
    credit: Credit,
}

/// One session's file reception, driven by the thread that reads the USB
/// link; replies go out through `reply`, on whatever thread owns the wire.
pub struct Files {
    /// The folder for the next file. The user can choose another one at any time.
    destination: Box<dyn Fn() -> Option<PathBuf> + Send>,
    /// No file is saved here: programs run some files in it only for their
    /// names, such as `.bash_profile`.
    home: Option<PathBuf>,
    allowed: bool,
    pending: VecDeque<DroppedFile>,
    active: Option<Active>,
    reply: Box<dyn Fn(FileReply) + Send>,
}

impl Files {
    pub fn new(allowed: bool, reply: impl Fn(FileReply) + Send + 'static) -> Self {
        let mut files = Self::in_dir(receive_dir, reply);
        files.allowed = allowed;
        files
    }

    fn in_dir(
        destination: impl Fn() -> Option<PathBuf> + Send + 'static,
        reply: impl Fn(FileReply) + Send + 'static,
    ) -> Self {
        Self {
            destination: Box::new(destination),
            home: dirs::home_dir(),
            allowed: true,
            pending: VecDeque::new(),
            active: None,
            reply: Box::new(reply),
        }
    }

    pub fn set_allowed(&mut self, allowed: bool) {
        self.allowed = allowed;
        if !allowed {
            // Drain queued transfers first: finish must not open the next file.
            while let Some(file) = self.pending.pop_front() {
                self.done(file.transfer_id, Err(FileStatus::Cancelled));
            }
            self.finish(FileStatus::Cancelled);
        }
    }

    pub fn handle(&mut self, record: FileRecord) {
        match record {
            FileRecord::Drop { files } => {
                if !self.allowed {
                    for file in files {
                        self.done(file.transfer_id, Err(FileStatus::Failed));
                    }
                    return;
                }
                self.pending.extend(files);
                self.open_next();
            }
            FileRecord::Chunk {
                transfer_id,
                offset,
                data,
            } => self.receive_chunk(transfer_id, offset, &data),
            FileRecord::Cancel { transfer_id } => self.cancel(transfer_id),
        }
    }

    /// Reports where the file is, or how a transfer ended without one.
    fn done(&self, transfer_id: u32, saved: Result<PathBuf, FileStatus>) {
        let (status, path) = match saved {
            Ok(path) => (FileStatus::Ok, path.to_string_lossy().into_owned()),
            Err(status) => (status, String::new()),
        };
        (self.reply)(FileReply::Done {
            transfer_id,
            status,
            path,
        });
    }

    /// Starts the next queued file once no file is being written.
    fn open_next(&mut self) {
        while self.active.is_none() {
            let Some(next) = self.pending.pop_front() else {
                return;
            };
            let created = (self.destination)()
                .ok_or_else(|| "there is no home folder for a Downloads folder".to_owned())
                .and_then(|dir| {
                    if !storable(&next.name) {
                        return Err("this computer cannot store a file with that name".into());
                    }
                    let file = create(&dir, self.home.as_deref(), &next.name)
                        .map_err(|err| err.to_string())?;
                    Ok((file, dir))
                });
            let (file, dir) = match created {
                Ok(created) => created,
                Err(err) => {
                    eprintln!("ipkvm-os-services: could not create {}: {err}", next.name);
                    self.done(next.transfer_id, Err(FileStatus::Failed));
                    continue;
                }
            };
            mark_as_received(file.path());
            (self.reply)(FileReply::Ready {
                transfer_id: next.transfer_id,
                credit: WINDOW,
            });
            let active = Active {
                id: next.transfer_id,
                name: next.name,
                size: next.size,
                file,
                dir,
                received: 0,
                credit: Credit::new(),
            };
            if active.size == 0 {
                // Nothing will arrive; the file is complete as created.
                self.end(active, FileStatus::Ok);
            } else {
                self.active = Some(active);
            }
        }
    }

    fn receive_chunk(&mut self, transfer_id: u32, offset: u64, data: &[u8]) {
        // A chunk for a transfer that ended is the KVM draining its credit.
        let Some(active) = self.active.as_mut().filter(|a| a.id == transfer_id) else {
            return;
        };
        let end = active.received + data.len() as u64;
        if offset != active.received || !active.credit.covers(end) || end > active.size {
            eprintln!(
                "ipkvm-os-services: file chunk for {} is out of sequence or exceeds credit",
                active.name
            );
            return self.finish(FileStatus::Failed);
        }
        if let Err(err) = active.file.write_all(data) {
            eprintln!("ipkvm-os-services: writing {} failed: {err}", active.name);
            return self.finish(FileStatus::Failed);
        }
        active.received = end;
        if end == active.size {
            self.finish(FileStatus::Ok);
        } else if let Some(bytes) = active.credit.consume(data.len()) {
            (self.reply)(FileReply::Credit { transfer_id, bytes });
        }
    }

    fn cancel(&mut self, transfer_id: u32) {
        if self.active.as_ref().is_some_and(|a| a.id == transfer_id) {
            self.finish(FileStatus::Cancelled);
        } else if let Some(at) = self
            .pending
            .iter()
            .position(|f| f.transfer_id == transfer_id)
        {
            self.pending.remove(at);
            self.done(transfer_id, Err(FileStatus::Cancelled));
        }
    }

    /// Ends the active transfer and starts the next file in the queue.
    fn finish(&mut self, status: FileStatus) {
        if let Some(active) = self.active.take() {
            self.end(active, status);
            self.open_next();
        }
    }

    /// Saves a complete file, deletes one that is not, and reports it.
    fn end(&self, active: Active, status: FileStatus) {
        let Active {
            id,
            name,
            file,
            dir,
            ..
        } = active;
        let saved = match status {
            FileStatus::Ok => save(file, &dir, &name).map_err(|err| {
                eprintln!("ipkvm-os-services: could not save {name}: {err}");
                FileStatus::Failed
            }),
            status => Err(status),
        };
        self.done(id, saved);
    }
}

/// The folder that the system names for downloads, or `Downloads` in the home
/// folder where it names none. It can be missing.
fn receive_dir() -> Option<PathBuf> {
    download_dir().or_else(|| Some(dirs::home_dir()?.join("Downloads")))
}

// On Linux, it reads the user's choice from `user-dirs.dirs`.
#[cfg(not(windows))]
use dirs::download_dir;

/// The folder that the user chose in the Explorer. `dirs` gives none when it is
/// missing, as on a disk that is not connected.
#[cfg(windows)]
fn download_dir() -> Option<PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY},
    };

    // SAFETY: Windows gives a string that ends with a zero and is this
    // function's to free, and nothing uses it after that.
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DONT_VERIFY, None).ok()?;
        let folder = OsString::from_wide(path.as_wide());
        CoTaskMemFree(Some(path.as_ptr().cast()));
        Some(folder.into())
    }
}

/// Marks the file as one that came from another computer, as a browser
/// marks a download, so that the OS checks it before it opens or runs it.
/// Windows and macOS have such a mark. A file system that cannot store the
/// mark leaves the file without it.
#[cfg(windows)]
fn mark_as_received(path: &Path) {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    // Zone 3 is the Internet zone.
    let _ = fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
}

#[cfg(target_os = "macos")]
fn mark_as_received(path: &Path) {
    use std::{
        os::unix::ffi::OsStrExt,
        time::{SystemTime, UNIX_EPOCH},
    };
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    // The flags of a download that the user has not opened yet, the time,
    // and the program that stored the file.
    let quarantine = format!("0081;{seconds:08x};IP-KVM OS Services;");
    unsafe {
        libc::setxattr(
            path.as_ptr(),
            c"com.apple.quarantine".as_ptr(),
            quarantine.as_ptr().cast(),
            quarantine.len(),
            0,
            0,
        );
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn mark_as_received(_: &Path) {}

/// Whether this computer stores `name` as a file with exactly that name in
/// the destination folder. The protocol makes the name one path component;
/// this refuses what the OS or a file manager reads differently.
fn storable(name: &str) -> bool {
    let mut components = Path::new(name).components();
    // Embeddings, overrides and isolates make a file manager show the name
    // in another order than it is stored, which can hide the extension.
    let reorders = |c| matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    ) && !name.chars().any(reorders)
        && (!cfg!(windows) || storable_on_windows(name))
}

/// Windows reads a colon as a drive or as a stream of another file, stores
/// some characters in no name, drops trailing dots and spaces, and opens a
/// device for a reserved name, with or without an extension.
fn storable_on_windows(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    let port = |prefix| {
        stem.strip_prefix(prefix)
            .is_some_and(|number| number.chars().count() == 1 && "0123456789¹²³".contains(number))
    };
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || port("COM")
        || port("LPT");
    let refused = |c| c < ' ' || r#"<>:"|?*"#.contains(c);
    !name.contains(refused) && !name.ends_with(['.', ' ']) && !device
}

/// Creates a file in `dir` for what arrives, and `dir` if it is missing. The
/// file is deleted unless it is saved. An error when `dir` is `home`, however it
/// is called, and when the folder takes no file of that name, such as one that
/// is too long: only the folder knows how it counts, and asking creates nothing.
fn create(dir: &Path, home: Option<&Path>, name: &str) -> io::Result<NamedTempFile> {
    fs::create_dir_all(dir)?;
    // Windows takes a path of more than 260 characters only in the form that
    // this gives. A folder on a share can refuse to tell it.
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
    if home.map_or(Ok(false), |home| same_file::is_same_file(&dir, home))? {
        return Err(io::Error::other("the Downloads folder is the home folder"));
    }
    for name in names(name) {
        if !dir.join(name).try_exists()? {
            break;
        }
    }
    let mut builder = tempfile::Builder::new();
    // It stays when the service is killed, and then tells who left it there.
    builder.prefix("IP-KVM OS Services ").suffix(".part");
    // As for any new file, the user's umask says who may read it.
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
    builder.tempfile_in(dir)
}

/// Gives a complete file its name in `dir`, or the first other one that does
/// not exist yet.
fn save(mut file: NamedTempFile, dir: &Path, name: &str) -> Result<PathBuf, String> {
    for name in names(name) {
        let path = file.path().with_file_name(&name);
        match file.persist_noclobber(path) {
            Ok(_) => return Ok(dir.join(name)),
            Err(taken) if taken.error.kind() == io::ErrorKind::AlreadyExists => file = taken.file,
            Err(err) => return Err(err.error.to_string()),
        }
    }
    Err("too many files have that name".into())
}

/// The names for a file: its own, and then "name (2)" and so on.
fn names(name: &str) -> impl Iterator<Item = String> + '_ {
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (name, String::new()),
    };
    let numbered = (2..=1000).map(move |n| format!("{stem} ({n}){extension}"));
    std::iter::once(name.to_owned()).chain(numbered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::credit::STEP as CREDIT_STEP;
    use std::sync::{Arc, Mutex};

    type Replies = Arc<Mutex<Vec<FileReply>>>;

    fn files_in_temp_dir(tag: &str) -> (Files, Replies, PathBuf) {
        let dir = std::env::temp_dir().join(format!("file-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let replies: Replies = Arc::default();
        let sink = replies.clone();
        let folder = dir.clone();
        let files = Files::in_dir(
            move || Some(folder.clone()),
            move |reply| sink.lock().unwrap().push(reply),
        );
        (files, replies, dir)
    }

    /// The names of the files in the folder, sorted, and "partial" for one
    /// that is not complete.
    fn names_in(dir: &Path) -> Vec<String> {
        let name = |entry: io::Result<fs::DirEntry>| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let partial = name.starts_with("IP-KVM OS Services ") && name.ends_with(".part");
            if partial {
                "partial".into()
            } else {
                name
            }
        };
        let mut names: Vec<_> = fs::read_dir(dir).unwrap().map(name).collect();
        names.sort();
        names
    }

    fn take(replies: &Replies) -> Vec<FileReply> {
        std::mem::take(&mut *replies.lock().unwrap())
    }

    fn dropped(transfer_id: u32, size: u64, name: &str) -> DroppedFile {
        DroppedFile {
            transfer_id,
            size,
            name: name.into(),
        }
    }

    fn chunk(transfer_id: u32, offset: u64, data: &[u8]) -> FileRecord {
        FileRecord::Chunk {
            transfer_id,
            offset,
            data: data.to_vec(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_home_folder_takes_no_file_however_it_is_called() {
        let (mut files, replies, home) = files_in_temp_dir("home");
        files.home = Some(home.clone());
        let link = home.join("Downloads");
        std::os::unix::fs::symlink(&home, &link).unwrap();
        for downloads in [home.clone(), home.join("."), link.clone()] {
            files.destination = Box::new(move || Some(downloads.clone()));
            assert!(!drop_stores(&mut files, &replies, ".bash_profile"));
        }
        assert_eq!(names_in(&home), ["Downloads"]);

        // The link becomes a folder of its own while the viewer is connected.
        fs::remove_file(&link).unwrap();
        fs::create_dir(&link).unwrap();
        assert!(drop_stores(&mut files, &replies, ".bash_profile"));
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn each_file_goes_to_the_folder_that_is_chosen_then() {
        let (mut files, replies, dir) = files_in_temp_dir("chosen");
        let folders = dir.clone();
        let chosen = Arc::new(Mutex::new("one"));
        let choice = chosen.clone();
        files.destination = Box::new(move || Some(folders.join(*choice.lock().unwrap())));
        assert!(drop_stores(&mut files, &replies, "a.txt"));
        *chosen.lock().unwrap() = "two";
        assert!(drop_stores(&mut files, &replies, "b.txt"));
        assert_eq!(names_in(&dir.join("one")), ["a.txt"]);
        assert_eq!(names_in(&dir.join("two")), ["b.txt"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_missing_downloads_folder_is_created_or_refused() {
        let (mut files, replies, home) = files_in_temp_dir("missing");
        files.home = Some(home.clone());
        let downloads = home.join("disk/incoming");
        let folder = downloads.clone();
        files.destination = Box::new(move || Some(folder.clone()));
        fs::write(home.join("disk"), b"no folder can be created in this").unwrap();
        assert!(!drop_stores(&mut files, &replies, "a.txt"));
        assert_eq!(names_in(&home), ["disk"]);
        fs::remove_file(home.join("disk")).unwrap();
        assert!(drop_stores(&mut files, &replies, "a.txt"));
        assert_eq!(names_in(&downloads), ["a.txt"]);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn missing_destination_refuses_the_transfer() {
        let replies: Replies = Arc::default();
        let sink = replies.clone();
        let mut files = Files::in_dir(|| None, move |reply| sink.lock().unwrap().push(reply));
        files.handle(FileRecord::Drop {
            files: vec![dropped(1, 0, "no-destination.txt")],
        });
        assert_eq!(
            take(&replies),
            vec![FileReply::Done {
                transfer_id: 1,
                status: FileStatus::Failed,
                path: String::new(),
            }]
        );
    }

    #[test]
    fn disabling_files_cancels_active_and_queued_transfers_and_can_resume() {
        let (mut files, replies, dir) = files_in_temp_dir("permission");
        files.handle(FileRecord::Drop {
            files: vec![dropped(1, 8, "active.bin"), dropped(2, 8, "queued.bin")],
        });
        files.handle(chunk(1, 0, b"data"));
        take(&replies);
        files.set_allowed(false);
        assert!(names_in(&dir).is_empty());
        let cancelled = take(&replies);
        assert_eq!(cancelled.len(), 2);
        assert!(cancelled.iter().all(|r| matches!(
            r,
            FileReply::Done {
                status: FileStatus::Cancelled,
                ..
            }
        )));
        files.handle(chunk(1, 4, b"data"));
        files.handle(FileRecord::Drop {
            files: vec![dropped(3, 0, "blocked.txt")],
        });
        assert!(!dir.join("blocked.txt").exists());
        assert!(matches!(
            take(&replies)[0],
            FileReply::Done {
                status: FileStatus::Failed,
                ..
            }
        ));
        files.set_allowed(true);
        files.handle(FileRecord::Drop {
            files: vec![dropped(4, 0, "allowed.txt")],
        });
        assert!(dir.join("allowed.txt").exists());
        drop(files);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unique_names_step_past_existing_files() {
        let (_, _, dir) = files_in_temp_dir("unique");
        for (name, stored) in [
            ("report.pdf", "report.pdf"),
            ("report.pdf", "report (2).pdf"),
            ("report.pdf", "report (3).pdf"),
            (".env", ".env"),
            (".env", ".env (2)"),
        ] {
            let path = save(create(&dir, None, name).unwrap(), &dir, name).unwrap();
            assert_eq!(path, dir.join(stored));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_received_file_has_the_mark_of_a_download() {
        let (mut files, _, dir) = files_in_temp_dir("mark");
        files.handle(FileRecord::Drop {
            files: vec![dropped(1, 4, "tool.exe")],
        });
        files.handle(chunk(1, 0, b"data"));
        assert_eq!(fs::read(dir.join("tool.exe")).unwrap(), b"data");
        let zone = fs::read_to_string(dir.join("tool.exe:Zone.Identifier")).unwrap();
        assert_eq!(zone, "[ZoneTransfer]\r\nZoneId=3\r\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_received_file_is_in_quarantine() {
        use std::os::unix::ffi::OsStrExt;
        let (mut files, _, dir) = files_in_temp_dir("mark");
        files.handle(FileRecord::Drop {
            files: vec![dropped(1, 4, "tool.command")],
        });
        files.handle(chunk(1, 0, b"data"));
        let path = std::ffi::CString::new(dir.join("tool.command").as_os_str().as_bytes()).unwrap();
        let mut value = [0u8; 128];
        let length = unsafe {
            libc::getxattr(
                path.as_ptr(),
                c"com.apple.quarantine".as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        assert!(length > 0, "no quarantine attribute");
        let value = std::str::from_utf8(&value[..length as usize]).unwrap();
        assert!(value.starts_with("0081;"), "{value}");
        assert!(value.ends_with(";IP-KVM OS Services;"), "{value}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Drops one empty file and returns whether the transfer ended Ok.
    fn drop_stores(files: &mut Files, replies: &Replies, name: &str) -> bool {
        files.handle(FileRecord::Drop {
            files: vec![dropped(1, 0, name)],
        });
        take(replies).iter().any(|reply| {
            matches!(
                reply,
                FileReply::Done {
                    status: FileStatus::Ok,
                    ..
                }
            )
        })
    }

    #[test]
    fn a_name_that_shows_in_another_order_is_refused() {
        let (mut files, replies, dir) = files_in_temp_dir("reorder");
        assert!(!drop_stores(&mut files, &replies, "invoice\u{202e}fdp.exe"));
        assert!(!drop_stores(&mut files, &replies, "a\u{2066}b.txt"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        // A joiner inside an emoji is part of an ordinary name.
        assert!(drop_stores(
            &mut files,
            &replies,
            "family \u{1f468}\u{200d}\u{1f469}.txt"
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_refuses_drives_streams_devices_and_trailing_dots() {
        for name in [
            "C:escape.txt",
            "victim.txt:hidden",
            "victim.txt::$DATA",
            "report?.pdf",
            "*.txt",
            "a<b",
            "a>b",
            "a|b",
            "a\"b",
            "a\tb",
            "NUL",
            "nul.txt",
            "Con",
            "AUX.tar.gz",
            "PRN ",
            "COM1",
            "com9.log",
            "LPT\u{b2}",
            "CONOUT$",
            "trail.txt.",
            "trail.txt ",
        ] {
            assert!(!storable_on_windows(name), "{name:?} accepted");
        }
        for name in [
            "report.pdf",
            ".hidden",
            "a b.txt",
            "console.txt",
            "COM10",
            "nullable",
            "auxiliary.md",
        ] {
            assert!(storable_on_windows(name), "{name:?} refused");
        }
    }

    /// The names go through the service on a real Windows file system: none
    /// of them leaves the folder, adds a stream to a file in it, or changes
    /// on the way to the disk.
    #[cfg(windows)]
    #[test]
    fn windows_writes_nothing_for_a_name_it_reads_differently() {
        let (mut files, replies, dir) = files_in_temp_dir("windows-names");
        fs::write(dir.join("victim.txt"), b"original").unwrap();
        // A drive-relative name resolves against the current directory of
        // that drive.
        let drive = dir.to_string_lossy()[..2].to_owned();
        let escape = format!("os-services-escape-{}.txt", std::process::id());
        let escaped = std::env::current_dir().unwrap().join(&escape);
        for name in [
            format!("{drive}{escape}"),
            "victim.txt:hidden".into(),
            "NUL".into(),
            "trail.txt.".into(),
            "trail.txt ".into(),
        ] {
            assert!(!drop_stores(&mut files, &replies, &name), "{name:?} stored");
        }
        let left_the_folder = fs::remove_file(&escaped).is_ok();
        assert!(!left_the_folder, "{escaped:?} was written");
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["victim.txt"]);
        assert!(fs::read(dir.join("victim.txt:hidden")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn files_are_written_one_at_a_time_in_drop_order() {
        let (mut files, replies, dir) = files_in_temp_dir("queue");
        files.handle(FileRecord::Drop {
            files: vec![
                dropped(1, 4, "first.bin"),
                dropped(2, 0, "empty.bin"),
                dropped(3, 4, "third.bin"),
            ],
        });
        // The first file is open and offered credit; the empty one is
        // complete as created; the third waits its turn.
        assert_eq!(
            take(&replies),
            vec![FileReply::Ready {
                transfer_id: 1,
                credit: WINDOW
            }]
        );
        assert_eq!(files.active.as_ref().unwrap().id, 1);

        files.handle(chunk(1, 0, b"data"));
        let after_first = take(&replies);
        assert_eq!(after_first.len(), 4, "{after_first:?}");
        assert!(matches!(
            after_first[0],
            FileReply::Done {
                transfer_id: 1,
                status: FileStatus::Ok,
                ..
            }
        ));
        assert!(matches!(
            after_first[1],
            FileReply::Ready { transfer_id: 2, .. }
        ));
        assert!(matches!(
            after_first[2],
            FileReply::Done {
                transfer_id: 2,
                status: FileStatus::Ok,
                ..
            }
        ));
        assert!(matches!(
            after_first[3],
            FileReply::Ready { transfer_id: 3, .. }
        ));
        assert_eq!(fs::read(dir.join("first.bin")).unwrap(), b"data");
        assert!(dir.join("empty.bin").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn credit_follows_consumption() {
        let (mut files, replies, dir) = files_in_temp_dir("credit");
        files.handle(FileRecord::Drop {
            files: vec![dropped(5, u64::from(WINDOW) * 2, "big.bin")],
        });
        take(&replies);
        let half_step = vec![0u8; CREDIT_STEP as usize / 2];
        // Consuming less than a step grants nothing; reaching it grants
        // exactly what was consumed.
        files.handle(chunk(5, 0, &half_step));
        assert!(take(&replies).is_empty());
        files.handle(chunk(5, CREDIT_STEP / 2, &half_step));
        assert_eq!(
            take(&replies),
            vec![FileReply::Credit {
                transfer_id: 5,
                bytes: CREDIT_STEP as u32
            }]
        );
        assert_eq!(
            files.active.as_ref().unwrap().credit.granted(),
            u64::from(WINDOW) + CREDIT_STEP
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_or_misordered_transfer_leaves_no_partial_file() {
        let (mut files, replies, dir) = files_in_temp_dir("cancel");
        files.handle(FileRecord::Drop {
            files: vec![
                dropped(1, 8, "a.bin"),
                dropped(2, 8, "b.bin"),
                dropped(3, 8, "c.bin"),
            ],
        });
        files.handle(chunk(1, 0, b"data"));
        take(&replies);
        // Cancelling the active transfer deletes its partial file and opens
        // the next; cancelling a queued transfer only reports it.
        files.handle(FileRecord::Cancel { transfer_id: 1 });
        assert_eq!(names_in(&dir), ["partial"]);
        files.handle(FileRecord::Cancel { transfer_id: 3 });
        let ended = take(&replies);
        assert!(matches!(
            ended[0],
            FileReply::Done {
                transfer_id: 1,
                status: FileStatus::Cancelled,
                ..
            }
        ));
        assert!(matches!(ended[1], FileReply::Ready { transfer_id: 2, .. }));
        assert!(matches!(
            ended[2],
            FileReply::Done {
                transfer_id: 3,
                status: FileStatus::Cancelled,
                ..
            }
        ));
        // A chunk at the wrong offset fails the transfer.
        files.handle(chunk(2, 4, b"data"));
        assert!(matches!(
            take(&replies)[0],
            FileReply::Done {
                transfer_id: 2,
                status: FileStatus::Failed,
                ..
            }
        ));
        assert!(names_in(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_complete_file_gets_its_name_and_replaces_no_other() {
        let (mut files, replies, dir) = files_in_temp_dir("complete");
        files.handle(FileRecord::Drop {
            files: vec![dropped(1, 8, "a.bin")],
        });
        files.handle(chunk(1, 0, b"some"));
        assert_eq!(names_in(&dir), ["partial"]);
        // Somebody else takes the name meanwhile.
        fs::write(dir.join("a.bin"), b"another").unwrap();
        take(&replies);
        files.handle(chunk(1, 4, b"data"));
        assert_eq!(names_in(&dir), ["a (2).bin", "a.bin"]);
        assert_eq!(fs::read(dir.join("a (2).bin")).unwrap(), b"somedata");
        assert_eq!(fs::read(dir.join("a.bin")).unwrap(), b"another");
        let path = dir.join("a (2).bin").to_string_lossy().into_owned();
        let status = FileStatus::Ok;
        let done = FileReply::Done {
            transfer_id: 1,
            status,
            path,
        };
        assert_eq!(take(&replies), [done]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_name_that_is_too_long_is_refused_before_the_file_comes() {
        let (mut files, replies, dir) = files_in_temp_dir("long");
        // With the folder, this is also more than Windows takes in most paths.
        let longest = "x".repeat(255);
        assert!(drop_stores(&mut files, &replies, &longest));
        // Its number makes the second one longer.
        for name in [&longest, &"x".repeat(256)] {
            files.handle(FileRecord::Drop {
                files: vec![dropped(1, 4, name)],
            });
            let refused = take(&replies);
            assert!(
                matches!(
                    refused[..],
                    [FileReply::Done {
                        status: FileStatus::Failed,
                        ..
                    }]
                ),
                "{refused:?}"
            );
        }
        assert_eq!(names_in(&dir), [longest]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn others_may_read_a_received_file_as_any_new_file() {
        use std::os::unix::fs::PermissionsExt;
        let (mut files, replies, dir) = files_in_temp_dir("mode");
        assert!(drop_stores(&mut files, &replies, "received.txt"));
        fs::write(dir.join("own.txt"), b"").unwrap();
        let mode = |name| fs::metadata(dir.join(name)).unwrap().permissions().mode();
        assert_eq!(mode("received.txt"), mode("own.txt"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropping_the_session_removes_the_partial_file() {
        let (mut files, _, dir) = files_in_temp_dir("session");
        files.handle(FileRecord::Drop {
            files: vec![dropped(1, 8, "a.bin")],
        });
        assert_eq!(names_in(&dir), ["partial"]);
        drop(files);
        assert!(names_in(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
