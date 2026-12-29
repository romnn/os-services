//! Both PulseAudio and PipeWire speak the PulseAudio protocol. It captures the
//! default output and checks which sound server runs.

use pulseaudio::protocol::{
    self, AuthParams, AuthReply, Command, CommandReply, Prop, Props, SetClientNameReply,
};
use socket2::{Domain, SockAddr, Socket, Type};
use std::{
    error::Error,
    io::{BufReader, Read as _},
    os::unix::net::UnixStream,
    time::Duration,
};

/// How long the sound server has for each answer, and the longest that a read
/// waits.
pub const PATIENCE: Duration = Duration::from_millis(500);

/// The channel of the messages that carry no sound.
pub const COMMANDS: u32 = u32::MAX;

/// Whether there is a sound server.
pub fn is_available() -> bool {
    pulseaudio::socket_path_from_env().is_some()
}

pub struct Connection {
    pub server: BufReader<UnixStream>,
    pub version: u16,
}

impl Connection {
    pub fn open() -> Result<Self, Box<dyn Error>> {
        let path = pulseaudio::socket_path_from_env().ok_or("no sound server runs")?;
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket.connect_timeout(&SockAddr::unix(path)?, PATIENCE)?;
        socket.set_read_timeout(Some(PATIENCE))?;
        socket.set_write_timeout(Some(PATIENCE))?;
        Self::start(socket.into())
    }

    /// Introduces the service on a new connection.
    pub fn start(socket: UnixStream) -> Result<Self, Box<dyn Error>> {
        let mut connection = Self {
            server: BufReader::new(socket),
            version: protocol::MAX_VERSION,
        };
        let cookie = pulseaudio::cookie_path_from_env().and_then(|path| std::fs::read(path).ok());
        let auth: AuthReply = connection.ask(&Command::Auth(AuthParams {
            version: protocol::MAX_VERSION,
            supports_shm: false,
            supports_memfd: false,
            cookie: cookie.unwrap_or_default(),
        }))?;
        connection.version = auth.version.min(protocol::MAX_VERSION);
        let mut name = Props::new();
        name.set(Prop::ApplicationName, c"IP-KVM OS Services");
        let _: SetClientNameReply = connection.ask(&Command::SetClientName(name))?;
        Ok(connection)
    }

    /// Sends a request, whose answer comes with this number.
    pub fn tell(&mut self, number: u32, request: &Command) -> Result<(), Box<dyn Error>> {
        let server = self.server.get_mut();
        Ok(protocol::write_command_message(
            server,
            number,
            request,
            self.version,
        )?)
    }

    /// Sends a request and waits for its answer, while nothing else comes.
    pub fn ask<Answer: CommandReply>(
        &mut self,
        request: &Command,
    ) -> Result<Answer, Box<dyn Error>> {
        self.tell(0, request)?;
        self.answer()
    }

    /// Waits for the answer to a request, while nothing else comes.
    pub fn answer<Answer: CommandReply>(&mut self) -> Result<Answer, Box<dyn Error>> {
        let (_, answer) = protocol::read_reply_message(&mut self.server, self.version)?;
        Ok(answer)
    }

    /// Waits for the next message, and returns the channel that it came on with it.
    pub fn next(&mut self) -> Result<(u32, Vec<u8>), Box<dyn Error>> {
        let header = protocol::read_descriptor(&mut self.server)?;
        let mut message = vec![0; header.length as usize];
        self.server.read_exact(&mut message)?;
        Ok((header.channel, message))
    }
}
