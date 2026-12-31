//! Clipboard file, picture and long text transfers use ordered channels and return credit
//! as they consume data. Closing a channel cancels the copy.

use super::{files, viewer::Outgoing};
use crate::{
    protocol::{codec::valid_file_name, ClipboardCapabilities},
    services::clipboard,
};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, OpenOptions};
use jetkvm_desktop_clipboard::{Kind as Whole, LARGEST_COPY};
use mio::Waker;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    io::{self, Read},
    path::PathBuf,
    sync::{mpsc, Arc, Mutex, Weak},
    thread,
    time::Duration,
};
use str0m::channel::{ChannelData, ChannelId};

pub const LABEL: &str = "guest-file-paste";
pub const PICTURE_LABEL: &str = "guest-clipboard-png";
pub const TEXT_LABEL: &str = "guest-clipboard-text";
const WINDOW: usize = 512 * 1024;
const CHUNK: usize = 32 * 1024;
const IDLE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub enum Kind {
    Files,
    /// A copy of the clipboard that goes over whole.
    Whole(Whole, ClipboardCapabilities),
}

pub struct Copy {
    pub channel: ChannelId,
    kind: Kind,
    _grant: Arc<()>,
    replies: mpsc::SyncSender<ChannelData>,
    messages: mpsc::Receiver<Outgoing>,
}

struct Request {
    channel: ChannelId,
    kind: Kind,
    grant: Weak<()>,
    replies: mpsc::Receiver<ChannelData>,
    messages: mpsc::SyncSender<Outgoing>,
}

/// The network's end of the worker.
///
/// The worker serves one copy at a time, and one more waits for it.
/// A copy that still waits when the next one starts has lost its place with the
/// viewer, of whom there is one at a time, and makes way.
/// So however many copies a viewer starts and drops, the worker never has more
/// than these two.
pub struct Worker {
    waiting: Arc<Mutex<Option<Request>>>,
    /// A wake that waits already covers every copy since.
    wake: mpsc::SyncSender<()>,
}

impl Copy {
    /// Starts a copy in the viewer's `place`, and returns whether it got that.
    ///
    /// A text or picture makes way for a newer one.
    /// A viewer has one of them on its way at a time, and that it closed the
    /// channel of the earlier one shows here only after the next one is open.
    /// With files on either side the earlier copy stays, so files on their way
    /// are finished first.
    pub fn start(
        place: &mut Option<Self>,
        channel: ChannelId,
        kind: Kind,
        worker: &Worker,
    ) -> bool {
        let earlier = place.as_ref().map(|copy| copy.kind);
        if !matches!(
            (earlier, kind),
            (None, _) | (Some(Kind::Whole(..)), Kind::Whole(..))
        ) {
            return false;
        }
        let room = match kind {
            Kind::Files => 8,
            Kind::Whole(..) => WINDOW / CHUNK,
        };
        let (replies, incoming) = mpsc::sync_channel(room);
        let (outgoing, messages) = mpsc::sync_channel(4);
        let grant = Arc::new(());
        *worker.waiting.lock().unwrap() = Some(Request {
            channel,
            kind,
            grant: Arc::downgrade(&grant),
            replies: incoming,
            messages: outgoing,
        });
        let _ = worker.wake.try_send(());
        *place = Some(Self {
            channel,
            kind,
            _grant: grant,
            replies,
            messages,
        });
        true
    }

    pub fn receive(&self, message: ChannelData) -> bool {
        let valid = if message.binary {
            !matches!(self.kind, Kind::Files) && (5..=4 + CHUNK).contains(&message.data.len())
        } else {
            message.data.len() <= 128
        };
        valid && self.replies.try_send(message).is_ok()
    }

    pub fn next(&self) -> Option<Outgoing> {
        self.messages.try_recv().ok()
    }
}

pub fn start<'a>(scope: &'a thread::Scope<'a, '_>, waker: &'a Waker) -> Worker {
    let waiting = Arc::new(Mutex::new(None));
    let (wake, wakes) = mpsc::sync_channel(1);
    let worker = Worker {
        waiting: waiting.clone(),
        wake,
    };
    scope.spawn(move || run(&waiting, &wakes, waker));
    worker
}

