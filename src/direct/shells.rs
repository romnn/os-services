//! Shells for a viewer's terminals. The viewer opens a channel for each one
//! and types in binary messages. The channel carries the output back, and
//! closes when the shell ends.
//!
//! Text messages are JSON: the size of the viewer's terminal, and credit for
//! the output that it has shown. A KVM paces the output by itself. Without one
//! a shell is much faster than a terminal, so the viewer has to say how far it
//! is, and a shell that is too far ahead waits.

use crate::protocol::{
    ControlRecord, TerminalExitReason, TerminalOpenStatus, TerminalReply, TerminalSize,
};
use crate::services::terminal::Terminals;
use mio::Waker;
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use str0m::channel::{ChannelData, ChannelId};

/// The channel that a viewer opens for a shell, by the name a KVM knows it by.
const LABEL: &str = "guest-terminal";

/// A viewer's shells. They end once this is dropped.
pub struct Shells {
    terminals: Terminals,
    replies: Vec<TerminalReply>,
    last_id: u32,
    open: Vec<Shell>,
    /// The channels to close once the messages for them are sent.
    pub ended: Vec<ChannelId>,
}

struct Shell {
    id: u32,
    channel: ChannelId,
}

impl Shells {
    /// `waker` tells the network when a shell has something for the viewer.
    pub fn new(waker: Arc<Waker>) -> Self {
        let wake = move || {
            let _ = waker.wake();
        };
        Self {
            terminals: Terminals::new(true, wake),
            replies: Vec::new(),
            last_id: 0,
            open: Vec::new(),
            ended: Vec::new(),
        }
    }

    /// The channels of the shells that run.
    pub fn channels(&self) -> impl Iterator<Item = ChannelId> + '_ {
        self.open.iter().map(|shell| shell.channel)
    }

    /// Starts a shell if this channel is for one.
    pub fn channel_opened(&mut self, channel: ChannelId, name: &str) {
        if name != LABEL {
            return;
        }
        self.last_id += 1;
        let session_id = self.last_id;
        self.open.push(Shell {
            id: session_id,
            channel,
        });
        // The viewer's first message is the size.
        let size = TerminalSize { rows: 0, cols: 0 };
        self.handle(ControlRecord::TerminalOpen { session_id, size });
    }

    /// Takes a message on the channel of a shell.
    pub fn receive(&mut self, message: &ChannelData) {
        let mut open = self.open.iter();
        let Some(shell) = open.find(|shell| shell.channel == message.id) else {
            return;
        };
        let session_id = shell.id;
        if message.binary {
            let data = message.data.clone();
            self.handle(ControlRecord::TerminalInput { session_id, data });
        } else if let Some(record) = record(session_id, &message.data) {
            self.handle(record);
        }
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

    /// The next messages for the viewer, with about `budget` bytes of output
    /// at most.
    pub fn next(&mut self, budget: usize) -> Vec<ChannelData> {
        self.terminals.poll(budget, &mut self.replies);
        let mut messages = Vec::new();
        for reply in std::mem::take(&mut self.replies) {
            match reply {
                TerminalReply::Output { session_id, data } => {
                    if let Some(shell) = self.open.iter().find(|shell| shell.id == session_id) {
                        messages.push(ChannelData {
                            id: shell.channel,
                            binary: true,
                            data,
                        });
                    }
                }
                TerminalReply::Opened { session_id, status } => match status {
                    TerminalOpenStatus::Ok => {}
                    TerminalOpenStatus::Busy => {
                        messages.extend(self.end(session_id, "too many shells are open"));
                    }
                    TerminalOpenStatus::Unsupported | TerminalOpenStatus::Failed => {
                        messages.extend(self.end(session_id, "the shell did not start"));
                    }
                },
                TerminalReply::Exited { session_id, reason } => {
                    let reason = match reason {
                        TerminalExitReason::Exited | TerminalExitReason::Closed => "",
                        TerminalExitReason::Failed => "the shell takes no more input",
                    };
                    messages.extend(self.end(session_id, reason));
                }
                TerminalReply::Capabilities { .. } => {}
            }
        }
        messages
    }

    /// Lets the channel of a shell close, and returns the message that says
    /// why, if there is a `reason`. The viewer may have closed it meanwhile.
    fn end(&mut self, session_id: u32, reason: &str) -> Option<ChannelData> {
        let at = self.open.iter().position(|shell| shell.id == session_id)?;
        let id = self.open.swap_remove(at).channel;
        self.ended.push(id);
        (!reason.is_empty()).then(|| ChannelData {
            id,
            binary: false,
            data: reason.into(),
        })
    }

    /// How long the network can wait before it asks for more output, if any
    /// is held back only to go out together.
    pub fn due_in(&self) -> Option<Duration> {
        self.terminals.output_due_in()
    }
}

