//! Shells for a viewer's terminals. The viewer opens a channel for each one
//! and types in binary messages. The channel carries the output back, and
//! closes when the shell ends.
//!
//! Text messages are JSON: the size of the viewer's terminal, which starts the
//! shell, and credit for output. The network can receive output faster than
//! the viewer can write it to its terminal. So the viewer returns credit as it
//! consumes the output, and a shell without credit waits.

use super::viewer::Outgoing;
use crate::protocol::{
    ControlRecord, TerminalExitReason, TerminalOpenStatus, TerminalReply, TerminalSize,
};
use crate::services::terminal::Terminals;
use mio::Waker;
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use str0m::channel::{ChannelData, ChannelId};

const LABEL: &str = "guest-terminal";

/// A viewer's shells. They end once this is dropped.
pub struct Shells {
    terminals: Terminals,
    replies: Vec<TerminalReply>,
    last_id: u32,
    open: Vec<Shell>,
}

struct Shell {
    id: u32,
    channel: ChannelId,
    /// Whether the size of the viewer's terminal has arrived.
    started: bool,
}

impl Shells {
    /// `allowed` says whether the viewer may have a shell. `waker` tells the
    /// network when a shell has something for the viewer.
    pub fn new(allowed: bool, waker: Arc<Waker>) -> Self {
        let wake = move || {
            let _ = waker.wake();
        };
        Self {
            terminals: Terminals::new(allowed, wake),
            replies: Vec::new(),
            last_id: 0,
            open: Vec::new(),
        }
    }

    /// Whether the viewer may have a shell.
    pub fn are_allowed(&self) -> bool {
        self.terminals.shell_enabled()
    }

    /// The channels of the shells that have not ended.
    pub fn channels(&self) -> impl Iterator<Item = ChannelId> + '_ {
        self.open.iter().map(|shell| shell.channel)
    }

    /// Takes a channel if it is for a shell.
    pub fn channel_opened(&mut self, channel: ChannelId, name: &str) {
        if name == LABEL {
            self.last_id += 1;
            self.open.push(Shell {
                id: self.last_id,
                channel,
                started: false,
            });
        }
    }

    /// Takes a message on the channel of a shell.
    pub fn receive(&mut self, message: &ChannelData) {
        let mut open = self.open.iter_mut();
        let Some(shell) = open.find(|shell| shell.channel == message.id) else {
            return;
        };
        let session_id = shell.id;
        let record = if message.binary {
            let data = message.data.clone();
            ControlRecord::TerminalInput { session_id, data }
        } else {
            match Text::decode(&message.data) {
                None => return,
                Some(Text::Credit(bytes)) => ControlRecord::TerminalCredit { session_id, bytes },
                // A terminal that does not know its size says 0, for which the
                // shell gets the default.
                Some(Text::Size(size)) if !shell.started => {
                    shell.started = true;
                    ControlRecord::TerminalOpen { session_id, size }
                }
                Some(Text::Size(size)) if size.rows > 0 && size.cols > 0 => {
                    ControlRecord::TerminalResize { session_id, size }
                }
                Some(Text::Size(_)) => return,
            }
        };
        self.handle(record);
    }

    /// Ends the shell of a closed channel.
    pub fn channel_closed(&mut self, channel: ChannelId) {
        let mut open = self.open.iter();
        if let Some(at) = open.position(|shell| shell.channel == channel) {
            let session_id = self.open.swap_remove(at).id;
            self.handle(ControlRecord::TerminalClose { session_id });
        }
    }

    fn handle(&mut self, record: ControlRecord) {
        self.terminals.handle(record, &mut self.replies);
    }

    /// What goes to the viewer next, with `room` bytes of output at most. The
    /// channel of a shell that ended closes after the last output.
    pub fn next(&mut self, room: usize) -> Vec<Outgoing> {
        self.terminals.poll(room, &mut self.replies);
        let mut outgoing = Vec::new();
        for reply in std::mem::take(&mut self.replies) {
            let (session_id, reason) = match reply {
                TerminalReply::Output { session_id, data } => {
                    if let Some(shell) = self.open.iter().find(|shell| shell.id == session_id) {
                        outgoing.push(Outgoing::Message(ChannelData {
                            id: shell.channel,
                            binary: true,
                            data,
                        }));
                    }
                    continue;
                }
                TerminalReply::Capabilities { .. } => continue,
                TerminalReply::Opened { session_id, status } => match status {
                    TerminalOpenStatus::Ok => continue,
                    TerminalOpenStatus::Busy => (session_id, "too many shells are open"),
                    TerminalOpenStatus::Unsupported => (session_id, "shells are not allowed"),
                    TerminalOpenStatus::Failed => (session_id, "the shell did not start"),
                },
                TerminalReply::Exited { session_id, reason } => match reason {
                    TerminalExitReason::Exited | TerminalExitReason::Closed => (session_id, ""),
                    TerminalExitReason::Failed => (session_id, "the shell takes no more input"),
                },
            };
            // The viewer may have closed the channel meanwhile.
            let Some(at) = self.open.iter().position(|shell| shell.id == session_id) else {
                continue;
            };
            let id = self.open.swap_remove(at).channel;
            if !reason.is_empty() {
                outgoing.push(Outgoing::Message(ChannelData {
                    id,
                    binary: false,
                    data: reason.into(),
                }));
            }
            outgoing.push(Outgoing::Close(id));
        }
        outgoing
    }

    /// How long the network can wait before it asks for more output, if any
    /// is held back only to go out together.
    pub fn due_in(&self) -> Option<Duration> {
        self.terminals.output_due_in()
    }
}

