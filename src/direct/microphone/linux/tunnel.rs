//! The microphone itself. The sound server makes it, with the module that it
//! has for the microphone of another computer: that module connects to the
//! sound server there and records from it. Here it connects to this service,
//! which speaks just enough of the protocol to be recorded.
//!
//! So the microphone is gone as soon as the connection is, also when the
//! service is killed.
//!
//! PipeWire's module keeps a buffer, and plays a little faster or slower to
//! keep it as full as it is asked to. PulseAudio's hands on what comes when it
//! comes. Neither says how much of the voice it still has, so it gets exactly
//! as much of it as time has passed.

use super::{BLOCK, RATE};
use crate::direct::pulse::{Connection, PATIENCE};
use nix::{
    poll::{PollFd, PollFlags, PollTimeout},
    sys::socket::{getsockopt, sockopt::PeerCredentials},
};
use pulseaudio::protocol::{
    self, AuthReply, ChannelMap, ChannelVolume, Command, CommandReply, CreateRecordStreamReply,
    LoadModuleParams, LookupReply, ProtocolError, PulseError, RecordLatency, RecordStreamParams,
    SampleFormat, SampleSpec, ServerInfo, SetClientNameReply, SourceInfo, SourceOutputInfo,
    SubscriptionEvent, SubscriptionEventFacility, SubscriptionEventType, Volume,
};
use socket2::{Domain, SockAddr, Socket, Type};
use std::{
    error::Error,
    ffi::CString,
    fs,
    io::{self, BufReader, Read as _},
    os::{
        fd::AsFd as _,
        unix::{fs::MetadataExt as _, net::UnixStream},
    },
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};

/// The name of the microphone, which programs show.
const NAME: &str = "jetkvm-desktop";
/// The channel of the messages that carry no sound.
const COMMANDS: u32 = u32::MAX;
/// The number of the only recording there is.
const RECORDING: u32 = 0;
/// The largest request, which is one that describes the program that asks.
const MOST_REQUEST: u32 = 64 * 1024;
/// How many requests are answered before the voice goes on.
const REQUESTS_AT_ONCE: usize = 16;
/// How much of the voice PipeWire keeps, in milliseconds. It takes a block at a
/// time, and one has to be there whenever it does.
const PIPEWIRE_BUFFER: u32 = 30;
/// How many bytes wait at most for a sound server that is stuck: a few blocks
/// of the voice, as it would be late by them afterwards. The system doubles it.
const MOST_UNREAD: usize = 8 * 1024;
const FORMAT: SampleSpec = SampleSpec {
    format: SampleFormat::S16Le,
    channels: 1,
    sample_rate: RATE,
};

/// The connection of the sound server, which records from it.
pub struct Tunnel {
    server: BufReader<UnixStream>,
    version: u16,
    state: State,
    /// How many bytes it has got.
    sent: i64,
    /// How loud the user of this computer wants the microphone.
    volume: Volume,
    muted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// It has not said yet what it is.
    New,
    /// It has not asked for the voice yet.
    Connected,
    /// No program records.
    Paused,
    Recording,
}

impl Tunnel {
    /// Adds the microphone to the sound server, unless it is not `wanted` any
    /// more meanwhile.
    pub fn open(wanted: impl Fn() -> bool) -> Result<Self, Box<dyn Error>> {
        let still_wanted = || wanted().then_some(()).ok_or("the viewer turned it off");
        let mut control = Connection::open()?;
        let ServerInfo { server_name, .. } = control.ask(&Command::GetServerInfo)?;
        let is_pipewire =
            server_name.is_some_and(|name| name.to_string_lossy().contains("PipeWire"));

        let path = socket_path()?;
        let module = load_module(&path, is_pipewire)?;
        still_wanted()?;
        let listener = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        listener.bind(&SockAddr::unix(&path)?)?;
        listener.listen(1)?;
        // An old PipeWire answers this only once it records.
        let invited = control.tell(0, &module);
        let accepted = invited.and_then(|()| accept(&listener));
        fs::remove_file(&path)?;
        let mut tunnel = match accepted {
            Ok(socket) => Self::new(socket)?,
            // The sound server says why it did not come, if it knows.
            Err(error) => return Err(control.answer::<LookupReply>().err().unwrap_or(error)),
        };
        let deadline = Instant::now() + 2 * PATIENCE;
        while matches!(tunnel.state, State::New | State::Connected) {
            still_wanted()?;
            if Instant::now() > deadline {
                return Err("the sound server takes too long".into());
            }
            tunnel.answer()?;
        }
        // The answer is the number of the module.
        let LookupReply(_) = control.answer()?;
        Ok(tunnel)
    }

