//! The connection to the sound server of a Linux desktop, over the PulseAudio
//! protocol. Both PipeWire and PulseAudio speak it, so this needs no library
//! of either.
//!
//! The sound server also connects the other way (`Module`): it has modules that
//! play on another computer and record from it, and this service takes the place
//! of that computer. What such a module adds is gone as soon as its connection is,
//! also when the service is killed.

use nix::{
    poll::{PollFd, PollFlags, PollTimeout},
    sys::socket::{getsockopt, sockopt::PeerCredentials},
};
use pulseaudio::protocol::{
    self, AuthParams, AuthReply, Command, CommandReply, LoadModuleParams, LookupReply, Prop, Props,
    ProtocolError, PulseError, SetClientNameReply,
};
use socket2::{Domain, SockAddr, Socket, Type};
use std::{
    error::Error,
    ffi::{CStr, CString},
    fs,
    io::{self, BufReader, Read as _},
    net::Shutdown,
    os::{
        fd::AsFd as _,
        unix::{fs::MetadataExt as _, net::UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};

/// How long the sound server has for each answer, and the longest that a read
/// waits.
pub const PATIENCE: Duration = Duration::from_millis(500);

/// The channel of the messages that carry no sound.
pub const COMMANDS: u32 = u32::MAX;
/// The largest request, which is one that describes the program that asks.
pub const MOST_REQUEST: u32 = 64 * 1024;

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

    /// Whether something came that nobody has read yet.
    pub fn has_message(&self) -> io::Result<bool> {
        has_message(&self.server)
    }

    /// PipeWire also speaks the protocol of PulseAudio.
    pub fn is_pipewire(&mut self) -> Result<bool, Box<dyn Error>> {
        let server: protocol::ServerInfo = self.ask(&Command::GetServerInfo)?;
        Ok(server
            .server_name
            .is_some_and(|name| name.to_string_lossy().contains("PipeWire")))
    }

    /// Has the sound server load the module `name`, which connects to this service.
    /// `arguments` makes its arguments from the address that it connects to. The
    /// answer to this is a `LookupReply`. An old PipeWire answers only once the
    /// module plays or records.
    pub fn load_module(
        &mut self,
        name: &CStr,
        arguments: impl FnOnce(&str) -> String,
    ) -> Result<Socket, Box<dyn Error>> {
        let path = socket_path()?;
        let address = path
            .to_str()
            .ok_or("the runtime folder has a strange name")?;
        let load = Command::LoadModule(LoadModuleParams {
            name: name.into(),
            arguments: Some(CString::new(arguments(&format!("unix:{address}")))?),
        });
        let listener = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        listener.bind(&SockAddr::unix(&path)?)?;
        listener.listen(1)?;
        let invited = self.tell(0, &load);
        let accepted = invited.and_then(|()| accept(&listener));
        fs::remove_file(&path)?;
        // The sound server says why it did not come, if it knows.
        accepted.map_err(|error| self.answer::<LookupReply>().err().unwrap_or(error))
    }
}

/// Waits for the sound server to connect.
fn accept(listener: &Socket) -> Result<Socket, Box<dyn Error>> {
    // This is how long it waits for a connection too.
    listener.set_read_timeout(Some(PATIENCE))?;
    let (socket, _) = listener.accept()?;
    // The sound server of another user gets no sound.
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
    Ok(Path::new(&folder).join(format!("ipkvm-os-services-{name:016x}")))
}

fn has_message(server: &BufReader<UnixStream>) -> io::Result<bool> {
    if !server.buffer().is_empty() {
        return Ok(true);
    }
    let mut ready = [PollFd::new(server.get_ref().as_fd(), PollFlags::POLLIN)];
    Ok(nix::poll::poll(&mut ready, PollTimeout::ZERO)? > 0)
}

/// The connection of a module of the sound server, which takes this service for the
/// sound server of another computer.
pub struct Module {
    server: BufReader<UnixStream>,
    version: u16,
}

/// What the module added is gone at once, even while a child of this process still
/// has a copy of the socket.
impl Drop for Module {
    fn drop(&mut self) {
        // It fails only if the sound server has left already.
        self.server.get_ref().shutdown(Shutdown::Both).ok();
    }
}

/// What a module asks for.
pub struct Call {
    /// The number that the answer has.
    pub number: u32,
    pub command: Command,
}

impl Module {
    /// Lets the module introduce itself, on a new connection.
    pub fn start(socket: Socket) -> Result<Self, Box<dyn Error>> {
        socket.set_read_timeout(Some(PATIENCE))?;
        socket.set_write_timeout(Some(PATIENCE))?;
        let mut module = Self {
            server: BufReader::new(socket.into()),
            version: protocol::MAX_VERSION,
        };
        let Some(Call {
            number,
            command: Command::Auth(theirs),
        }) = module.next()?
        else {
            return Err("the sound server did not say what it is".into());
        };
        let ours = AuthReply {
            version: protocol::MAX_VERSION,
            ..AuthReply::default()
        };
        module.reply(number, &ours)?;
        module.version = theirs.version.min(protocol::MAX_VERSION);
        Ok(module)
    }

    /// How many bytes wait at most for a module that is stuck. The system doubles
    /// it.
    pub fn set_most_unread(&self, bytes: usize) -> io::Result<()> {
        socket2::SockRef::from(self.server.get_ref()).set_send_buffer_size(bytes)
    }

    /// Whether `next` has something, or an error.
    pub fn has_message(&self) -> io::Result<bool> {
        has_message(&self.server)
    }

    /// Waits for what the module sends next. None for sound that it plays, which
    /// nobody here needs.
    pub fn next(&mut self) -> Result<Option<Call>, Box<dyn Error>> {
        let header = protocol::read_descriptor(&mut self.server)?;
        if header.length > MOST_REQUEST {
            return Err("the sound server sent something else than a request".into());
        }
        let mut message = vec![0; header.length as usize];
        self.server.read_exact(&mut message)?;
        if header.channel != COMMANDS {
            return Ok(None);
        }
        let (number, command) = Command::read_tag_prefixed(&mut &message[..], self.version)?;
        Ok(Some(Call { number, command }))
    }

    pub fn reply(&mut self, number: u32, answer: &impl CommandReply) -> Result<(), ProtocolError> {
        protocol::write_reply_message(self.server.get_mut(), number, answer, self.version)
    }

    pub fn acknowledge(&mut self, number: u32) -> Result<(), ProtocolError> {
        protocol::write_ack_message(self.server.get_mut(), number)
    }

    pub fn refuse(&mut self, number: u32) -> Result<(), ProtocolError> {
        protocol::write_error(self.server.get_mut(), number, &PulseError::NotSupported)
    }

    /// Tells the module something that answers no request, so it has no number.
    pub fn say(&mut self, command: &Command) -> Result<(), ProtocolError> {
        protocol::write_command_message(self.server.get_mut(), u32::MAX, command, self.version)
    }

    /// Sends sound that the module records.
    pub fn send(&mut self, recording: u32, sound: &[u8]) -> Result<(), ProtocolError> {
        protocol::write_memblock(self.server.get_mut(), recording, sound, 0)
    }
}