/// A viewer's text message: `{"rows": 24, "cols": 80}` or `{"credit": 16384}`.
enum Text {
    Size(TerminalSize),
    Credit(u32),
}

impl Text {
    fn decode(message: &[u8]) -> Option<Self> {
        let message: Value = serde_json::from_slice(message).ok()?;
        if let Some(bytes) = message["credit"].as_u64() {
            return Some(Self::Credit(bytes.try_into().ok()?));
        }
        let length = |name: &str| u16::try_from(message[name].as_u64()?).ok();
        let (rows, cols) = (length("rows")?, length("cols")?);
        Some(Self::Size(TerminalSize { rows, cols }))
    }
}

// They type into a Unix shell. `services::terminal` tests that of Windows.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::protocol::TERMINAL_OUTPUT_WINDOW;
    use mio::{Poll, Token};
    use std::{
        process::{Command, Stdio},
        thread,
        time::Instant,
    };
    use str0m::{channel::ChannelConfig, Rtc};

    const SIZE: &str = r#"{"rows": 33, "cols": 101}"#;
    const UNKNOWN_SIZE: &str = r#"{"rows": 0, "cols": 0}"#;

    /// A viewer's shells, and the end of the network that they wake.
    fn shells(allowed: bool) -> (Shells, Poll) {
        let poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(0)).unwrap();
        (Shells::new(allowed, Arc::new(waker)), poll)
    }

    fn channels() -> impl FnMut() -> ChannelId {
        let mut rtc = Rtc::new(Instant::now());
        move || {
            rtc.direct_api()
                .create_data_channel(ChannelConfig::default())
        }
    }

    fn send(shells: &mut Shells, id: ChannelId, binary: bool, data: &str) {
        let data = data.into();
        shells.receive(&ChannelData { id, binary, data });
    }

    fn start(shells: &mut Shells, channel: ChannelId) {
        shells.channel_opened(channel, LABEL);
        send(shells, channel, false, SIZE);
    }

    /// What a shell printed in these messages.
    fn output(outgoing: &[Outgoing]) -> Vec<u8> {
        let output = outgoing.iter().filter_map(|it| match it {
            Outgoing::Message(message) if message.binary => Some(message.data.as_slice()),
            _ => None,
        });
        output.flatten().copied().collect()
    }

    /// Waits until `done`, with a look every few milliseconds.
    fn wait_until(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether the process with this number is there.
    fn runs(process: u32) -> bool {
        let mut kill = Command::new("kill");
        kill.args(["-0", &process.to_string()]);
        kill.stderr(Stdio::null()).status().unwrap().success()
    }

    #[test]
    fn a_channel_carries_a_shell_until_that_exits() {
        let (mut shells, _poll) = shells(true);
        let channel = channels()();
        shells.channel_opened(channel, "guestfile_1");
        assert!(shells.open.is_empty());

        // The shell starts with the size.
        shells.channel_opened(channel, LABEL);
        send(&mut shells, channel, true, "exit\r");
        send(&mut shells, channel, false, SIZE);
        // One that is not known does not change it.
        send(&mut shells, channel, false, UNKNOWN_SIZE);
        send(&mut shells, channel, true, "stty size; exit\r");
        let mut outgoing = Vec::new();
        wait_until(|| {
            outgoing.extend(shells.next(1024));
            shells.open.is_empty()
        });
        let printed = output(&outgoing);
        let printed = String::from_utf8_lossy(&printed);
        assert!(printed.contains("33 101"), "{printed:?}");

        // The channel closes last, and an exit needs no explanation.
        let (last, before) = outgoing.split_last().unwrap();
        assert_eq!(*last, Outgoing::Close(channel));
        let is_output = |it: &Outgoing| matches!(it, Outgoing::Message(it) if it.binary);
        assert!(before.iter().all(is_output));
    }

    #[test]
    fn a_terminal_of_unknown_size_gets_the_default() {
        let (mut shells, _poll) = shells(true);
        let channel = channels()();
        shells.channel_opened(channel, LABEL);
        send(&mut shells, channel, false, UNKNOWN_SIZE);
        send(&mut shells, channel, true, "stty size\r");
        let mut printed = Vec::new();
        wait_until(|| {
            printed.extend(output(&shells.next(1024)));
            String::from_utf8_lossy(&printed).contains("24 80")
        });
    }

    #[test]
    fn a_shell_ends_with_its_channel_and_with_the_viewer() {
        let (mut shells, _poll) = shells(true);
        let mut channel = channels();
        let mut start = || {
            let channel = channel();
            start(&mut shells, channel);
            // The echo of the command does not have the number.
            let command = "echo shell=$$=; exec sleep 1000\r";
            send(&mut shells, channel, true, command);
            let mut printed = Vec::new();
            let mut number = None;
            wait_until(|| {
                printed.extend(output(&shells.next(1024)));
                let printed = String::from_utf8_lossy(&printed);
                let mut parts = printed.split("shell=").filter_map(|it| it.split_once('='));
                number = parts.find_map(|(number, _)| number.parse::<u32>().ok());
                number.is_some()
            });
            (channel, number.unwrap())
        };
        let (closed, first) = start();
        let (_, second) = start();
        assert!(runs(first) && runs(second));

        shells.channel_closed(closed);
        wait_until(|| !runs(first));
        assert!(runs(second));
        // It says nothing about a channel that the viewer closed.
        assert!(shells.next(0).is_empty());

        drop(shells);
        wait_until(|| !runs(second));
    }

    #[test]
    fn a_shell_that_is_refused_says_why() {
        let (mut four, _poll) = shells(true);
        let mut channel = channels();
        for _ in 0..4 {
            start(&mut four, channel());
        }
        let refused = |shells: &mut Shells, id, reason: &str| {
            start(shells, id);
            let data = reason.into();
            let message = ChannelData {
                id,
                binary: false,
                data,
            };
            let expected = [Outgoing::Message(message), Outgoing::Close(id)];
            assert_eq!(shells.next(0), expected);
        };
        refused(&mut four, channel(), "too many shells are open");
        let (mut none, _poll) = shells(false);
        refused(&mut none, channel(), "shells are not allowed");
    }

    #[test]
    fn output_keeps_to_the_room_and_to_the_credit() {
        let (mut shells, _poll) = shells(true);
        let channel = channels()();
        shells.channel_opened(channel, LABEL);
        // This stands in for a shell, so no size starts one.
        shells.open[0].started = true;
        let print = shells.terminals.printing(shells.open[0].id);
        for _ in 0..3 {
            print(&[b'x'; TERMINAL_OUTPUT_WINDOW / 2 + 1]);
        }
        let taken = |shells: &mut Shells, room| {
            // What follows other output goes out a moment later.
            let mut bytes = output(&shells.next(room)).len();
            while let (0, Some(due)) = (bytes, shells.due_in()) {
                thread::sleep(due);
                bytes = output(&shells.next(room)).len();
            }
            bytes
        };
        assert_eq!(taken(&mut shells, 1000), 1000);
        let left = TERMINAL_OUTPUT_WINDOW - 1000;
        assert_eq!(taken(&mut shells, usize::MAX), left);
        assert_eq!(taken(&mut shells, usize::MAX), 0);
        send(&mut shells, channel, false, r#"{"credit": 16384}"#);
        assert_eq!(taken(&mut shells, usize::MAX), 16384);
    }
}