    fn new(socket: Socket) -> io::Result<Self> {
        socket.set_read_timeout(Some(PATIENCE))?;
        socket.set_write_timeout(Some(PATIENCE))?;
        socket.set_send_buffer_size(MOST_UNREAD)?;
        Ok(Self {
            server: BufReader::new(socket.into()),
            version: protocol::MAX_VERSION,
            state: State::New,
            sent: 0,
            volume: Volume::NORM,
            muted: false,
        })
    }

    /// Whether a program records.
    pub fn is_recording(&self) -> bool {
        self.state == State::Recording
    }

    /// Hands the voice to the programs that record it.
    pub fn write(&mut self, samples: &[i16]) -> Result<(), Box<dyn Error>> {
        let volume = if self.muted {
            0.0
        } else {
            self.volume.to_linear()
        };
        let encoded: Vec<u8> = samples
            .iter()
            .flat_map(|&sample| ((f32::from(sample) * volume) as i16).to_le_bytes())
            .collect();
        protocol::write_memblock(self.server.get_mut(), RECORDING, &encoded, 0)?;
        self.sent += encoded.len() as i64;
        Ok(())
    }

    /// Answers what the sound server has asked, without waiting for more.
    pub fn answer_waiting(&mut self) -> Result<(), Box<dyn Error>> {
        for _ in 0..REQUESTS_AT_ONCE {
            if self.server.buffer().is_empty() && !self.has_request()? {
                break;
            }
            self.answer()?;
        }
        Ok(())
    }

    fn has_request(&self) -> io::Result<bool> {
        let socket = self.server.get_ref().as_fd();
        let mut ready = [PollFd::new(socket, PollFlags::POLLIN)];
        Ok(nix::poll::poll(&mut ready, PollTimeout::ZERO)? > 0)
    }

    /// Waits for the next request, and answers it.
    fn answer(&mut self) -> Result<(), Box<dyn Error>> {
        let header = protocol::read_descriptor(&mut self.server)?;
        if header.channel != COMMANDS || header.length > MOST_REQUEST {
            return Err("the sound server sent something else than a request".into());
        }
        let mut message = vec![0; header.length as usize];
        self.server.read_exact(&mut message)?;
        let (number, request) = Command::read_tag_prefixed(&mut &message[..], self.version)?;
        match (request, self.state) {
            (Command::Auth(theirs), State::New) => {
                let ours = AuthReply {
                    version: protocol::MAX_VERSION,
                    ..AuthReply::default()
                };
                self.reply(number, &ours)?;
                self.version = theirs.version.min(protocol::MAX_VERSION);
                self.state = State::Connected;
            }
            (_, State::New) => return Err("the sound server did not say what it is".into()),
            (Command::CreateRecordStream(wanted), State::Connected) => {
                self.record(number, wanted)?;
            }
            (Command::SetClientName(_), _) => {
                self.reply(number, &SetClientNameReply { client_id: 0 })?;
            }
            (Command::GetServerInfo, _) => self.reply(number, &server())?,
            (Command::GetSourceInfo(_), _) => self.reply(number, &source())?,
            (Command::Subscribe(_), _) => self.acknowledge(number)?,
            (request, State::Paused | State::Recording) => {
                self.serve(number, request)?;
            }
            _ => self.refuse(number)?,
        }
        Ok(())
    }

    /// Starts the recording that the sound server asks for.
    fn record(&mut self, number: u32, wanted: RecordStreamParams) -> Result<(), Box<dyn Error>> {
        if wanted.sample_spec != FORMAT {
            return Err("the sound server wants another format".into());
        }
        let recording = CreateRecordStreamReply {
            channel: RECORDING,
            buffer_attr: wanted.buffer_attr,
            sample_spec: FORMAT,
            channel_map: wanted.channel_map,
            sink_name: wanted.source_name,
            ..CreateRecordStreamReply::default()
        };
        self.reply(number, &recording)?;
        self.pause(wanted.flags.start_corked);
        Ok(())
    }

