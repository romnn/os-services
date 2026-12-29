//! The microphone itself. The sound server makes it, with the module that it
//! has for the microphone of another computer: that module connects to the
//! sound server there and records from it. Here it connects to this service,
//! which speaks just enough of the protocol to be recorded (`pulse::Module`).
//!
//! PipeWire's module keeps a buffer, and plays a little faster or slower to
//! keep it as full as it is asked to. PulseAudio's hands on what comes when it
//! comes. Neither says how much of the voice it still has, so it gets exactly
//! as much of it as time has passed.

use super::{Voice, BLOCK, RATE};
use crate::direct::pulse::{Call, Connection, Module, PATIENCE};
use pulseaudio::protocol::{
    ChannelMap, ChannelVolume, Command, CreateRecordStreamReply, LookupReply, ProtocolError,
    RecordLatency, RecordStreamParams, SampleFormat, SampleSpec, ServerInfo, SetClientNameReply,
    SourceInfo, SourceOutputInfo, SubscriptionEvent, SubscriptionEventFacility,
    SubscriptionEventType, Volume,
};
use std::{
    error::Error,
    io,
    time::{Instant, SystemTime},
};

/// The name of the microphone, which programs show.
const NAME: &str = "jetkvm-desktop";
/// The number of the only recording there is.
const RECORDING: u32 = 0;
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
    module: Module,
    state: State,
    /// How many bytes it has got.
    sent: i64,
    /// How loud the user of this computer wants the microphone.
    volume: Volume,
    muted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// It has not asked for the voice yet.
    Connected,
    /// No program records.
    Paused,
    Recording,
}

impl Tunnel {
    /// Adds the microphone to the sound server while the viewer still wants it.
    pub fn open(voice: &Voice) -> Result<Self, Box<dyn Error>> {
        let mut control = Connection::open()?;
        let is_pipewire = control.is_pipewire()?;

        voice.still_wanted()?;
        let socket = control.load_module(c"module-tunnel-source", |address| {
            arguments(address, is_pipewire)
        })?;
        let deadline = Instant::now() + 2 * PATIENCE;
        voice.still_wanted()?;
        let mut tunnel = Self::new(Module::start(socket)?)?;
        while tunnel.state == State::Connected {
            voice.still_wanted()?;
            if Instant::now() > deadline {
                return Err("the sound server takes too long".into());
            }
            tunnel.answer()?;
        }
        // The answer is the number of the module.
        let LookupReply(_) = control.answer()?;
        Ok(tunnel)
    }

