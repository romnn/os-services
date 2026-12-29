//! Captures the monitor of the default output over the PulseAudio protocol.

use super::{encoder::PACKET_FRAMES, CHANNELS, RATE};
pub use crate::direct::pulse::is_available;
use crate::direct::pulse::{Connection, COMMANDS};
use pulseaudio::protocol::{
    stream::{BufferAttr, StreamFlags},
    ChannelMap, ChannelVolume, Command, CorkStreamParams, CreateRecordStreamReply, GetSourceInfo,
    RecordStreamParams, SampleFormat, SampleSpec, ServerInfo, SourceInfo, SubscriptionMask,
    TagStructReader,
};
use std::{
    borrow::Cow,
    error::Error,
    ffi::CString,
    io::{self, BufRead},
};

/// Numbers for the requests whose answers come between the sound.
const START: u32 = 99;
const SUBSCRIBE: u32 = 100;
const DEFAULT_OUTPUT: u32 = 101;

/// A stream of what an output plays.
pub struct Capture {
    connection: Connection,
    /// The name of the output.
    output: CString,
}

impl Capture {
    pub fn open(_silent: bool, _wanted: &dyn Fn() -> bool) -> Result<Self, Box<dyn Error>> {
        Self::of_default(Connection::open()?)
    }

    /// Starts the stream of the output that is the default.
    fn of_default(mut connection: Connection) -> Result<Self, Box<dyn Error>> {
        let server: ServerInfo = connection.ask(&Command::GetServerInfo)?;
        let output = server.default_sink_name.ok_or("there is no output")?;
        let mut capture = Self::record(connection, output)?;
        // The answers come between the sound. The second one tells of an
        // output that became the default before the first one counted.
        let subscribe = Command::Subscribe(SubscriptionMask::SERVER);
        capture.connection.tell(SUBSCRIBE, &subscribe)?;
        capture.ask_for_default()?;
        Ok(capture)
    }

    fn record(mut connection: Connection, output: CString) -> Result<Self, Box<dyn Error>> {
        let monitor = CString::new([output.as_bytes(), b".monitor"].concat())?;
        let request = Command::CreateRecordStream(stream(monitor));
        let stream: CreateRecordStreamReply = connection.ask(&request)?;

        // A microphone can have the requested name. Check what this
        // source monitors before letting the stream start.
        let source: SourceInfo = connection.ask(&Command::GetSourceInfo(GetSourceInfo {
            index: Some(stream.sink_index),
            name: None,
        }))?;
        if source.index != stream.sink_index
            || stream.sink_name.as_ref() != Some(&source.name)
            || source.monitor_of_sink_index.is_none()
        {
            return Err(format!("{:?} is not an output monitor", source.name).into());
        }
        let start = Command::CorkRecordStream(CorkStreamParams {
            channel: stream.channel,
            cork: false,
        });
        connection.tell(START, &start)?;
        Ok(Self { connection, output })
    }

