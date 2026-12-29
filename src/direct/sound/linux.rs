//! Captures what the default output plays, from the sound server, or what goes there
//! through an output of our own (`output`), while the speakers have to be silent.

mod output;

use super::{encoder::PACKET_FRAMES, CHANNELS, RATE};
pub use crate::direct::pulse::is_available;
use crate::direct::pulse::{Connection, COMMANDS};
use output::{Deadline, Output, Program};
use pulseaudio::protocol::{
    stream::{BufferAttr, StreamFlags},
    ChannelMap, ChannelVolume, Command, CreateRecordStreamReply, RecordStreamParams, SampleFormat,
    SampleSpec, ServerInfo, SubscriptionMask, TagStructReader,
};
use std::{
    borrow::Cow,
    error::Error,
    ffi::CString,
    io::{self, BufRead},
};

/// Numbers for the requests whose answers come between the sound.
const SUBSCRIBE: u32 = 100;
const DEFAULT_OUTPUT: u32 = 101;

/// A stream of what an output plays.
pub struct Capture {
    connection: Connection,
    /// The name of the output.
    output: CString,
    /// The temporary output and a stream that follows the default route.
    silence: Option<(Output, Program)>,
}

impl Capture {
    /// The output lives only as long as both its recording and the default
    /// route through it work.
    pub fn open(silent: bool, wanted: &dyn Fn() -> bool) -> Result<Self, Box<dyn Error>> {
        let mut connection = Connection::open()?;
        if !silent {
            return Self::of_default(connection);
        }
        let deadline = Deadline::new(wanted);
        let mut program = Program::on_default(&mut connection)?;
        let (mut own, name) = Output::open(&mut connection, &deadline)?;
        own.lead_programs(&mut program, &name, &deadline)?;
        deadline.check()?;
        let mut capture = Self::record(connection, name)?;
        capture.silence = Some((own, program));
        Ok(capture)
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
        let request = Command::CreateRecordStream(stream(monitor.clone()));
        let stream: CreateRecordStreamReply = connection.ask(&request)?;
        // A rule of the sound server can pick another source for this program,
        // which can be a microphone.
        if stream.sink_name != Some(monitor) {
            return Err(format!("the sound server gave {:?} instead", stream.sink_name).into());
        }
        Ok(Self {
            connection,
            output,
            silence: None,
        })
    }

