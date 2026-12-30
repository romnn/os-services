//! Keeps a Linux computer awake and its display on while a viewer is connected.
//!
//! The desktop, the display server and logind can each act on an idle timer of
//! their own. Each request lasts only as long as an open file or connection, so
//! even a crash leaves the user's settings in effect.

mod console;
mod wayland;

use crate::services::accessibility::on_x11;
use socket2::{Domain, SockAddr, Socket, Type};
use std::{
    env, error::Error, future::Future, io, net::Shutdown, os::unix::net::UnixStream, path::Path,
    sync::mpsc, thread, time::Duration,
};
use x11rb::{
    connection::Connection as _,
    protocol::screensaver::ConnectionExt as _,
    reexports::x11rb_protocol::{
        parse_display::{parse_display, ConnectAddress},
        xauth::get_auth,
    },
    rust_connection::{DefaultStream, RustConnection},
};
use zbus::{message::Flags, Message, OwnedFd};
use zruntime::{mpmc, SharedRuntime};

const NAME: &str = "IP-KVM OS Services";
const REASON: &str = "A viewer sees the screen";
const TIMEOUT: Duration = Duration::from_secs(10);
/// GNOME's idle flag. Its suspend flag would also stop a user who asks for sleep.
const IDLE: u32 = 8;

/// Where the thread sends each inhibitor as soon as it has it.
pub type Request = mpmc::Sender<Box<dyn Send>>;

/// The viewer owns the inhibitors through this queue. When it leaves, the queue
/// drops them all, even if the thread is still waiting for another answer.
pub struct Awake {
    _held: mpmc::Receiver<Box<dyn Send>>,
}

impl Awake {
    pub fn new(requests: &mpsc::Sender<Request>) -> Self {
        let (request, held) = mpmc::unbounded();
        let _ = requests.send(request);
        Self { _held: held }
    }
}

/// A slow desktop must not hold up the network or the first picture.
pub fn start<'scope>(scope: &'scope thread::Scope<'scope, '_>) -> mpsc::Sender<Request> {
    let (requests, viewers) = mpsc::channel::<Request>();
    scope.spawn(move || {
        for viewer in viewers.into_iter().filter(|viewer| !viewer.is_closed()) {
            // The viewer may have left, or there may be no display server.
            let _ = inhibit(&viewer);
        }
    });
    requests
}

fn inhibit(viewer: &Request) -> Result<(), Box<dyn Error>> {
    // The viewer cancels outstanding calls on both buses when it leaves.
    // The display server can answer while either bus is still starting.
    viewer.try_send(Box::new(zruntime::spawn(buses(viewer.clone()))))?;
    console::inhibit(viewer);
    if on_x11() {
        x11(viewer)
    } else {
        wayland::inhibit(viewer)
    }
}

/// A full queue at the display server must not block connect. Once connected,
/// let the viewer interrupt even the first exchange with the server.
fn display_socket(viewer: &Request, path: impl AsRef<Path>) -> Result<UnixStream, Box<dyn Error>> {
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    socket.connect(&SockAddr::unix(path)?)?;
    let stream = UnixStream::from(socket);
    viewer.try_send(Box::new(End(stream.try_clone()?)))?;
    Ok(stream)
}

struct End(UnixStream);

