//! The files that a viewer drops on this computer, written on a thread of
//! their own: a disk can be slow, and the network does not wait.
//!
//! A viewer announces each file with a call, opens the channel that the answer
//! names, and sends the data there as far as the service has given it credit.

use crate::protocol::{codec::valid_file_name, DroppedFile, FileRecord, FileReply, FileStatus};
use crate::services::file_transfer;
use mio::Waker;
use serde_json::{json, Value};
use std::sync::{mpsc, Arc};
use str0m::channel::{ChannelData, ChannelId};

/// The network's end of a viewer's files. Once it is dropped, the thread
/// deletes a file that is not complete.
pub struct Files {
    records: mpsc::Sender<FileRecord>,
    replies: mpsc::Receiver<FileReply>,
    pub copy: Option<super::copied::Copy>,
    last_id: u32,
    /// The files whose channel is not open yet.
    announced: Vec<DroppedFile>,
    transfers: Vec<Transfer>,
}

/// The thread's end of a viewer's files.
pub struct Session {
    records: mpsc::Receiver<FileRecord>,
    replies: mpsc::Sender<FileReply>,
}

struct Transfer {
    id: u32,
    channel: ChannelId,
    /// How many bytes came so far.
    received: u64,
}

impl Files {
    pub fn new() -> (Self, Session) {
        let (records, received) = mpsc::channel();
        let (sender, replies) = mpsc::channel();
        let session = Session {
            records: received,
            replies: sender,
        };
        let files = Self {
            records,
            replies,
            copy: None,
            last_id: 0,
            announced: Vec::new(),
            transfers: Vec::new(),
        };
        (files, session)
    }

    /// Takes the call that announces a file, and returns its result. None
    /// when it does not announce exactly one file with a proper name.
    pub fn announce(&mut self, params: &Value) -> Option<Value> {
        let [file] = params["drop"]["files"].as_array()?.as_slice() else {
            return None;
        };
        let name = file["name"].as_str().filter(|name| valid_file_name(name))?;
        let size = file["size"].as_u64()?;
        self.last_id += 1;
        self.announced.push(DroppedFile {
            transfer_id: self.last_id,
            size,
            name: name.to_owned(),
        });
        Some(json!({"channel": label(self.last_id), "transfers": [self.last_id]}))
    }

    /// Starts the transfer that this channel is for, if it is for one.
    pub fn channel_opened(&mut self, channel: ChannelId, name: &str) {
        let mut announced = self.announced.iter();
        let Some(at) = announced.position(|file| label(file.transfer_id) == name) else {
            return;
        };
        let file = self.announced.swap_remove(at);
        self.transfers.push(Transfer {
            id: file.transfer_id,
            channel,
            received: 0,
        });
        let _ = self.records.send(FileRecord::Drop { files: vec![file] });
    }

    /// Takes a message on the channel of a file. One that is no data ends the
    /// transfer, as the file would not be what the viewer has.
    pub fn receive(&mut self, message: &ChannelData) {
        let mut transfers = self.transfers.iter_mut();
        let Some(transfer) = transfers.find(|transfer| transfer.channel == message.id) else {
            return;
        };
        let transfer_id = transfer.id;
        let data = data(transfer_id, message.binary, &message.data);
        let _ = self.records.send(match data {
            Some(data) => {
                let offset = transfer.received;
                transfer.received += data.len() as u64;
                FileRecord::Chunk {
                    transfer_id,
                    offset,
                    data: data.to_vec(),
                }
            }
            None => FileRecord::Cancel { transfer_id },
        });
    }

    /// Ends the transfer of a closed channel. A complete file stays.
    pub fn channel_closed(&mut self, channel: ChannelId) {
        self.copy.take_if(|copy| copy.channel == channel);
        let mut transfers = self.transfers.iter();
        if let Some(at) = transfers.position(|transfer| transfer.channel == channel) {
            let transfer_id = self.transfers.swap_remove(at).id;
            let _ = self.records.send(FileRecord::Cancel { transfer_id });
        }
    }

    /// The next message for the viewer, if there is one.
    pub fn next(&self) -> Option<(ChannelId, Value)> {
        while let Ok(reply) = self.replies.try_recv() {
            let (id, message) = message(reply);
            let mut transfers = self.transfers.iter();
            // The viewer may have closed the channel meanwhile.
            if let Some(transfer) = transfers.find(|transfer| transfer.id == id) {
                return Some((transfer.channel, message));
            }
        }
        None
    }
}

