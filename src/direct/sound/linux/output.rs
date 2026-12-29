//! An output of our own, which takes the sound away from the speakers. WirePlumber
//! puts it between the programs and the default output, as a smart filter:
//! https://pipewire.pages.freedesktop.org/wireplumber/policies/smart_filters.html
//! Nothing comes out of this one, and the capture hears what goes in.
//!
//! PipeWire makes it, with the module that it has for the output of another
//! computer (`pulse::Module`). So it goes with this service, however that ends, and
//! WirePlumber reconnects programs that allow it to the default output. A program
//! that forbids reconnection may have to start playback again. Programs pinned to
//! an output bypass the filter. The user's choice of output stays in effect.
//!
//! To make ours the default output instead would reach older systems too, but not
//! give the user's own choice back on all of them, and that one could be the only
//! one that somebody hears (ADR 50 of jetkvm-desktop).

use super::super::{CHANNELS, RATE};
use crate::direct::pulse::{Call, Connection, Module, PATIENCE};
use pulseaudio::protocol::{
    stream::StreamFlags, ChannelMap, ClientInfo, Command, CreatePlaybackStreamReply, LookupReply,
    PlaybackLatency, PlaybackStreamParams, Prop, Request, SampleFormat, SampleSpec, ServerInfo,
    SetClientNameReply, SinkInfo,
};
use std::{
    error::Error,
    ffi::{CStr, CString},
    thread,
    time::{Duration, Instant, SystemTime},
};

/// The number of the only playback there is.
const PLAYBACK: u32 = 0;
/// The bytes of a millisecond, in samples of 16 bits. What the capture hears has more.
const BYTES_PER_MS: u32 = RATE / 1_000 * CHANNELS as u32 * 2;
/// The most sound to ask for at once, in milliseconds.
const MOST_MS: u32 = 100;
/// How many messages of PipeWire are answered at once at most.
const MESSAGES_AT_ONCE: usize = 16;
/// How often to look whether programs play into it.
const LOOK: Duration = Duration::from_millis(10);

/// The connection of PipeWire, which plays into it.
pub struct Output {
    module: Module,
    state: State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// PipeWire has not asked to play yet.
    Connected,
    /// Nothing plays.
    Paused,
    /// It plays, and was asked for all its sound until then.
    Playing(Instant),
}

impl Output {
    /// Each tunnel has its own name and link group. The previous viewer's output
    /// can still be there while PipeWire processes the disconnection.
    pub fn open(
        control: &mut Connection,
        deadline: &Deadline<'_>,
    ) -> Result<(Self, CString), Box<dyn Error>> {
        deadline.check()?;
        let name = format!("jetkvm-desktop-sound-{:016x}", getrandom::u64()?);
        let socket =
            control.load_module(c"module-tunnel-sink", |address| arguments(address, &name))?;
        deadline.check()?;
        let mut output = Self::new(Module::start(socket)?);
        while output.state == State::Connected {
            deadline.check()?;
            output.answer()?;
        }
        deadline.check()?;
        let LookupReply(_) = control.answer()?;
        Ok((output, CString::new(name)?))
    }

    /// The route also tells us when PipeWire knows the new output by name,
    /// so the recording can ask for its monitor.
    pub fn lead_programs(
        &mut self,
        program: &mut Program,
        name: &CStr,
        deadline: &Deadline<'_>,
    ) -> Result<(), Box<dyn Error>> {
        while program.output.as_deref() != Some(name) {
            deadline.check()?;
            self.answer_waiting()?;
            thread::sleep(LOOK);
            program.follow()?;
        }
        Ok(())
    }

    fn new(module: Module) -> Self {
        Self {
            module,
            state: State::Connected,
        }
    }

    /// Takes the sound that was played since the last time, and drops it. PipeWire
    /// keeps what nobody asks for, and complains about it after some seconds.
    pub fn swallow(&mut self) -> Result<(), Box<dyn Error>> {
        self.answer_waiting()?;
        if let State::Playing(until) = &mut self.state {
            let elapsed = until.elapsed().as_millis() as u32;
            *until += Duration::from_millis(elapsed.into());
            if elapsed > 0 {
                self.module.say(&Command::Request(Request {
                    channel: PLAYBACK,
                    length: elapsed.min(MOST_MS) * BYTES_PER_MS,
                }))?;
            }
        }
        Ok(())
    }

