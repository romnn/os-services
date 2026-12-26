//! Captures what the default output plays, over the PulseAudio protocol. Both
//! PipeWire and PulseAudio speak it, so this needs no library of either.

use super::{CHANNELS, PACKET_FRAMES, RATE};
use pulseaudio::protocol::{
    self,
    stream::{BufferAttr, StreamFlags},
    AuthParams, AuthReply, ChannelMap, ChannelVolume, Command, CommandReply,
    CreateRecordStreamReply, Prop, Props, RecordStreamParams, SampleFormat, SampleSpec, ServerInfo,
    SetClientNameReply, SubscriptionMask, TagStructReader,
};
use socket2::{Domain, SockAddr, Socket, Type};
use std::{
    borrow::Cow,
    error::Error,
    ffi::CString,
    io::{self, BufRead, BufReader, Read},
    os::unix::net::UnixStream,
    time::Duration,
};

/// How long the sound server has for each answer, and the longest that a read
/// waits for sound.
const PATIENCE: Duration = Duration::from_millis(500);
/// The channel of the messages that carry no sound.
const COMMANDS: u32 = u32::MAX;

/// Numbers for the requests whose answers come between the sound.
const SUBSCRIBE: u32 = 100;
const DEFAULT_OUTPUT: u32 = 101;

/// Whether there is a sound server to capture from.
pub fn is_available() -> bool {
    pulseaudio::socket_path_from_env().is_some()
}

/// A stream of what the default output plays.
pub struct Capture {
    server: BufReader<UnixStream>,
    version: u16,
    /// The name of the output.
    output: CString,
}

impl Capture {
    pub fn open() -> Result<Self, Box<dyn Error>> {
        let path = pulseaudio::socket_path_from_env().ok_or("no sound server runs")?;
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket.connect_timeout(&SockAddr::unix(path)?, PATIENCE)?;
        socket.set_read_timeout(Some(PATIENCE))?;
        socket.set_write_timeout(Some(PATIENCE))?;
        Self::start(socket.into())
    }

    /// Starts the stream on a new connection.
    fn start(socket: UnixStream) -> Result<Self, Box<dyn Error>> {
        let mut capture = Self {
            server: BufReader::new(socket),
            version: protocol::MAX_VERSION,
            output: CString::default(),
        };
        let cookie = pulseaudio::cookie_path_from_env().and_then(|path| std::fs::read(path).ok());
        let auth: AuthReply = capture.ask(&Command::Auth(AuthParams {
            version: protocol::MAX_VERSION,
            supports_shm: false,
            supports_memfd: false,
            cookie: cookie.unwrap_or_default(),
        }))?;
        capture.version = auth.version.min(protocol::MAX_VERSION);
        let mut name = Props::new();
        name.set(Prop::ApplicationName, c"IP-KVM OS Services");
        let _: SetClientNameReply = capture.ask(&Command::SetClientName(name))?;
        let server: ServerInfo = capture.ask(&Command::GetServerInfo)?;
        capture.output = server.default_sink_name.ok_or("there is no output")?;
        let monitor = CString::new([capture.output.as_bytes(), b".monitor"].concat())?;
        let request = Command::CreateRecordStream(stream(monitor.clone()));
        let stream: CreateRecordStreamReply = capture.ask(&request)?;
        // A rule of the sound server can pick another source for this program,
        // which can be a microphone.
        if stream.sink_name != Some(monitor) {
            return Err(format!("the sound server gave {:?} instead", stream.sink_name).into());
        }
        // The answers come between the sound. The second one tells of an
        // output that became the default before the first one counted.
        capture.tell(SUBSCRIBE, &Command::Subscribe(SubscriptionMask::SERVER))?;
        capture.tell(DEFAULT_OUTPUT, &Command::GetServerInfo)?;
        Ok(capture)
    }