    /// Answers a request about the recording.
    fn serve(&mut self, number: u32, request: Command) -> Result<(), Box<dyn Error>> {
        match request {
            Command::GetRecordLatency(asked) => self.reply(number, &self.latency(asked.now))?,
            Command::CorkRecordStream(recording) => {
                self.acknowledge(number)?;
                self.pause(recording.cork);
            }
            Command::SetSourceOutputVolume(wanted) => {
                self.acknowledge(number)?;
                if let Some(volume) = wanted.volume.channels().first() {
                    self.set_volume(*volume, self.muted)?;
                }
            }
            Command::SetSourceOutputMute(wanted) => {
                self.acknowledge(number)?;
                self.set_volume(self.volume, wanted.mute)?;
            }
            Command::GetSourceOutputInfo(_) => self.reply(number, &self.recording())?,
            _ => self.refuse(number)?,
        }
        Ok(())
    }

    /// Says that no sound waits here for the sound server, which `asked` then.
    fn latency(&self, asked: SystemTime) -> RecordLatency {
        RecordLatency {
            sink_usec: 0,
            source_usec: 0,
            playing: self.is_recording(),
            local_time: asked,
            remote_time: SystemTime::now(),
            write_offset: self.sent,
            read_offset: self.sent,
        }
    }

    /// The recording that it makes.
    fn recording(&self) -> SourceOutputInfo {
        let mut cvolume = ChannelVolume::empty();
        cvolume.push(self.volume);
        SourceOutputInfo {
            index: RECORDING,
            sample_spec: FORMAT,
            channel_map: ChannelMap::mono(),
            cvolume,
            muted: self.muted,
            has_volume: true,
            volume_writable: true,
            ..SourceOutputInfo::default()
        }
    }

    /// Stops the voice while no program records, and goes on with it.
    fn pause(&mut self, pause: bool) {
        self.state = if pause {
            State::Paused
        } else {
            State::Recording
        };
    }

    /// Makes the microphone as loud as the user of this computer wants it, and
    /// tells the sound server when that changed something. PipeWire shows the
    /// new volume only then. Until it shows that the microphone is muted, it
    /// does nothing when the user turns that off again.
    fn set_volume(&mut self, volume: Volume, muted: bool) -> Result<(), ProtocolError> {
        if (volume, muted) == (self.volume, self.muted) {
            return Ok(());
        }
        (self.volume, self.muted) = (volume, muted);
        let change = Command::SubscribeEvent(SubscriptionEvent {
            event_facility: SubscriptionEventFacility::SourceOutput,
            event_type: SubscriptionEventType::Changed,
            index: Some(RECORDING),
        });
        // An event answers no request, so it has no number.
        protocol::write_command_message(self.server.get_mut(), u32::MAX, &change, self.version)
    }

    fn reply(&mut self, number: u32, answer: &impl CommandReply) -> Result<(), ProtocolError> {
        protocol::write_reply_message(self.server.get_mut(), number, answer, self.version)
    }

    fn acknowledge(&mut self, number: u32) -> Result<(), ProtocolError> {
        protocol::write_ack_message(self.server.get_mut(), number)
    }

    fn refuse(&mut self, number: u32) -> Result<(), ProtocolError> {
        protocol::write_error(self.server.get_mut(), number, &PulseError::NotSupported)
    }
}

/// Waits for the sound server to connect.
fn accept(listener: &Socket) -> Result<Socket, Box<dyn Error>> {
    // This is how long it waits for a connection too.
    listener.set_read_timeout(Some(PATIENCE))?;
    let (socket, _) = listener.accept()?;
    // The sound server of another user gets no voice.
    let myself = fs::metadata("/proc/self")?.uid();
    if getsockopt(&socket, PeerCredentials)?.uid() != myself {
        return Err("another user connected".into());
    }
    Ok(socket)
}

/// Where the sound server connects to: under a name that nobody can guess, in
/// the folder of this user.
fn socket_path() -> Result<PathBuf, Box<dyn Error>> {
    let folder = std::env::var_os("XDG_RUNTIME_DIR").ok_or("the session has no runtime folder")?;
    let name = getrandom::u64()?;
    Ok(Path::new(&folder).join(format!("ipkvm-os-services-microphone-{name:016x}")))
}

/// Has the sound server make the microphone, which it records from the socket
/// at `path`. `node.latency` is for PipeWire: it then works in steps of a block,
/// or a program that asks for longer ones would empty the buffer at once.
fn load_module(path: &Path, is_pipewire: bool) -> Result<Command, Box<dyn Error>> {
    let path = path
        .to_str()
        .ok_or("the runtime folder has a strange name")?;
    let mut arguments = format!(
        "server=unix:{path} source={NAME} source_name={NAME} format=s16le rate={RATE} \
         channels=1 \
         source_properties='device.description={NAME} node.latency={BLOCK}/{RATE}'"
    );
    // An old PulseAudio does not know it.
    if is_pipewire {
        arguments += &format!(" latency_msec={PIPEWIRE_BUFFER}");
    }
    Ok(Command::LoadModule(LoadModuleParams {
        name: c"module-tunnel-source".into(),
        arguments: Some(CString::new(arguments)?),
    }))
}