    fn answer_waiting(&mut self) -> Result<(), Box<dyn Error>> {
        for _ in 0..MESSAGES_AT_ONCE {
            if !self.module.has_message()? {
                break;
            }
            self.answer()?;
        }
        Ok(())
    }

    /// Waits for the next message, and answers it if it is a request.
    fn answer(&mut self) -> Result<(), Box<dyn Error>> {
        let Some(Call { number, command }) = self.module.next()? else {
            return Ok(());
        };
        match command {
            Command::SetClientName(_) => {
                self.module
                    .reply(number, &SetClientNameReply { client_id: 0 })?;
            }
            Command::CreatePlaybackStream(wanted) => {
                self.pause(wanted.flags.start_corked);
                self.module.reply(number, &playback(wanted))?;
            }
            Command::CorkPlaybackStream(playback) => {
                self.pause(playback.cork);
                self.module.acknowledge(number)?;
            }
            Command::GetPlaybackLatency(asked) => {
                self.module.reply(number, &no_latency(asked.now))?;
            }
            Command::Subscribe(_) | Command::FlushPlaybackStream(_) => {
                self.module.acknowledge(number)?;
            }
            // How loud it is changes nothing for the capture.
            _ => self.module.refuse(number)?,
        }
        Ok(())
    }

    fn pause(&mut self, pause: bool) {
        self.state = if pause {
            State::Paused
        } else {
            State::Playing(Instant::now())
        };
    }
}

/// What the module needs to make the output, which plays on the sound server at
/// `address`. `node.latency` has PipeWire work in steps of 10 ms, as the capture
/// asks for them.
fn arguments(address: &str, name: &str) -> String {
    format!(
        "server={address} sink_name={name} format=s16le rate={RATE} channels={CHANNELS} \
         sink_properties='device.description=jetkvm-desktop filter.smart=true \
         node.link-group={name} node.latency={}/{RATE}'",
        RATE / 100
    )
}

/// WirePlumber supports smart filters from 0.5 on. Older versions can omit
/// the version altogether.
fn has_filters(control: &mut Connection) -> Result<bool, Box<dyn Error>> {
    let clients: Vec<ClientInfo> = control.ask(&Command::GetClientInfoList)?;
    Ok(clients.iter().any(|client| {
        client.name.as_c_str() == c"WirePlumber"
            && client
                .props
                .get(Prop::ApplicationVersion)
                .is_some_and(supports_filters)
    }))
}

fn supports_filters(version: &[u8]) -> bool {
    let Ok(version) = std::str::from_utf8(version) else {
        return false;
    };
    let mut parts = version.trim_end_matches('\0').split('.');
    let mut number = || parts.next()?.parse::<u32>().ok();
    matches!((number(), number()), (Some(major), Some(minor)) if (major, minor) >= (0, 5))
}

fn check_route(
    playing: Option<&CStr>,
    default: Option<&CStr>,
    sinks: &[SinkInfo],
) -> Result<(), &'static str> {
    let default = default.ok_or("there is no default output")?;
    if playing != Some(default) || !sinks.iter().any(|sink| sink.name.as_c_str() == default) {
        return Err("programs do not play directly on the default output");
    }
    Ok(())
}

/// A corked stream follows the default route without playing anything. Keep it
/// open so that a later change of route also ends the capture.
pub struct Program {
    connection: Connection,
    /// What the sound server calls the output that it plays on.
    pub output: Option<CString>,
}

impl Program {
    /// Check where programs play before loading the module. A filter may
    /// apply only to another output, or WirePlumber may have disabled it.
    pub fn on_default(control: &mut Connection) -> Result<Self, Box<dyn Error>> {
        if !control.is_pipewire()? || !has_filters(control)? {
            return Err("only PipeWire with WirePlumber 0.5 or newer can silence them".into());
        }
        let program = Self::start(Connection::open()?)?;
        let server: ServerInfo = control.ask(&Command::GetServerInfo)?;
        let sinks: Vec<SinkInfo> = control.ask(&Command::GetSinkInfoList)?;
        check_route(
            program.output.as_deref(),
            server.default_sink_name.as_deref(),
            &sinks,
        )?;
        Ok(program)
    }