    /// The name of the output.
    pub fn output(&self) -> Cow<'_, str> {
        self.output.to_string_lossy()
    }

    /// Waits for the next message of the server, and appends the sound in it
    /// to `samples`. There is none in many of them, and none came if the
    /// server said nothing for a while.
    pub fn read(&mut self, samples: &mut Vec<f32>) -> Result<(), Box<dyn Error>> {
        match self.server.fill_buf() {
            Ok([]) => return Err("the sound server left".into()),
            Ok(_) => {}
            Err(error) if is_timeout(&error) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        let header = protocol::read_descriptor(&mut self.server)?;
        let mut message = vec![0; header.length as usize];
        self.server.read_exact(&mut message)?;
        if header.channel == COMMANDS {
            return self.obey(&message);
        }
        let (encoded, _) = message.as_chunks();
        samples.extend(encoded.iter().copied().map(f32::from_le_bytes));
        Ok(())
    }

    /// Looks after a message that carries no sound. An error when the stream
    /// is over.
    fn obey(&mut self, mut message: &[u8]) -> Result<(), Box<dyn Error>> {
        // One that cannot be read is one that this does not wait for.
        let Ok((number, command)) = Command::read_tag_prefixed(&mut message, self.version) else {
            return Ok(());
        };
        match command {
            Command::Error(error) => Err(format!("the sound server refuses: {error:?}").into()),
            Command::RecordStreamKilled(_) => Err("the output is gone".into()),
            Command::RecordStreamMoved(_) => Err("the stream was moved to another source".into()),
            Command::SubscribeEvent(_) => self.tell(DEFAULT_OUTPUT, &Command::GetServerInfo),
            Command::Reply if number == DEFAULT_OUTPUT => {
                let mut answer = TagStructReader::new(&mut message, self.version);
                let server: ServerInfo = answer.read()?;
                if server.default_sink_name.as_ref() != Some(&self.output) {
                    return Err("another output is the default".into());
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Sends a request, whose answer `obey` gets with this number.
    fn tell(&mut self, number: u32, request: &Command) -> Result<(), Box<dyn Error>> {
        let server = self.server.get_mut();
        Ok(protocol::write_command_message(
            server,
            number,
            request,
            self.version,
        )?)
    }

    /// Sends a request and waits for its answer, before there is any sound.
    fn ask<Answer: CommandReply>(&mut self, request: &Command) -> Result<Answer, Box<dyn Error>> {
        self.tell(0, request)?;
        let (_, answer) = protocol::read_reply_message(&mut self.server, self.version)?;
        Ok(answer)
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
    use pulseaudio::protocol::{
        read_command_message, write_memblock, write_reply_message, RecordStreamMovedParams,
        SubscriptionEvent, SubscriptionEventFacility, SubscriptionEventType,
    };
    use std::{ffi::CStr, thread};

    const VERSION: u16 = protocol::MAX_VERSION;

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
                default_sink_name,
                ..ServerInfo::default()
            };
            self.reply(number, &info);
        }

        /// Answers all that a capture asks for as it starts, with a stream of
        /// this source, and returns the stream that it wants.
        fn accept(&mut self, source: &CStr) -> RecordStreamParams {
            let (number, _) = self.expect();
            let auth = AuthReply {
                version: VERSION,
                ..AuthReply::default()
            };
            self.reply(number, &auth);
            let (number, _) = self.expect();
            self.reply(number, &SetClientNameReply { client_id: 1 });
            self.name_default("speakers");
            let (number, request) = self.expect();
            let Command::CreateRecordStream(stream) = request else {
                panic!("not a stream: {request:?}");
            };
            let answer = CreateRecordStreamReply {
                sink_name: Some(source.into()),
                ..CreateRecordStreamReply::default()
            };
            self.reply(number, &answer);
            if stream.source_name != answer.sink_name {
                return stream;
            }
            let (number, request) = self.expect();
            assert_eq!(request, Command::Subscribe(SubscriptionMask::SERVER));
            protocol::write_ack_message(self.capture.get_mut(), number).unwrap();
            self.name_default("speakers");
            stream
        }
    }

    /// Runs `serve` as the server of a capture that started.
    fn with_server(
        serve: impl FnOnce(&mut Server) + Send + 'static,
    ) -> (Capture, thread::JoinHandle<()>) {
        let (socket, other) = UnixStream::pair().unwrap();
        socket.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut server = Server {
            capture: BufReader::new(other),
        };
        let server = thread::spawn(move || {
            let stream = server.accept(c"speakers.monitor");
            // Never a microphone: neither by name nor after the output is gone.
            assert_eq!(stream.source_name, Some(c"speakers.monitor".into()));
            assert!(stream.flags.no_move);
            serve(&mut server);
        });
        (Capture::start(socket).unwrap(), server)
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
    fn captures_until_another_output_is_the_default() {
        let (mut capture, server) = with_server(|server| {
            let sound: Vec<_> = [0.5_f32, -0.25].map(f32::to_le_bytes).concat();
            write_memblock(server.capture.get_mut(), 0, &sound, 0).unwrap();
            let changed = Command::SubscribeEvent(SubscriptionEvent {
                event_facility: SubscriptionEventFacility::Server,
                event_type: SubscriptionEventType::Changed,
                index: None,
            });
            // Something else of the server changes first.
            server.say(&changed);
            server.name_default("speakers");
            write_memblock(server.capture.get_mut(), 0, &sound, 0).unwrap();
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
    fn never_captures_another_source() {
        let (socket, other) = UnixStream::pair().unwrap();
        let mut server = Server {
            capture: BufReader::new(other),
        };
        let server = thread::spawn(move || server.accept(c"microphone"));
        assert!(Capture::start(socket).is_err());
        server.join().unwrap();

        let (mut capture, server) = with_server(|server| {
            server.say(&Command::RecordStreamMoved(RecordStreamMovedParams {
                stream_index: 0,
                device_index: 1,
                device_name: c"microphone".into(),
                device_suspended: false,
                buffer_attr: BufferAttr::default(),
                configured_source_latency: 0,
            }));
        });
        let (samples, end) = read_all(&mut capture);
        assert!(samples.is_empty());
        assert_eq!(end, "the stream was moved to another source");
        server.join().unwrap();
    }

    #[test]
    fn ends_when_the_output_or_the_server_is_gone() {
        let (mut capture, server) = with_server(|server| {
            server.say(&Command::RecordStreamKilled(0));
        });
        for expected in ["the output is gone", "the sound server left"] {
            let (samples, end) = read_all(&mut capture);
            assert!(samples.is_empty());
            assert_eq!(end, expected);
        }
        server.join().unwrap();
    }
}