/// Serves the sessions one after the other. `waker` tells the network of each
/// reply.
pub fn run(sessions: mpsc::Receiver<Session>, waker: &Arc<Waker>) {
    for Session { records, replies } in sessions {
        let waker = waker.clone();
        let mut files = file_transfer::Files::new(true, move |reply| {
            let _ = replies.send(reply);
            let _ = waker.wake();
        });
        for record in records {
            files.handle(record);
        }
    }
}

fn label(transfer_id: u32) -> String {
    format!("guestfile_{transfer_id}")
}

/// The data in a message for this transfer: it follows the ID of the transfer.
pub(super) fn data(transfer_id: u32, binary: bool, message: &[u8]) -> Option<&[u8]> {
    let (id, data) = message.split_first_chunk()?;
    (binary && u32::from_le_bytes(*id) == transfer_id).then_some(data)
}

/// The transfer that a reply is for, and what a KVM tells the viewer then.
fn message(reply: FileReply) -> (u32, Value) {
    match reply {
        FileReply::Ready {
            transfer_id,
            credit: bytes,
        }
        | FileReply::Credit { transfer_id, bytes } => {
            let credit = json!({"type": "credit", "transfer": transfer_id, "bytes": bytes});
            (transfer_id, credit)
        }
        FileReply::Done {
            transfer_id,
            status,
            path,
        } => {
            let status = match status {
                FileStatus::Ok => "ok",
                FileStatus::Failed => "failed",
                FileStatus::Cancelled => "cancelled",
            };
            let mut done = json!({"type": "done", "transfer": transfer_id, "status": status});
            if !path.is_empty() {
                done["path"] = path.into();
            }
            (transfer_id, done)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announced(files: &mut Files, list: Value) -> Option<Value> {
        files.announce(&json!({"drop": {"files": list}}))
    }

    #[test]
    fn a_viewer_announces_one_file_that_stays_in_its_folder() {
        let (mut files, _session) = Files::new();

        let first = announced(&mut files, json!([{"name": "a.txt", "size": 7}]));
        let second = announced(&mut files, json!([{"name": "a.txt", "size": 0}]));
        let expected = json!({"channel": "guestfile_1", "transfers": [1]});
        assert_eq!(first, Some(expected));
        let expected = json!({"channel": "guestfile_2", "transfers": [2]});
        assert_eq!(second, Some(expected));

        for name in ["", "..", "../a.txt", "/a.txt", "a\\b", "a\nb"] {
            let refused = announced(&mut files, json!([{"name": name, "size": 7}]));
            assert_eq!(refused, None, "{name:?}");
        }
        let two = json!([{"name": "a", "size": 7}, {"name": "b", "size": 7}]);
        assert_eq!(announced(&mut files, two), None);
        assert_eq!(announced(&mut files, json!([])), None);
        assert_eq!(files.announced.len(), 2);
    }

    #[test]
    fn only_data_of_the_transfer_goes_into_its_file() {
        assert_eq!(data(3, true, b"\x03\0\0\0text"), Some(&b"text"[..]));
        assert_eq!(data(3, true, b"\x03\0\0\0"), Some(&b""[..]));
        assert_eq!(data(3, false, b"\x03\0\0\0text"), None);
        assert_eq!(data(3, true, b"\x04\0\0\0text"), None);
        assert_eq!(data(3, true, b"\x03\0"), None);
    }

    #[test]
    fn the_viewer_gets_the_messages_of_a_kvm() {
        let ready = FileReply::Ready {
            transfer_id: 3,
            credit: 512,
        };
        let credit = json!({"type": "credit", "transfer": 3, "bytes": 512});
        assert_eq!(message(ready), (3, credit.clone()));
        let more = FileReply::Credit {
            transfer_id: 3,
            bytes: 512,
        };
        assert_eq!(message(more), (3, credit));

        let done = |status, path: &str| {
            message(FileReply::Done {
                transfer_id: 3,
                status,
                path: path.into(),
            })
        };
        let expected = json!({"type": "done", "transfer": 3, "status": "ok", "path": "/a.txt"});
        assert_eq!(done(FileStatus::Ok, "/a.txt"), (3, expected));
        let expected = json!({"type": "done", "transfer": 3, "status": "failed"});
        assert_eq!(done(FileStatus::Failed, ""), (3, expected));
        let expected = json!({"type": "done", "transfer": 3, "status": "cancelled"});
        assert_eq!(done(FileStatus::Cancelled, ""), (3, expected));
    }
}