    pub fn start(mut connection: Connection) -> Result<Self, Box<dyn Error>> {
        let playback: CreatePlaybackStreamReply =
            connection.ask(&Command::CreatePlaybackStream(PlaybackStreamParams {
                sample_spec: SampleSpec {
                    format: SampleFormat::S16Le,
                    channels: CHANNELS as u8,
                    sample_rate: RATE,
                },
                channel_map: ChannelMap::stereo(),
                flags: StreamFlags {
                    start_corked: true,
                    ..StreamFlags::default()
                },
                ..PlaybackStreamParams::default()
            }))?;
        Ok(Self {
            connection,
            output: playback.sink_name,
        })
    }

    /// Takes in where it was led since the last time.
    pub fn follow(&mut self) -> Result<(), Box<dyn Error>> {
        for _ in 0..MESSAGES_AT_ONCE {
            if !self.connection.has_message()? {
                break;
            }
            let (_, message) = self.connection.next()?;
            match Command::read_tag_prefixed(&mut &message[..], self.connection.version) {
                Ok((_, Command::PlaybackStreamMoved(to))) => self.output = Some(to.device_name),
                Ok((_, Command::PlaybackStreamKilled(_) | Command::Error(_))) => {
                    return Err("the stream following the default output ended".into())
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// How long the sound server has until the output works, while somebody wants it.
pub struct Deadline<'a> {
    at: Instant,
    wanted: &'a dyn Fn() -> bool,
}

impl<'a> Deadline<'a> {
    pub fn new(wanted: &'a dyn Fn() -> bool) -> Self {
        let at = Instant::now() + 2 * PATIENCE;
        Self { at, wanted }
    }

    pub fn check(&self) -> Result<(), &'static str> {
        if !(self.wanted)() {
            Err("nobody wants it any more")
        } else if Instant::now() > self.at {
            Err("the sound server does not lead the programs to the silent output")
        } else {
            Ok(())
        }
    }
}

/// The playback that PipeWire asks for, as it asks for it.
fn playback(wanted: PlaybackStreamParams) -> CreatePlaybackStreamReply {
    CreatePlaybackStreamReply {
        channel: PLAYBACK,
        buffer_attr: wanted.buffer_attr,
        sample_spec: wanted.sample_spec,
        channel_map: wanted.channel_map,
        // It takes an answer without a name for a broken one.
        sink_name: Some(c"jetkvm-desktop-sound".into()),
        ..CreatePlaybackStreamReply::default()
    }
}

/// Says that no sound waits here to be played, to PipeWire, which `asked` then.
fn no_latency(asked: SystemTime) -> PlaybackLatency {
    PlaybackLatency {
        sink_usec: 0,
        source_usec: 0,
        playing: true,
        local_time: asked,
        remote_time: SystemTime::now(),
        write_offset: 0,
        read_offset: 0,
        underrun_for: 0,
        playing_for: 0,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use pulseaudio::protocol::{
        self, AuthParams, AuthReply, CommandReply, CorkStreamParams, LatencyParams,
    };
    use socket2::{Domain, Socket, Type};
    use std::{io::BufReader, net::Shutdown, os::unix::net::UnixStream};

    const VERSION: u16 = protocol::MAX_VERSION;

    #[test]
    fn only_a_wireplumber_with_smart_filters() {
        for version in ["", "unknown", "0.4.17", "0.4.99"] {
            assert!(!supports_filters(version.as_bytes()));
        }
        for version in ["0.5.0\0", "0.10.1", "1.0.0"] {
            assert!(supports_filters(version.as_bytes()));
        }
    }

    #[test]
    fn only_the_route_to_the_default_output_counts() {
        let headphones = SinkInfo {
            name: c"headphones".into(),
            ..SinkInfo::default()
        };
        let mut filter = SinkInfo {
            name: c"hdmi-filter".into(),
            ..SinkInfo::default()
        };
        filter.props.set_bytes(c"filter.smart", b"true\0");
        let mut sinks = [headphones, filter];
        let default = Some(c"headphones");
        assert_eq!(check_route(default, default, &sinks), Ok(()));
        assert!(check_route(Some(c"hdmi-filter"), default, &sinks).is_err());
        assert!(check_route(None, default, &sinks).is_err());
        assert!(check_route(default, default, &sinks[1..]).is_err());

        // Even a filter on the default output can be disabled by policy.
        sinks[0].props.set_bytes(c"filter.smart", b"true\0");
        assert_eq!(check_route(default, default, &sinks), Ok(()));
    }

    /// PipeWire's end.
    pub struct Player {
        socket: BufReader<UnixStream>,
    }

    /// The output, while PipeWire plays into it.
    pub fn play() -> (Output, Player) {
        let (ours, theirs) = Socket::pair(Domain::UNIX, Type::STREAM, None).unwrap();
        // A read of what never comes ends the test.
        ours.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut player = Player {
            socket: BufReader::new(ours.into()),
        };
        player.tell(&Command::Auth(AuthParams {
            version: VERSION,
            ..AuthParams::default()
        }));
        let mut output = Output::new(Module::start(theirs).unwrap());
        let AuthReply { version, .. } = player.answer();
        assert_eq!(version, VERSION);
        let request = Command::CreatePlaybackStream(PlaybackStreamParams {
            flags: StreamFlags {
                start_corked: true,
                ..StreamFlags::default()
            },
            ..PlaybackStreamParams::default()
        });
        let playback: CreatePlaybackStreamReply = player.ask(&mut output, &request);
        // PipeWire leaves if this is missing.
        assert!(playback.sink_name.is_some());
        assert_eq!(output.state, State::Paused);
        player.pause(&mut output, false);
        (output, player)
    }

    impl Player {
        /// PipeWire removes the output when this socket closes.
        pub fn expect_end(&mut self) {
            std::io::copy(&mut self.socket, &mut std::io::sink()).unwrap();
        }

        fn tell(&mut self, request: &Command) {
            protocol::write_command_message(self.socket.get_mut(), 1, request, VERSION).unwrap();
        }

        fn answer<Answer: CommandReply>(&mut self) -> Answer {
            let (_, answer) = protocol::read_reply_message(&mut self.socket, VERSION).unwrap();
            answer
        }

        fn ask<Answer: CommandReply>(&mut self, output: &mut Output, request: &Command) -> Answer {
            self.tell(request);
            output.answer_waiting().unwrap();
            self.answer()
        }

        fn pause(&mut self, output: &mut Output, cork: bool) {
            let channel = PLAYBACK;
            self.tell(&Command::CorkPlaybackStream(CorkStreamParams {
                channel,
                cork,
            }));
            output.answer_waiting().unwrap();
            assert_eq!(protocol::read_ack_message(&mut self.socket).unwrap(), 1);
        }

        /// Ends the connection. A child that another test starts right now has a copy of
        /// the socket for a moment, so dropping it would not always end it.
        pub fn leave(self) {
            self.socket.get_ref().shutdown(Shutdown::Both).unwrap();
        }

        /// How many bytes it is asked for.
        fn wanted(&mut self) -> u32 {
            let (_, wanted) = protocol::read_command_message(&mut self.socket, VERSION).unwrap();
            let Command::Request(Request { length, .. }) = wanted else {
                panic!("{wanted:?} asks for no sound");
            };
            length
        }
    }

    /// It takes as much sound as time has passed, or PipeWire would keep the rest. After
    /// a while in which nobody asked, only the newest of it counts.
    #[test]
    fn swallows_the_sound_as_it_plays() {
        let (mut output, mut player) = play();
        let since = |ms| State::Playing(Instant::now() - Duration::from_millis(ms));
        for (passed, wanted) in [(20, 20), (60_000, MOST_MS)] {
            output.state = since(passed);
            output.swallow().unwrap();
            let sound = player.wanted();
            assert!((wanted..=MOST_MS).contains(&(sound / BYTES_PER_MS)));
            let sound = vec![0; sound as usize];
            protocol::write_memblock(player.socket.get_mut(), PLAYBACK, &sound, 0).unwrap();
        }

        // Nothing plays, so nothing is asked for: the answer to this comes first.
        player.pause(&mut output, true);
        output.swallow().unwrap();
        let request = Command::GetPlaybackLatency(LatencyParams {
            channel: PLAYBACK,
            now: SystemTime::now(),
        });
        let PlaybackLatency { sink_usec, .. } = player.ask(&mut output, &request);
        assert_eq!(sink_usec, 0);
    }

    #[test]
    fn ends_with_the_sound_server() {
        let (mut output, player) = play();
        output.swallow().unwrap();
        player.leave();
        assert!(output.swallow().is_err());
    }
}