/// One worker serves all viewers. A repeated request cannot start another
/// thread or open a second set of files.
fn run(waiting: &Mutex<Option<Request>>, wakes: &mpsc::Receiver<()>, waker: &Waker) {
    // A wake finds nothing when the worker took its copy with the wake before.
    for request in wakes.iter().filter_map(|()| waiting.lock().unwrap().take()) {
        let result = match request.kind {
            Kind::Files => selection()
                .and_then(|entries| request.send(entries, waker))
                .map(|()| json!({"done": true})),
            Kind::Whole(whole, allowed) => request.clipboard(whole, allowed, waker),
        };
        let answer = result.unwrap_or_else(|reason| json!({"error": reason}));
        // The channel may already be closed.
        let _ = request.text(answer, waker);
    }
}

#[derive(Serialize)]
struct Entry {
    // Positions start at one. Zero is the folder of the whole copy.
    parent: usize,
    name: String,
    #[serde(flatten)]
    source: Option<Source>,
}

#[derive(Serialize)]
struct Source {
    size: u64,
    #[serde(skip)]
    file: File,
}

fn selection() -> Result<Vec<Entry>, &'static str> {
    let paths = clipboard::files()
        .filter(|paths| !paths.is_empty())
        .ok_or("Cannot read the selection. Copy files or folders on the computer first")?;
    open(paths).map_err(|_| "Cannot read the selection. Check for links or more than 256 items")
}

fn open(paths: Vec<PathBuf>) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for path in paths {
        let name = path
            .file_name()
            .filter(|_| path.is_absolute())
            .ok_or_else(|| io::Error::other("expected an absolute file name"))?;
        let parent = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
        let dir = Dir::open_ambient_dir(parent, cap_std::ambient_authority())?;
        include(&mut entries, 0, &dir, name)?;
    }
    Ok(entries)
}

/// Keep each file open from the announcement to the last byte. Open
/// children relative to their folder handle, without following a link
/// even if an entry changes between the listing and the open.
fn include(
    entries: &mut Vec<Entry>,
    parent: usize,
    dir: &Dir,
    name: &std::ffi::OsStr,
) -> io::Result<()> {
    if entries.len() >= 256 {
        return Err(io::Error::other("too many entries"));
    }
    let name = name
        .to_str()
        .filter(|name| valid_file_name(name))
        .ok_or_else(|| io::Error::other("invalid name"))?
        .to_owned();
    let kind = dir.symlink_metadata(&name)?.file_type();
    if kind.is_dir() {
        let folder = dir.open_dir_nofollow(&name)?;
        entries.push(Entry {
            parent,
            name,
            source: None,
        });
        let index = entries.len();
        for child in folder.entries()? {
            include(entries, index, &folder, &child?.file_name())?;
        }
    } else {
        if !kind.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        // A FIFO put in place of a file must not wait for a writer.
        #[cfg(unix)]
        cap_fs_ext::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
        let file = dir.open_with(&name, &options)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        entries.push(Entry {
            parent,
            name,
            source: Some(Source {
                size: metadata.len(),
                file,
            }),
        });
    }
    Ok(())
}

