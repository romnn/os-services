//! A viewer can ask for the files on this computer's clipboard. Only the
//! desktop supplies paths. The viewer returns credit on the same ordered
//! channel and closes it to stop the copy.

use super::viewer::Outgoing;
use crate::{protocol::codec::valid_file_name, services::clipboard};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, OpenOptions};
use mio::Waker;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    io::{self, Read},
    path::PathBuf,
    sync::mpsc,
    time::Duration,
};
use str0m::channel::{ChannelData, ChannelId};

pub const LABEL: &str = "guest-file-paste";

#[derive(Deserialize)]
struct Credit {
    bytes: u64,
}

pub struct Copy {
    pub channel: ChannelId,
    replies: mpsc::SyncSender<Credit>,
    messages: mpsc::Receiver<Outgoing>,
}

pub struct Request {
    channel: ChannelId,
    replies: mpsc::Receiver<Credit>,
    messages: mpsc::SyncSender<Outgoing>,
}

impl Copy {
    pub fn start(channel: ChannelId, worker: &mpsc::SyncSender<Request>) -> Option<Self> {
        let (replies, incoming) = mpsc::sync_channel(8);
        let (outgoing, messages) = mpsc::sync_channel(4);
        worker
            .try_send(Request {
                channel,
                replies: incoming,
                messages: outgoing,
            })
            .ok()?;
        Some(Self {
            channel,
            replies,
            messages,
        })
    }

    pub fn receive(&self, message: &ChannelData) -> bool {
        !message.binary
            && serde_json::from_slice(&message.data)
                .is_ok_and(|reply| self.replies.try_send(reply).is_ok())
    }

    pub fn next(&self) -> Option<Outgoing> {
        self.messages.try_recv().ok()
    }
}

/// One worker serves all viewers. A repeated request cannot start another
/// thread or open a second set of files.
pub fn run(requests: mpsc::Receiver<Request>, waker: &Waker) {
    for request in requests {
        let result = selection().and_then(|entries| request.send(entries, waker));
        let answer = match result {
            Ok(()) => json!({"done": true}),
            Err(reason) => json!({"error": reason}),
        };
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
            let Some(mut source) = entry.source else {
                continue;
            };
            let mut left = source.size;
            while left > 0 {
                if credit == 0 {
                    credit = self
                        .replies
                        .recv_timeout(Duration::from_secs(30))
                        .map_err(|_| "File transfer stopped")?
                        .bytes;
                    if !(1..=512 * 1024).contains(&credit) {
                        return Err("Invalid file credit");
                    }
                }
                let length = left.min(credit).min(32 * 1024);
                let mut data = id.to_le_bytes().to_vec();
                data.resize(4 + length as usize, 0);
                source
                    .file
                    .read_exact(&mut data[4..])
                    .map_err(|_| "Cannot read a copied file")?;
                self.put(true, data, waker)?;
                left -= length;
                credit -= length;
            }
        }
        Ok(())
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
        let (worker, requests) = mpsc::sync_channel(1);
        let copy = Copy::start(id, &worker).unwrap();
        let request = requests.recv().unwrap();
        let poll = mio::Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), mio::Token(0)).unwrap();
        let reply = |value: Value| {
            assert!(copy.receive(&ChannelData {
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