/// This service, as a sound server.
fn server() -> ServerInfo {
    ServerInfo {
        sample_spec: FORMAT,
        channel_map: ChannelMap::mono(),
        ..ServerInfo::default()
    }
}

/// The microphone that this sound server has.
fn source() -> SourceInfo {
    SourceInfo {
        sample_spec: FORMAT,
        channel_map: ChannelMap::mono(),
        cvolume: ChannelVolume::norm(1),
        base_volume: Volume::NORM,
        ..SourceInfo::default()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use pulseaudio::protocol::{
        stream::StreamFlags, AuthParams, CorkStreamParams, Props, SetStreamMuteParams,
        SetStreamVolumeParams,
    };

    const VERSION: u16 = protocol::MAX_VERSION;

    /// A sound server that records.
    pub struct Recorder {
        socket: BufReader<UnixStream>,
    }

    /// What a sound server asks for as it connects.
    fn recording(sample_spec: SampleSpec, start_corked: bool) -> Command {
        Command::CreateRecordStream(RecordStreamParams {
            sample_spec,
            channel_map: ChannelMap::mono(),
            flags: StreamFlags {
                start_corked,
                ..StreamFlags::default()
            },
            ..RecordStreamParams::default()
        })
    }

    fn corked(cork: bool) -> Command {
        let channel = RECORDING;
        Command::CorkRecordStream(CorkStreamParams { channel, cork })
    }

    fn introduction() -> Command {
        Command::Auth(AuthParams {
            version: VERSION,
            ..AuthParams::default()
        })
    }

    /// A tunnel, and the sound server at its other end, which has said nothing
    /// yet.
    fn connect() -> (Tunnel, Recorder) {
        let (ours, theirs) = Socket::pair(Domain::UNIX, Type::STREAM, None).unwrap();
        // A read of what never comes ends the test.
        ours.set_read_timeout(Some(PATIENCE)).unwrap();
        let socket = BufReader::new(ours.into());
        (Tunnel::new(theirs).unwrap(), Recorder { socket })
    }

    /// The same, while a program records.
    pub fn record() -> (Tunnel, Recorder) {
        let (mut tunnel, mut recorder) = connect();
        let AuthReply { version, .. } = recorder.ask(&mut tunnel, &introduction());
        assert_eq!(version, VERSION);
        let name = Command::SetClientName(Props::new());
        let _: SetClientNameReply = recorder.ask(&mut tunnel, &name);
        assert_eq!(tunnel.state, State::Connected);
        let answer: CreateRecordStreamReply = recorder.ask(&mut tunnel, &recording(FORMAT, false));
        assert_eq!(answer.sample_spec, FORMAT);
        assert!(tunnel.is_recording());
        (tunnel, recorder)
    }

    impl Recorder {
        fn tell(&mut self, request: &Command) {
            protocol::write_command_message(self.socket.get_mut(), 1, request, VERSION).unwrap();
        }

        fn ask<Answer: CommandReply>(&mut self, tunnel: &mut Tunnel, request: &Command) -> Answer {
            self.tell(request);
            tunnel.answer_waiting().unwrap();
            let (_, answer) = protocol::read_reply_message(&mut self.socket, VERSION).unwrap();
            answer
        }

        /// Sends a request that is only acknowledged.
        fn order(&mut self, tunnel: &mut Tunnel, request: &Command) {
            self.tell(request);
            tunnel.answer_waiting().unwrap();
            assert_eq!(protocol::read_ack_message(&mut self.socket).unwrap(), 1);
        }

        /// Pauses the voice or goes on with it, and waits until that is done.
        pub fn pause(&mut self, cork: bool) {
            self.tell(&corked(cork));
            while self.next_block().unwrap().is_some() {}
        }

        /// Waits for the next block of the voice. None if an answer comes first.
        pub fn next_block(&mut self) -> Result<Option<Vec<i16>>, Box<dyn Error>> {
            let header = protocol::read_descriptor(&mut self.socket)?;
            let mut message = vec![0; header.length as usize];
            self.socket.read_exact(&mut message)?;
            if header.channel == COMMANDS {
                return Ok(None);
            }
            let (samples, _) = message.as_chunks();
            Ok(Some(
                samples.iter().copied().map(i16::from_le_bytes).collect(),
            ))
        }

        /// All of the voice that has come.
        pub fn hear(&mut self) -> Vec<i16> {
            self.socket.get_ref().set_nonblocking(true).unwrap();
            let mut heard = Vec::new();
            while let Ok(Some(samples)) = self.next_block() {
                heard.extend(samples);
            }
            self.socket.get_ref().set_nonblocking(false).unwrap();
            heard
        }
    }

    #[test]
    fn programs_start_and_stop_recording() {
        for start_corked in [true, false] {
            let (mut tunnel, mut recorder) = connect();
            let _: AuthReply = recorder.ask(&mut tunnel, &introduction());
            let wanted = recording(FORMAT, start_corked);
            let _: CreateRecordStreamReply = recorder.ask(&mut tunnel, &wanted);
            assert_eq!(tunnel.is_recording(), !start_corked);
            for cork in [true, false] {
                recorder.order(&mut tunnel, &corked(cork));
                assert_eq!(tunnel.is_recording(), !cork);
            }
        }
    }

    /// Little of the voice waits for a sound server that is stuck, and then the
    /// connection ends.
    #[test]
    fn a_stuck_sound_server_gets_nothing_old() {
        let (mut tunnel, mut recorder) = record();
        while tunnel.write(&[1; BLOCK]).is_ok() {}
        assert!((1..10 * BLOCK).contains(&recorder.hear().len()));
    }

    /// PipeWire asks for the volume when it hears of a change, and then shows
    /// what it is told.
    #[test]
    fn the_computer_sets_the_volume() {
        let (mut tunnel, mut recorder) = record();
        let index = RECORDING;
        let half = Volume::from_linear(0.5);
        let volume = |loudness| {
            let mut volume = ChannelVolume::empty();
            volume.push(loudness);
            Command::SetSourceOutputVolume(SetStreamVolumeParams { index, volume })
        };
        let mute = |mute| Command::SetSourceOutputMute(SetStreamMuteParams { index, mute });
        for (request, shown, loudness) in [
            (volume(half), (half, false), 500),
            (mute(true), (half, true), 0),
            (mute(false), (half, false), 500),
            (volume(Volume::NORM), (Volume::NORM, false), 1_000),
        ] {
            recorder.order(&mut tunnel, &request);
            let (_, event) = protocol::read_command_message(&mut recorder.socket, VERSION).unwrap();
            let Command::SubscribeEvent(event) = event else {
                panic!("{event:?} instead of an event");
            };
            assert_eq!(event.index, Some(index));
            let ask = Command::GetSourceOutputInfo(index);
            let info: SourceOutputInfo = recorder.ask(&mut tunnel, &ask);
            assert_eq!((info.cvolume.channels()[0], info.muted), shown);
            // The same once more is no change, so the voice comes next.
            recorder.order(&mut tunnel, &request);
            tunnel.write(&[1_000]).unwrap();
            assert!((recorder.hear()[0] - loudness).abs() <= 1);
        }
    }

    #[test]
    fn ends_with_the_sound_server() {
        let (mut tunnel, recorder) = record();
        assert!(tunnel.answer_waiting().is_ok());
        drop(recorder);
        assert!(tunnel.answer_waiting().is_err());
        assert!(tunnel.write(&[1]).is_err());
    }

    /// What no sound server sends ends the connection.
    #[test]
    fn ends_with_a_strange_request() {
        let stereo = SampleSpec {
            channels: 2,
            ..FORMAT
        };
        let (mut tunnel, mut recorder) = connect();
        recorder.tell(&recording(FORMAT, false));
        assert!(
            tunnel.answer_waiting().is_err(),
            "before it said what it is"
        );

        let (mut tunnel, mut recorder) = connect();
        let _: AuthReply = recorder.ask(&mut tunnel, &introduction());
        recorder.tell(&recording(stereo, false));
        assert!(tunnel.answer_waiting().is_err(), "another format");

        for (channel, length) in [(COMMANDS, MOST_REQUEST + 1), (RECORDING, 4)] {
            let (mut tunnel, mut recorder) = record();
            let header = protocol::Descriptor {
                length,
                channel,
                offset: 0,
                flags: protocol::DescriptorFlags::empty(),
            };
            protocol::write_descriptor(recorder.socket.get_mut(), &header).unwrap();
            assert!(
                tunnel.answer_waiting().is_err(),
                "{length} bytes for {channel}"
            );
        }
    }
}