impl Drop for End {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

/// Only the local X server controls this computer's display. It has its own
/// timers for the screen saver and display power.
fn x11(viewer: &Request) -> Result<(), Box<dyn Error>> {
    let display = parse_display(None)?;
    let Some(ConnectAddress::Socket(path)) = display.connect_instruction().next() else {
        return Ok(());
    };
    let stream =
        display_socket(viewer, format!("\0{path}")).or_else(|_| display_socket(viewer, path))?;
    let (stream, (family, address)) = DefaultStream::from_unix_stream(stream)?;
    // A server that admits local users can have no authority file.
    let (name, data) = get_auth(family, &address, display.display)
        .ok()
        .flatten()
        .unwrap_or_default();
    let connection = RustConnection::connect_to_stream_with_auth_info(
        stream,
        display.screen.into(),
        name,
        data,
    )?;
    connection.screensaver_suspend(1)?.ignore_error();
    connection.flush()?;
    Ok(())
}

async fn buses(viewer: Request) {
    match bounded(computer(), TIMEOUT).await {
        Ok(file) => {
            if viewer.try_send(Box::new(file)).is_err() {
                return;
            }
            // PowerDevil passes logind's idle inhibitor on to the screen
            // locker. A separate request can outlive a viewer that leaves
            // before the locker starts watching the bus connection.
            if env::var("XDG_CURRENT_DESKTOP").is_ok_and(|names| {
                names
                    .split(':')
                    .any(|name| name.eq_ignore_ascii_case("KDE"))
            }) {
                return;
            }
        }
        Err(err) => eprintln!("direct: logind may suspend an idle computer: {err}"),
    }
    if let Ok(bus) = bounded(desktop(), TIMEOUT).await {
        let _ = viewer.try_send(Box::new(bus));
    }
}

async fn bounded<T>(
    request: impl Future<Output = zbus::Result<T>>,
    limit: Duration,
) -> zbus::Result<T> {
    SharedRuntime::current()?
        .timeout(limit, request)
        .await
        .map_err(io::Error::from)?
}

/// logind can suspend an idle computer even without a desktop. An inhibitor
/// for `sleep` would also interfere with a manual suspend.
async fn computer() -> zbus::Result<OwnedFd> {
    let bus = zbus::Connection::system().await?;
    let answer = bus
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &("idle", NAME, REASON, "block"),
        )
        .await?;
    answer.body().deserialize()
}

/// Ask only services that are running. They release their inhibitors when this
/// connection closes, so there is no need to wait for their cookies.
async fn desktop() -> zbus::Result<zbus::Connection> {
    let inhibit = |name, path, interface| {
        Message::method_call(path, "Inhibit")
            .destination(name)
            .interface(interface)
            .with_flags(Flags::NO_AUTO_START | Flags::NO_REPLY_EXPECTED)
    };
    let session = "org.gnome.SessionManager";
    let screen = "org.freedesktop.ScreenSaver";
    let xfce = "org.xfce.ScreenSaver";
    let power = inhibit(
        "org.freedesktop.PowerManagement",
        "/org/freedesktop/PowerManagement/Inhibit",
        "org.freedesktop.PowerManagement.Inhibit",
    );
    let requests = [
        inhibit(session, "/org/gnome/SessionManager", session)
            .build(&(NAME, 0u32, REASON, IDLE))?,
        inhibit(screen, "/org/freedesktop/ScreenSaver", screen).build(&(NAME, REASON))?,
        inhibit(xfce, "/org/xfce/ScreenSaver", xfce).build(&(NAME, REASON))?,
        power.build(&(NAME, REASON))?,
    ];
    let bus = zbus::Connection::session().await?;
    bus.send_all(&requests).await?;
    Ok(bus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, os::unix::net::UnixListener};

    #[test]
    fn the_deadline_includes_the_bus_handshake() {
        let (client, mut bus) = UnixStream::pair().unwrap();
        let connect = zbus::connection::Builder::unix_stream(client).build();
        let err = zbus::block_on(bounded(connect, Duration::from_millis(50))).unwrap_err();
        assert!(
            matches!(err, zbus::Error::InputOutput(err) if err.kind() == io::ErrorKind::TimedOut)
        );
        let mut bytes = Vec::new();
        bus.set_read_timeout(Some(TIMEOUT)).unwrap();
        bus.read_to_end(&mut bytes).unwrap();
        assert!(!bytes.is_empty());
    }

    #[test]
    fn leaving_interrupts_an_x_server_that_never_answers() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("display");
        let listener = UnixListener::bind(&path).unwrap();
        let (requests, viewers) = mpsc::channel();
        let viewer = Awake::new(&requests);
        let stream = display_socket(&viewers.recv().unwrap(), path).unwrap();
        let (stream, _) = DefaultStream::from_unix_stream(stream).unwrap();
        thread::scope(|scope| {
            let worker = scope.spawn(|| RustConnection::connect_to_stream(stream, 0).is_err());
            let (mut server, _) = listener.accept().unwrap();
            server.set_read_timeout(Some(TIMEOUT)).unwrap();
            // The server received the setup request but has yet to reply.
            server.read_exact(&mut [0; 12]).unwrap();
            drop(viewer);
            assert_eq!(server.read(&mut [0]).unwrap(), 0);
            assert!(worker.join().unwrap());
        });
    }
}