    fn new(module: Module) -> io::Result<Self> {
        module.set_most_unread(MOST_UNREAD)?;
        Ok(Self {
            module,
            state: State::Connected,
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
        self.module.send(RECORDING, &encoded)?;
        self.sent += encoded.len() as i64;
        Ok(())
    }

    /// Answers what the sound server has asked, without waiting for more.
    pub fn answer_waiting(&mut self) -> Result<(), Box<dyn Error>> {
        for _ in 0..REQUESTS_AT_ONCE {
            if !self.module.has_message()? {
                break;
            }
            self.answer()?;
        }
        Ok(())
    }

    /// Waits for the next request, and answers it.
    fn answer(&mut self) -> Result<(), Box<dyn Error>> {
        let Some(Call { number, command }) = self.module.next()? else {
            return Err("the sound server sent sound instead of a request".into());
        };
        match (command, self.state) {
            (Command::CreateRecordStream(wanted), State::Connected) => {
                self.record(number, wanted)?;
            }
            (Command::SetClientName(_), _) => {
                self.module
                    .reply(number, &SetClientNameReply { client_id: 0 })?;
            }
            (Command::GetServerInfo, _) => self.module.reply(number, &server())?,
            (Command::GetSourceInfo(_), _) => self.module.reply(number, &source())?,
            (Command::Subscribe(_), _) => self.module.acknowledge(number)?,
            (request, State::Paused | State::Recording) => {
                self.serve(number, request)?;
            }
            _ => self.module.refuse(number)?,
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
        self.module.reply(number, &recording)?;
        self.pause(wanted.flags.start_corked);
        Ok(())
    }

    /// Answers a request about the recording.
    fn serve(&mut self, number: u32, request: Command) -> Result<(), Box<dyn Error>> {
        match request {
            Command::GetRecordLatency(asked) => {
                self.module.reply(number, &self.latency(asked.now))?
            }
            Command::CorkRecordStream(recording) => {
                self.module.acknowledge(number)?;
                self.pause(recording.cork);
            }
            Command::SetSourceOutputVolume(wanted) => {
                self.module.acknowledge(number)?;
                if let Some(volume) = wanted.volume.channels().first() {
                    self.set_volume(*volume, self.muted)?;
                }
            }
            Command::SetSourceOutputMute(wanted) => {
                self.module.acknowledge(number)?;
                self.set_volume(self.volume, wanted.mute)?;
            }
            Command::GetSourceOutputInfo(_) => self.module.reply(number, &self.recording())?,
            _ => self.module.refuse(number)?,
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
        self.module.say(&change)
    }
}

/// What the module needs to make the microphone, which it records from the sound
/// server at `address`. `node.latency` is for PipeWire: it then works in steps of a
/// block, or a program that asks for longer ones would empty the buffer at once.
fn arguments(address: &str, is_pipewire: bool) -> String {
    let mut arguments = format!(
        "server={address} source={NAME} source_name={NAME} format=s16le rate={RATE} \
         channels=1 \
         source_properties='device.description={NAME} node.latency={BLOCK}/{RATE}'"
    );
    // An old PulseAudio does not know it.
    if is_pipewire {
        arguments += &format!(" latency_msec={PIPEWIRE_BUFFER}");
    }
    arguments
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
    use crate::direct::pulse::{COMMANDS, MOST_REQUEST};
    use pulseaudio::protocol::{
        self, stream::StreamFlags, AuthParams, AuthReply, CommandReply, CorkStreamParams, Props,
        SetStreamMuteParams, SetStreamVolumeParams,
    };
    use socket2::{Domain, Socket, Type};
    use std::{
        io::{BufReader, Read as _},
        os::unix::net::UnixStream,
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

    /// A tunnel, and the sound server at its other end, which has only said what
    /// it is.
    fn connect() -> (Tunnel, Recorder) {
        let (ours, theirs) = Socket::pair(Domain::UNIX, Type::STREAM, None).unwrap();
        // A read of what never comes ends the test.
        ours.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut recorder = Recorder {
            socket: BufReader::new(ours.into()),
        };
        recorder.tell(&introduction());
        let tunnel = Tunnel::new(Module::start(theirs).unwrap()).unwrap();
        let AuthReply { version, .. } = recorder.answer();
        assert_eq!(version, VERSION);
        (tunnel, recorder)
    }

    /// The same, while a program records.
    pub fn record() -> (Tunnel, Recorder) {
        let (mut tunnel, mut recorder) = connect();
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
            self.answer()
        }

        fn answer<Answer: CommandReply>(&mut self) -> Answer {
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

        /// Queue one tick of pause requests before playback starts. Once the
        /// server has read the replies, the next tick sees the disconnect.
        pub fn pause_for_one_tick(mut self) -> impl FnOnce() {
            for _ in 0..REQUESTS_AT_ONCE {
                self.tell(&corked(true));
            }
            move || {
                for _ in 0..REQUESTS_AT_ONCE {
                    assert!(self.next_block().unwrap().is_none());
                }
            }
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
        let (ours, theirs) = Socket::pair(Domain::UNIX, Type::STREAM, None).unwrap();
        let mut recorder = Recorder {
            socket: BufReader::new(ours.into()),
        };
        recorder.tell(&recording(FORMAT, false));
        assert!(Module::start(theirs).is_err(), "before it said what it is");

        let (mut tunnel, mut recorder) = connect();
        recorder.tell(&recording(stereo, false));
        assert!(tunnel.answer_waiting().is_err(), "another format");

        let (mut tunnel, mut recorder) = record();
        let header = protocol::Descriptor {
            length: MOST_REQUEST + 1,
            channel: COMMANDS,
            offset: 0,
            flags: protocol::DescriptorFlags::empty(),
        };
        protocol::write_descriptor(recorder.socket.get_mut(), &header).unwrap();
        assert!(tunnel.answer_waiting().is_err(), "a request without an end");

        let (mut tunnel, mut recorder) = record();
        protocol::write_memblock(recorder.socket.get_mut(), RECORDING, &[0; 4], 0).unwrap();
        assert!(tunnel.answer_waiting().is_err(), "sound");
    }
}