/// What a KVM would send the service for a viewer's text message, which is
/// `{"rows": 24, "cols": 80}` or `{"credit": 16384}`.
fn record(session_id: u32, message: &[u8]) -> Option<ControlRecord> {
    let message: Value = serde_json::from_slice(message).ok()?;
    if let Some(bytes) = message["credit"].as_u64() {
        let bytes = bytes.try_into().ok()?;
        return Some(ControlRecord::TerminalCredit { session_id, bytes });
    }
    let length = |name: &str| {
        let length = u16::try_from(message[name].as_u64()?).ok()?;
        (length > 0).then_some(length)
    };
    let (rows, cols) = (length("rows")?, length("cols")?);
    let size = TerminalSize { rows, cols };
    Some(ControlRecord::TerminalResize { session_id, size })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::TERMINAL_OUTPUT_WINDOW;
    use mio::{Poll, Token};
    use std::{fs, thread, time::Instant};
    use str0m::{channel::ChannelConfig, Rtc};

    /// A viewer's shells, and the end of the network that they wake.
    fn shells() -> (Shells, Poll) {
        let poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(0)).unwrap();
        (Shells::new(Arc::new(waker)), poll)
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

    /// Waits until `done`, with a look every few milliseconds.
    fn wait_until(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Takes the output of the only shell until it contains `text`.
    fn read_until(shells: &mut Shells, text: &str) -> String {
        let mut output = String::new();
        wait_until(|| {
            for message in shells.next(1024) {
                output.push_str(&String::from_utf8_lossy(&message.data));
            }
            output.contains(text)
        });
        output
    }

    #[test]
    fn a_channel_carries_a_shell_until_that_exits() {
        let (mut shells, _poll) = shells();
        let channel = channels()();
        shells.channel_opened(channel, "guestfile_1");
        assert!(shells.open.is_empty());

        shells.channel_opened(channel, "guest-terminal");
        send(&mut shells, channel, false, r#"{"rows": 33, "cols": 101}"#);
        send(&mut shells, channel, false, r#"{"rows": 0, "cols": 0}"#);
        send(&mut shells, channel, true, "stty size; exit\r");
        read_until(&mut shells, "33 101");
        wait_until(|| {
            // An exit needs no explanation.
            assert!(shells.next(1024).iter().all(|message| message.binary));
            !shells.ended.is_empty()
        });
        assert_eq!(shells.ended, [channel]);
        assert!(shells.open.is_empty());
    }

    #[test]
    fn a_shell_ends_with_its_channel_and_with_the_viewer() {
        let (mut shells, _poll) = shells();
        let mut channel = channels();
        let mut start = || {
            let channel = channel();
            shells.channel_opened(channel, "guest-terminal");
            // The echo of the command does not have the number.
            send(
                &mut shells,
                channel,
                true,
                "echo shell=$$=; exec sleep 1000\r",
            );
            let mut output = String::new();
            let mut number = None;
            wait_until(|| {
                for message in shells.next(1024) {
                    output.push_str(&String::from_utf8_lossy(&message.data));
                }
                let mut parts = output
                    .split("shell=")
                    .filter_map(|part| part.split_once('='));
                number = parts.find_map(|(number, _)| number.parse::<u32>().ok());
                number.is_some()
            });
            (channel, format!("/proc/{}", number.unwrap()))
        };
        let (closed, first) = start();
        let (_, second) = start();
        assert!(fs::exists(&first).unwrap() && fs::exists(&second).unwrap());

        shells.channel_closed(closed);
        wait_until(|| !fs::exists(&first).unwrap());
        assert!(fs::exists(&second).unwrap());
        // It says nothing about a channel that the viewer closed.
        assert!(shells.next(0).is_empty() && shells.ended.is_empty());

        drop(shells);
        wait_until(|| !fs::exists(&second).unwrap());
    }

    #[test]
    fn a_shell_that_is_refused_says_why() {
        let (mut shells, _poll) = shells();
        let mut channel = channels();
        for _ in 0..4 {
            shells.channel_opened(channel(), "guest-terminal");
        }
        let fifth = channel();
        shells.channel_opened(fifth, "guest-terminal");
        let expected = ChannelData {
            id: fifth,
            binary: false,
            data: "too many shells are open".into(),
        };
        assert_eq!(shells.next(0), [expected]);
        assert_eq!(shells.ended, [fifth]);
    }

    #[test]
    fn a_shell_waits_until_the_viewer_has_shown_its_output() {
        let (mut shells, _poll) = shells();
        let channel = channels()();
        shells.channel_opened(channel, "guest-terminal");
        send(&mut shells, channel, true, "exec yes\r");
        let mut taken = 0;
        let mut take = |shells: &mut Shells, expected: usize| {
            wait_until(|| {
                let messages = shells.next(usize::MAX);
                taken += messages.iter().map(|it| it.data.len()).sum::<usize>();
                taken >= expected
            });
            // There is more, but it stays with the shell.
            thread::sleep(Duration::from_millis(50));
            assert!(shells.next(usize::MAX).is_empty());
            assert_eq!(taken, expected);
        };
        take(&mut shells, TERMINAL_OUTPUT_WINDOW);
        send(&mut shells, channel, false, r#"{"credit": 16384}"#);
        take(&mut shells, TERMINAL_OUTPUT_WINDOW + 16384);
    }
}