impl Request {
    fn send(&self, entries: Vec<Entry>, waker: &Waker) -> Result<(), &'static str> {
        self.text(json!({"entries": entries}), waker)?;
        let mut credit = 0;
        for (id, entry) in (1u32..).zip(entries) {
            if let Some(source) = entry.source {
                self.send_bytes(id, source.size, source.file, &mut credit, waker)?;
            }
        }
        Ok(())
    }

    fn send_bytes(
        &self,
        id: u32,
        mut left: u64,
        mut source: impl Read,
        credit: &mut usize,
        waker: &Waker,
    ) -> Result<(), &'static str> {
        while left > 0 {
            if *credit == 0 {
                *credit = self.control()?["bytes"]
                    .as_u64()
                    .filter(|bytes| (1..=WINDOW as u64).contains(bytes))
                    .ok_or("Invalid transfer credit")? as usize;
            }
            let length = left.min((*credit).min(CHUNK) as u64) as usize;
            let mut data = id.to_le_bytes().to_vec();
            data.resize(4 + length, 0);
            source
                .read_exact(&mut data[4..])
                .map_err(|_| "Cannot read copy")?;
            self.put(true, data, waker)?;
            left -= length as u64;
            *credit -= length;
        }
        Ok(())
    }

    fn message(&self) -> Result<ChannelData, &'static str> {
        self.replies
            .recv_timeout(IDLE)
            .map_err(|_| "Transfer stopped")
    }

    fn control(&self) -> Result<Value, &'static str> {
        let message = self.message()?;
        if message.binary {
            return Err("Expected a transfer control message");
        }
        serde_json::from_slice(&message.data).map_err(|_| "Invalid transfer control message")
    }

    fn clipboard(
        &self,
        whole: Whole,
        allowed: ClipboardCapabilities,
        waker: &Waker,
    ) -> Result<Value, &'static str> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wanted {
            Read { read: u64 },
            Write { write: u64, size: usize },
        }
        match serde_json::from_value(self.control()?).map_err(|_| "Invalid clipboard request")? {
            Wanted::Read { read } if allowed.read => {
                let copy = clipboard::read_whole(whole, read);
                let copy = copy.ok_or("The copy is no longer available")?;
                self.text(json!({"size": copy.len()}), waker)?;
                self.send_bytes(1, copy.len() as u64, copy.as_slice(), &mut 0, waker)?;
                Ok(json!({"done": true}))
            }
            Wanted::Write { write, size }
                if allowed.write && (1..=LARGEST_COPY).contains(&size) =>
            {
                let copy = self.receive_copy(size, waker)?;
                let grant = self.grant.clone();
                let count = clipboard::write_whole(whole, write, &copy, allowed.primary, grant)
                    .ok_or("The clipboard did not take the copy")?;
                Ok(json!({"count": count}))
            }
            _ => Err("Clipboard transfer refused"),
        }
    }

    fn receive_copy(&self, size: usize, waker: &Waker) -> Result<Vec<u8>, &'static str> {
        let mut copy = Vec::with_capacity(size);
        while copy.len() < size {
            let mut credit = (size - copy.len()).min(WINDOW);
            self.text(json!({"bytes": credit}), waker)?;
            while credit > 0 {
                let message = self.message()?;
                let data = files::data(1, message.binary, &message.data)
                    .filter(|data| (1..=CHUNK.min(credit)).contains(&data.len()))
                    .ok_or("Unexpected clipboard data")?;
                copy.extend_from_slice(data);
                credit -= data.len();
            }
        }
        Ok(copy)
    }

    fn text(&self, value: Value, waker: &Waker) -> Result<(), &'static str> {
        let data = value.to_string().into_bytes();
        if data.len() > 65536 {
            return Err("Too many long file names");
        }
        self.put(false, data, waker)
    }

    fn put(&self, binary: bool, data: Vec<u8>, waker: &Waker) -> Result<(), &'static str> {
        let message = ChannelData {
            id: self.channel,
            binary,
            data,
        };
        self.messages
            .send(Outgoing::Message(message))
            .map_err(|_| "File transfer stopped")?;
        waker.wake().map_err(|_| "File transfer stopped")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::Instant};

    /// A worker that does not run, and its wakes.
    fn worker() -> (Worker, mpsc::Receiver<()>) {
        let (wake, wakes) = mpsc::sync_channel(1);
        let waiting = Arc::default();
        (Worker { waiting, wake }, wakes)
    }

    /// A copy that starts in a free place, and the worker's end of it.
    fn start(channel: ChannelId, kind: Kind) -> (Copy, Request) {
        let worker = worker().0;
        let mut place = None;
        assert!(Copy::start(&mut place, channel, kind, &worker));
        let request = worker.waiting.lock().unwrap().take();
        (place.unwrap(), request.unwrap())
    }

    fn allowed() -> ClipboardCapabilities {
        ClipboardCapabilities {
            read: true,
            write: true,
            primary: false,
            os: crate::protocol::GuestOs::Linux,
        }
    }

    #[test]
    fn only_the_selection_is_announced_and_credit_paces_the_open_file() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("notes");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("page");
        fs::write(&path, "abc").unwrap();
        let empty = root.path().join("empty");
        let end = root.path().join("end");
        fs::write(&empty, "").unwrap();
        fs::write(&end, "de").unwrap();
        let entries = open(vec![folder, empty, end]).unwrap();
        assert_eq!(
            json!(entries),
            json!([
                {"name":"notes","parent":0},
                {"name":"page","parent":1,"size":3},
                {"name":"empty","parent":0,"size":0},
                {"name":"end","parent":0,"size":2}
            ])
        );
        // Replacing a name after the offer cannot change what is sent.
        fs::rename(&path, root.path().join("old")).unwrap();
        fs::write(&path, "xyz").unwrap();
        let mut rtc = str0m::RtcConfig::new().build(Instant::now());
        let id = rtc.sdp_api().add_channel(LABEL.into());
        let (copy, request) = start(id, Kind::Files);
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let reply = |value: Value| {
            assert!(copy.receive(ChannelData {
                id,
                binary: false,
                data: value.to_string().into_bytes()
            }));
        };
        let next = || {
            let Outgoing::Message(message) =
                copy.messages.recv_timeout(Duration::from_secs(5)).unwrap()
            else {
                panic!()
            };
            message
        };
        std::thread::scope(|scope| {
            let sent = scope.spawn(move || request.send(entries, &waker));
            assert!(!next().binary);
            reply(json!({"bytes":1}));
            assert_eq!(next().data, b"\x02\0\0\0a");
            assert!(copy.next().is_none());
            reply(json!({"bytes":4}));
            assert_eq!(next().data, b"\x02\0\0\0bc");
            assert_eq!(next().data, b"\x04\0\0\0de");
            assert_eq!(sent.join().unwrap(), Ok(()));
        });
    }

    #[test]
    fn a_picture_needs_all_its_bytes_before_it_can_be_written() {
        let mut rtc = str0m::RtcConfig::new().build(Instant::now());
        let channel = rtc.sdp_api().add_channel(PICTURE_LABEL.into());
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        for complete in [true, false] {
            let (copy, request) = start(channel, Kind::Whole(Whole::Picture, allowed()));
            std::thread::scope(|scope| {
                let waker = &waker;
                let upload = scope.spawn(move || request.receive_copy(3, waker));
                let grant = copy.messages.recv_timeout(Duration::from_secs(5)).unwrap();
                let Outgoing::Message(grant) = grant else {
                    panic!()
                };
                assert_eq!(grant.data, b"{\"bytes\":3}");
                assert!(copy.receive(ChannelData {
                    id: channel,
                    binary: true,
                    data: b"\x01\0\0\0a".to_vec()
                }));
                if complete {
                    assert!(copy.receive(ChannelData {
                        id: channel,
                        binary: true,
                        data: b"\x01\0\0\0bc".to_vec()
                    }));
                } else {
                    drop(copy);
                }
                assert_eq!(
                    upload.join().unwrap().ok(),
                    complete.then(|| b"abc".to_vec())
                );
            });
        }
    }

    #[test]
    fn a_newer_text_or_picture_takes_the_place_of_an_earlier_one_but_not_of_files() {
        let mut rtc = str0m::RtcConfig::new().build(Instant::now());
        let channel = rtc.sdp_api().add_channel(TEXT_LABEL.into());
        let text = Kind::Whole(Whole::Text, allowed());
        let picture = Kind::Whole(Whole::Picture, allowed());
        for (earlier, later, makes_way) in [
            (picture, text, true),
            (text, picture, true),
            (text, text, true),
            (Kind::Files, text, false),
            (text, Kind::Files, false),
            (Kind::Files, Kind::Files, false),
        ] {
            let worker = worker().0;
            let mut place = None;
            assert!(Copy::start(&mut place, channel, earlier, &worker));
            assert_eq!(Copy::start(&mut place, channel, later, &worker), makes_way);
        }
    }

    /// The worker is busy while a viewer starts three texts, each in place of
    /// the one before.
    #[test]
    fn the_worker_serves_the_newest_copy_after_the_one_that_keeps_it_busy() {
        let mut rtc = str0m::RtcConfig::new().build(Instant::now());
        let channel = rtc.sdp_api().add_channel(TEXT_LABEL.into());
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let text = Kind::Whole(Whole::Text, allowed());
        let (worker, wakes) = worker();
        let mut place = None;
        for _ in 0..3 {
            assert!(Copy::start(&mut place, channel, text, &worker));
            // A request that is none gets an answer without a look at the clipboard.
            assert!(place.as_ref().unwrap().receive(ChannelData {
                id: channel,
                binary: false,
                data: b"{}".to_vec()
            }));
        }

        // It gets to what waits, and ends as nothing more can come.
        let Worker { waiting, wake } = worker;
        drop(wake);
        run(&waiting, &wakes, &waker);

        // The newest waited, and has its answer.
        let Some(Outgoing::Message(answer)) = place.unwrap().next() else {
            panic!("no answer");
        };
        assert_eq!(answer.data, br#"{"error":"Invalid clipboard request"}"#);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_cannot_add_anything_to_the_selection() {
        let folder = tempfile::tempdir().unwrap();
        let private = tempfile::tempdir().unwrap();
        let link = folder.path().join("link");
        std::os::unix::fs::symlink(private.path(), &link).unwrap();
        assert!(open(vec![link]).is_err());
        assert!(open(vec![folder.path().to_owned()]).is_err());
    }

    #[test]
    fn empty_items_count_and_a_large_tree_is_refused_whole() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("empty");
        fs::write(&path, "").unwrap();
        assert_eq!(json!(open(vec![path.clone()]).unwrap())[0]["size"], 0);
        assert!(open(vec![path; 257]).is_err());
    }
}