    /// The name of the output.
    pub fn output(&self) -> Cow<'_, str> {
        self.output.to_string_lossy()
    }

    /// Waits for the next message of the server, and appends the sound in it
    /// to `samples`. There is none in many of them. False when no message came
    /// for a while, as from an output that is suspended or only starts.
    pub fn read(&mut self, samples: &mut Vec<f32>) -> Result<bool, Box<dyn Error>> {
        if let Some((own, program)) = &mut self.silence {
            own.swallow()?;
            program.follow()?;
            if program.output.as_ref() != Some(&self.output) {
                return Err("the programs play on another output now".into());
            }
        }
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
        CreatePlaybackStreamReply, PlaybackStreamMovedParams, RecordStreamMovedParams,
        SetClientNameReply, SubscriptionEvent, SubscriptionEventFacility, SubscriptionEventType,
    };
    use std::{ffi::CStr, io::BufReader, os::unix::net::UnixStream, thread};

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

        fn move_to(&mut self, output: &CStr) {
            self.say(&Command::PlaybackStreamMoved(PlaybackStreamMovedParams {
                stream_index: 0,
                device_index: 1,
                device_name: output.into(),
                device_suspended: false,
                buffer_attr: BufferAttr::default(),
                configured_sink_latency: 0,
            }));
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
            self.introduce();
            self.name_default("speakers");
            let stream = self.start_stream(source);
            if stream.source_name.as_deref() != Some(source) {
                return stream;
            }
            let (number, request) = self.expect();
            assert_eq!(request, Command::Subscribe(SubscriptionMask::SERVER));
            protocol::write_ack_message(self.capture.get_mut(), number).unwrap();
            self.name_default("speakers");
            stream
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

        /// Answers the request for a stream with one of this source, and returns the
        /// stream that the capture wants.
        fn start_stream(&mut self, source: &CStr) -> RecordStreamParams {
            let (number, request) = self.expect();
            let Command::CreateRecordStream(stream) = request else {
                panic!("not a stream: {request:?}");
            };
            let answer = CreateRecordStreamReply {
                sink_name: Some(source.into()),
                ..CreateRecordStreamReply::default()
            };
            self.reply(number, &answer);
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
        let connection = Connection::start(socket).unwrap();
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

    /// A capture of our own output, with PipeWire's end of it and the server's ends of
    /// the stream and of the program that shows where the others play.
    fn silent() -> (Capture, output::tests::Player, Server, Server) {
        let (mut own, player) = output::tests::play();
        let serve = |answer: fn(&mut Server)| {
            let (socket, other) = UnixStream::pair().unwrap();
            socket.set_read_timeout(Some(PATIENCE)).unwrap();
            let mut server = Server {
                capture: BufReader::new(other),
            };
            let server = thread::spawn(move || {
                server.introduce();
                answer(&mut server);
                server
            });
            (Connection::start(socket).unwrap(), server)
        };
        let (connection, programs) = serve(|server| {
            let (number, request) = server.expect();
            let Command::CreatePlaybackStream(stream) = request else {
                panic!("expected a playback stream");
            };
            assert!(stream.flags.start_corked);
            assert!(stream.sink_name.is_none());
            let answer = CreatePlaybackStreamReply {
                sink_name: Some(c"speakers".into()),
                ..CreatePlaybackStreamReply::default()
            };
            server.reply(number, &answer);
            server.move_to(c"ours");
        });
        let mut program = Program::start(connection).unwrap();
        own.lead_programs(&mut program, c"ours", &Deadline::new(&|| true))
            .unwrap();
        let (connection, stream) = serve(|server| {
            let stream = server.start_stream(c"ours.monitor");
            assert_eq!(stream.source_name.as_deref(), Some(c"ours.monitor"));
            assert!(stream.flags.no_move);
        });
        let mut capture = Capture::record(connection, c"ours".into()).unwrap();
        capture.silence = Some((own, program));
        let (stream, programs) = (stream.join().unwrap(), programs.join().unwrap());
        (capture, player, stream, programs)
    }

    /// The speakers are silent only as long as all that takes the sound to the viewer
    /// is there.
    #[test]
    fn silence_ends_with_any_part_of_it() {
        let end = |capture: &mut Capture| read_all(capture).1;

        let (mut capture, _player, mut stream, _programs) = silent();
        let sound: Vec<_> = [0.5_f32, -0.25].map(f32::to_le_bytes).concat();
        write_memblock(stream.capture.get_mut(), 0, &sound, 0).unwrap();
        let mut samples = Vec::new();
        assert!(capture.read(&mut samples).unwrap());
        assert_eq!(samples, [0.5, -0.25]);
        drop(stream);
        assert_eq!(end(&mut capture), "the sound server left");

        let (mut capture, player, _stream, _programs) = silent();
        drop(player);
        assert!(capture.read(&mut samples).is_err());

        let (mut capture, _player, _stream, mut programs) = silent();
        programs.move_to(c"headphones");
        assert_eq!(end(&mut capture), "the programs play on another output now");
    }

    /// Stopping playback releases the tunnel. A stalled recording releases
    /// it too, and only then must the speakers stay on when playback resumes.
    #[test]
    fn releases_the_output_before_reopening() {
        let poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(0)).unwrap();
        for stalled in [false, true] {
            let (sound, session) = Sound::new();
            sound.set_played(true);
            let mut viewer = Some(sound);
            let (capture, mut player, _stream, _program) = silent();
            let mut first = Some(capture);
            session
                .serve(&waker, false, |silent, wanted| {
                    let sound = viewer.as_ref().unwrap();
                    if let Some(capture) = first.take() {
                        assert!(silent);
                        if !stalled {
                            sound.set_played(false);
                            assert!(!wanted());
                        }
                        return Ok(capture);
                    }
                    player.expect_end();
                    assert!(!silent);
                    sound.set_played(false);
                    assert!(wanted());
                    sound.set_played(true);
                    assert_eq!(wanted(), stalled);
                    viewer.take();
                    assert!(!wanted());
                    Err("the viewer left".into())
                })
                .unwrap();
            assert!(viewer.is_none());
        }
    }

    #[test]
    fn the_speakers_stay_on_after_a_refusal_or_by_choice() {
        let poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(0)).unwrap();
        for keep_on in [false, true] {
            let (sound, session) = Sound::new();
            sound.set_played(true);
            let mut viewer = Some(sound);
            let mut tried = false;
            session
                .serve(&waker, keep_on, |silent, _| {
                    if silent {
                        assert!(!tried);
                        tried = true;
                    } else {
                        viewer.take();
                    }
                    Err("the server refused".into())
                })
                .unwrap();
            assert_eq!(tried, !keep_on);
        }
    }

    /// The packet waiting on the original stream still reaches the viewer
    /// after the server refuses to silence the speakers.
    #[test]
    fn keeps_recording_through_a_refusal() {
        let poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(0)).unwrap();
        let (sound, session) = Sound::new();
        let mut viewer = Some(sound);
        let (capture, server) = with_server(|server| {
            let packet = vec![0; PACKET_FRAMES * CHANNELS * size_of::<f32>()];
            write_memblock(server.capture.get_mut(), 0, &packet, 0).unwrap();
        });
        let mut first = Some(capture);
        let mut refused = false;
        session
            .serve(&waker, false, |silent, _| {
                if let Some(capture) = first.take() {
                    assert!(!silent);
                    viewer.as_ref().unwrap().set_played(true);
                    return Ok(capture);
                }
                if silent {
                    assert!(!refused);
                    refused = true;
                    return Err("another filter plays first".into());
                }
                // Only the end of the original stream calls for a new one.
                assert!(refused);
                assert!(viewer.take().unwrap().next().is_some());
                Err("the viewer left".into())
            })
            .unwrap();
        server.join().unwrap();
    }

    #[test]
    fn never_captures_another_source() {
        let (socket, other) = UnixStream::pair().unwrap();
        let mut server = Server {
            capture: BufReader::new(other),
        };
        let server = thread::spawn(move || server.accept(c"microphone"));
        let connection = Connection::start(socket).unwrap();
        assert!(Capture::of_default(connection).is_err());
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
        assert_eq!(end, "the sound server moved it to \"microphone\"");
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