    /// The name of the output.
    pub fn output(&self) -> Cow<'_, str> {
        self.output.to_string_lossy()
    }

    /// Waits for the next message of the server, and appends the sound in it
    /// to `samples`. There is none in many of them. False when no message came
    /// for a while, as from an output that is suspended or only starts.
    pub fn read(&mut self, samples: &mut Vec<f32>) -> Result<bool, Box<dyn Error>> {
        match self.connection.server.fill_buf() {
            Ok([]) => return Err("the sound server left".into()),
            Ok(_) => {}
            Err(error) if is_timeout(&error) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        let (channel, message) = self.connection.next()?;
        if channel == COMMANDS {
            self.obey(&message)?;
            return Ok(true);
        }
        if message.is_empty() || !message.len().is_multiple_of(CHANNELS * size_of::<f32>()) {
            return Err("the sound server sent an incomplete frame".into());
        }
        let (encoded, _) = message.as_chunks();
        samples.extend(encoded.iter().copied().map(f32::from_le_bytes));
        Ok(true)
    }

    /// Looks after a message that carries no sound. An error when the stream
    /// is over.
    fn obey(&mut self, mut message: &[u8]) -> Result<(), Box<dyn Error>> {
        // One that cannot be read is one that this does not wait for.
        let version = self.connection.version;
        let Ok((number, command)) = Command::read_tag_prefixed(&mut message, version) else {
            return Ok(());
        };
        match command {
            Command::Error(error) => Err(format!("the sound server refuses: {error:?}").into()),
            Command::RecordStreamKilled(_) => Err("the output is gone".into()),
            // The new source could be a microphone.
            Command::RecordStreamMoved(to) => {
                Err(format!("the sound server moved it to {:?}", to.device_name).into())
            }
            Command::SubscribeEvent(_) => self.ask_for_default(),
            Command::Reply if number == DEFAULT_OUTPUT => {
                let mut answer = TagStructReader::new(&mut message, version);
                let server: ServerInfo = answer.read()?;
                if server.default_sink_name.as_ref() != Some(&self.output) {
                    return Err("another output is the default".into());
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Asks for the output that is the default now. `obey` gets the answer.
    fn ask_for_default(&mut self) -> Result<(), Box<dyn Error>> {
        self.connection
            .tell(DEFAULT_OUTPUT, &Command::GetServerInfo)
    }
}

/// The stream to ask for, of what goes to an output, which is what its
/// `monitor` records.
fn stream(monitor: CString) -> RecordStreamParams {
    let channels = CHANNELS as u8;
    RecordStreamParams {
        sample_spec: SampleSpec {
            format: SampleFormat::Float32Le,
            channels,
            sample_rate: RATE,
        },
        channel_map: ChannelMap::stereo(),
        source_name: Some(monitor),
        buffer_attr: BufferAttr {
            fragment_size: (PACKET_FRAMES * CHANNELS * size_of::<f32>()) as u32,
            ..BufferAttr::default()
        },
        flags: StreamFlags {
            start_corked: true,
            // The output works in steps of a packet then.
            adjust_latency: true,
            // PulseAudio moves the stream of an output that is gone to the
            // default input, which is a microphone.
            no_move: true,
            // Neither muted nor at a volume that was set for this program before.
            start_muted: Some(false),
            ..StreamFlags::default()
        },
        cvolume: Some(ChannelVolume::norm(channels)),
        ..RecordStreamParams::default()
    }
}

fn is_timeout(error: &io::Error) -> bool {
    use io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
    matches!(error.kind(), Interrupted | TimedOut | WouldBlock)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::{pulse::PATIENCE, sound::Sound};
    use mio::{Poll, Token, Waker};
    use pulseaudio::protocol::{
        self, read_command_message, write_memblock, write_reply_message, AuthReply, CommandReply,
        RecordStreamMovedParams, SetClientNameReply, SubscriptionEvent, SubscriptionEventFacility,
        SubscriptionEventType,
    };
    use std::{io::BufReader, os::unix::net::UnixStream, thread};

    const VERSION: u16 = protocol::MAX_VERSION;
    const RECORDING: u32 = 7;

    fn monitor(output: &str) -> SourceInfo {
        SourceInfo {
            index: 42,
            name: CString::new(format!("{output}.monitor")).unwrap(),
            monitor_of_sink_index: Some(3),
            monitor_of_sink_name: Some(CString::new(output).unwrap()),
            ..SourceInfo::default()
        }
    }

    /// The server's end of a connection.
    struct Server {
        capture: BufReader<UnixStream>,
    }

    impl Server {
        fn expect(&mut self) -> (u32, Command) {
            read_command_message(&mut self.capture, VERSION).unwrap()
        }

        fn reply(&mut self, number: u32, answer: &impl CommandReply) {
            write_reply_message(self.capture.get_mut(), number, answer, VERSION).unwrap();
        }

        fn say(&mut self, command: &Command) {
            protocol::write_command_message(self.capture.get_mut(), u32::MAX, command, VERSION)
                .unwrap();
        }

        /// Answers the next message, which asks for the default output.
        fn name_default(&mut self, name: &str) {
            let (number, request) = self.expect();
            assert_eq!(request, Command::GetServerInfo);
            let default_sink_name = Some(CString::new(name).unwrap());
            let info = ServerInfo {
                server_name: Some(c"PulseAudio (on PipeWire)".into()),
                default_sink_name,
                ..ServerInfo::default()
            };
            self.reply(number, &info);
        }

        fn introduce(&mut self) {
            let (number, _) = self.expect();
            let auth = AuthReply {
                version: VERSION,
                ..AuthReply::default()
            };
            self.reply(number, &auth);
            let (number, _) = self.expect();
            self.reply(number, &SetClientNameReply { client_id: 1 });
        }

        /// Offers this source and returns the stream the capture asked for.
        fn offer(&mut self, source: &SourceInfo) -> RecordStreamParams {
            let (number, request) = self.expect();
            let Command::CreateRecordStream(stream) = request else {
                panic!("not a stream: {request:?}");
            };
            assert!(stream.flags.start_corked);
            assert!(stream.flags.no_move);
            let answer = CreateRecordStreamReply {
                channel: RECORDING,
                sink_index: source.index,
                sink_name: Some(source.name.clone()),
                ..CreateRecordStreamReply::default()
            };
            self.reply(number, &answer);
            let (number, request) = self.expect();
            let query = GetSourceInfo {
                index: Some(source.index),
                name: None,
            };
            assert_eq!(request, Command::GetSourceInfo(query));
            self.reply(number, source);
            stream
        }

        fn start_stream(&mut self, output: &str) -> RecordStreamParams {
            let stream = self.offer(&monitor(output));
            let (number, request) = self.expect();
            let start = CorkStreamParams {
                channel: RECORDING,
                cork: false,
            };
            assert_eq!(request, Command::CorkRecordStream(start));
            protocol::write_ack_message(self.capture.get_mut(), number).unwrap();
            stream
        }
    }

    fn serve<T: Send + 'static>(
        answer: impl FnOnce(Server) -> T + Send + 'static,
    ) -> (Connection, thread::JoinHandle<T>) {
        let (socket, other) = UnixStream::pair().unwrap();
        socket.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut server = Server {
            capture: BufReader::new(other),
        };
        let server = thread::spawn(move || {
            server.introduce();
            answer(server)
        });
        (Connection::start(socket).unwrap(), server)
    }

    /// Runs `send` once the capture of the default output has started.
    fn with_server(
        output: &'static str,
        send: impl FnOnce(&mut Server) + Send + 'static,
    ) -> (Capture, thread::JoinHandle<()>) {
        let (connection, server) = serve(move |mut server| {
            server.name_default("speakers");
            let stream = server.start_stream(output);
            assert_eq!(stream.source_name.as_deref(), Some(c"speakers.monitor"));
            let (number, request) = server.expect();
            assert_eq!(request, Command::Subscribe(SubscriptionMask::SERVER));
            protocol::write_ack_message(server.capture.get_mut(), number).unwrap();
            server.name_default("speakers");
            send(&mut server);
        });
        (Capture::of_default(connection).unwrap(), server)
    }

    /// Reads until the capture ends, and returns why, with the sound before.
    fn read_all(capture: &mut Capture) -> (Vec<f32>, String) {
        let mut samples = Vec::new();
        for _ in 0..20 {
            if let Err(error) = capture.read(&mut samples) {
                return (samples, error.to_string());
            }
        }
        panic!("the capture goes on");
    }

    #[test]
    fn captures_a_pipewire_filter_until_another_output_is_the_default() {
        let (mut capture, server) = with_server("filter", |server| {
            let sound: Vec<_> = [0.5_f32, -0.25].map(f32::to_le_bytes).concat();
            write_memblock(server.capture.get_mut(), RECORDING, &sound, 0).unwrap();
            let changed = Command::SubscribeEvent(SubscriptionEvent {
                event_facility: SubscriptionEventFacility::Server,
                event_type: SubscriptionEventType::Changed,
                index: None,
            });
            // Something else of the server changes first.
            server.say(&changed);
            server.name_default("speakers");
            write_memblock(server.capture.get_mut(), RECORDING, &sound, 0).unwrap();
            server.say(&changed);
            server.name_default("headphones");
            // The capture leaves before the server does.
            assert!(server.capture.fill_buf().unwrap().is_empty());
        });
        assert_eq!(capture.output(), "speakers");
        let (samples, end) = read_all(&mut capture);
        assert_eq!(samples, [0.5, -0.25, 0.5, -0.25]);
        assert_eq!(end, "another output is the default");
        drop(capture);
        server.join().unwrap();
    }

    #[test]
    fn ordinary_capture_leaves_the_speakers_on() {
        let poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(0)).unwrap();
        let (sound, session) = Sound::new();
        sound.set_played(true);
        let mut viewer = Some(sound);
        session
            .serve(&waker, false, |silent, _| {
                assert!(!silent);
                assert_eq!(viewer.take().unwrap().speakers(), Some(true));
                Err("the viewer left".into())
            })
            .unwrap();
        assert!(viewer.is_none());
    }

    #[test]
    fn never_captures_a_microphone() {
        let (connection, server) = serve(|mut server| {
            server.name_default("speakers");
            // Even with the requested name a microphone must stay paused.
            server.offer(&SourceInfo {
                name: c"speakers.monitor".into(),
                ..SourceInfo::default()
            });
            assert!(server.capture.fill_buf().unwrap().is_empty());
        });
        assert!(Capture::of_default(connection).is_err());
        server.join().unwrap();

        let (mut capture, server) = with_server("speakers", |server| {
            server.say(&Command::RecordStreamMoved(RecordStreamMovedParams {
                stream_index: RECORDING,
                device_index: 1,
                device_name: c"microphone".into(),
                device_suspended: false,
                buffer_attr: BufferAttr::default(),
                configured_source_latency: 0,
            }));
        });
        let (samples, end) = read_all(&mut capture);
        assert!(samples.is_empty());
        assert_eq!(end, r#"the sound server moved it to "microphone""#);
        server.join().unwrap();
    }

    #[test]
    fn ends_when_the_output_or_the_server_is_gone() {
        let (mut capture, server) = with_server("speakers", |server| {
            server.say(&Command::RecordStreamKilled(RECORDING));
        });
        for expected in ["the output is gone", "the sound server left"] {
            let (samples, end) = read_all(&mut capture);
            assert!(samples.is_empty());
            assert_eq!(end, expected);
        }
        server.join().unwrap();
    }
}
