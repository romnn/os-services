//! Whether this user has the screen, which the desktops of all users share. The
//! capture reads what is on it, and an input device types into it, so after a
//! switch of the user both would serve the desktop of somebody else.
//!
//! logind keeps the answer in the files that its library reads for
//! `sd_seat_get_active` and `sd_session_get_class`. They are no interface that
//! systemd promises to keep. But linking the library would keep the program from
//! starting on a computer without it, and a question over D-Bus takes a
//! millisecond, for each picture and each move of the mouse.

use super::Stage;
use std::{
    fs,
    io::{self, Read as _, Write as _},
    os::unix::{fs::MetadataExt as _, net::UnixStream},
    path::Path,
    time::{Duration, SystemTime},
};

const STATE: &str = "/run/systemd";
/// Names the virtual terminal that is on the screen.
pub(super) const TERMINAL: &str = "/sys/class/tty/tty0/active";
/// How long the picture of the last desktop can stay on the screen. The next one
/// has to paint over it first.
const REPAINT_TIME: Duration = Duration::from_secs(1);
/// How long an X server has to answer. One that is still starting does not.
const X_ANSWER: Duration = Duration::from_millis(200);

/// Whether the active session belongs to this run. A switch stops input
/// immediately, even before systemd has restarted the service.
pub fn has_screen(stage: &Stage) -> bool {
    switched_to_us(stage).is_ok_and(|since| since.is_some())
}

/// Whether the screen belongs to this run and has had time to repaint.
pub fn can_show(stage: &Stage) -> bool {
    // A switch in the future was before somebody set the clock back.
    switched_to_us(stage)
        .ok()
        .flatten()
        .is_some_and(|switched| switched.elapsed().unwrap_or(REPAINT_TIME) >= REPAINT_TIME)
}

/// An active desktop can share the seat with another user's idle session.
pub struct Seat {
    pub logind: String,
    pub on_desktop: bool,
    /// Only the service that starts at boot needs the seat to itself.
    pub exclusive: Option<String>,
}

/// The logind that answered and the seat file it vouches for. Its list of
/// sessions on disk can still include somebody who has signed out. Ask for
/// the live list once per look at the desktop, away from input and capture.
pub fn seat(system: &zbus::Connection) -> zbus::Result<Seat> {
    let state = Path::new(STATE);
    let seat = fs::read_to_string(state.join("seats/seat0"))?;
    let answer = zbus::block_on(system.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1/seat/seat0",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.freedesktop.login1.Seat", "Sessions"),
    ))?;
    // The unique name changes even if logind restarts between two looks.
    let header = answer.header();
    let owner = header.sender().ok_or(zbus::Error::MissingField)?;
    let body = answer.body();
    let sessions: zbus::as_variant::Deserialize<Vec<(&str, zbus::ObjectPath)>> =
        body.deserialize()?;
    let ids = sessions.0.iter().map(|(id, _)| *id);
    let terminal = fs::read_to_string(TERMINAL).unwrap_or_default();
    Seat::check(
        owner.to_string(),
        seat,
        ids,
        own_user(),
        terminal.trim(),
        state,
    )
    .map_err(Into::into)
}

impl Seat {
    fn check<'a>(
        logind: String,
        seat: String,
        ids: impl Iterator<Item = &'a str> + Clone,
        user: u32,
        terminal: &str,
        state: &Path,
    ) -> io::Result<Self> {
        let active = value(&seat, "ACTIVE");
        let live = ids.clone().any(|id| Some(id) == active);
        let on_desktop =
            live && switched_to(&Stage::SignedIn(seat.clone()), user, terminal, state)?.is_some();
        let alone = live && nobody_else(ids, user, state);
        Ok(Self {
            logind,
            on_desktop,
            exclusive: alone.then_some(seat),
        })
    }
}

/// Whether the desktop or the sign-in screen that is on the screen has taken this
/// graphics card.
///
/// The kernel gives a card to the first who opens it while nobody has it. So a
/// program that only wants to look at the picture must not come before the one that
/// draws it, which would find the card taken and end.
pub fn has_taken(card: &str) -> bool {
    has_taken_from(Path::new(card), Path::new(STATE))
}

fn own_user() -> u32 {
    // SAFETY: this only reads a number of the process.
    unsafe { libc::getuid() }
}

fn switched_to_us(stage: &Stage) -> io::Result<Option<SystemTime>> {
    let terminal = fs::read_to_string(TERMINAL).unwrap_or_default();
    switched_to(stage, own_user(), terminal.trim(), Path::new(STATE))
}

/// When the first seat came to this run, or None while it belongs to somebody
/// else. An ordinary desktop can lock by switching to the greeter and can run
/// without logind. The service that starts at boot needs a known foreground.
fn switched_to(
    stage: &Stage,
    user: u32,
    terminal: &str,
    state: &Path,
) -> io::Result<Option<SystemTime>> {
    if *stage == Stage::Ordinary && !state.join("seats").is_dir() {
        return Ok(Some(SystemTime::UNIX_EPOCH));
    }
    let seat_file = state.join("seats/seat0");
    let seat = fs::read_to_string(&seat_file)?;
    let Some(active) = value(&seat, "ACTIVE") else {
        return Ok(None);
    };
    let session_file = state.join("sessions").join(active);
    let session = fs::read_to_string(&session_file)?;
    // logind writes the files some milliseconds after the switch, that of the
    // session last, and takes the rights to the graphics card away before that.
    if value(&session, "ACTIVE") != Some("1")
        || value(&session, "VTNR").is_some_and(|number| terminal != format!("tty{number}"))
    {
        return Ok(None);
    }
    let user = user.to_string();
    let ours = value(&session, "UID") == Some(&user);
    let greeter = value(&session, "CLASS") == Some("greeter");
    let allowed = match stage {
        Stage::Ordinary => ours || greeter,
        Stage::SignedIn(checked) => checked == &seat && ours && is_desktop(&session),
        Stage::SignIn(checked) => checked.as_ref() == Some(&seat) && greeter,
    };
    if !allowed {
        return Ok(None);
    }
    // At a switch logind writes both files. At other times it writes one,
    // as when a session ends or the user locks the screen.
    let seat = fs::metadata(seat_file)?.modified()?;
    let session = fs::metadata(session_file)?.modified()?;
    Ok(Some(seat.min(session)))
}

/// Another user's last picture can stay until the greeter paints over it.
/// A session that cannot be read can be anybody's.
fn nobody_else<'a>(sessions: impl Iterator<Item = &'a str>, user: u32, state: &Path) -> bool {
    let user = user.to_string();
    for id in sessions {
        let Some(session) = read_session(state, id) else {
            return false;
        };
        if value(&session, "UID") != Some(&user)
            && (value(&session, "CLASS").is_none() || is_sign_in(&session))
        {
            return false;
        }
    }
    true
}

fn is_desktop(session: &str) -> bool {
    // A desktop started from a text console has only a controller.
    is_sign_in(session)
        && (matches!(value(session, "TYPE"), Some("wayland" | "x11"))
            || value(session, "CONTROLLER").is_some())
}

fn has_taken_from(card: &Path, state: &Path) -> bool {
    let Some(session) = active_session(state) else {
        return false;
    };
    // Whoever asks logind for the card, as every Wayland desktop does and an X
    // server without the rights of root.
    if value(&session, "CONTROLLER").is_some() {
        let Ok(card) = fs::metadata(card) else {
            return false;
        };
        let number = card.rdev();
        let number = format!("{}:{}", libc::major(number), libc::minor(number));
        return value(&session, "DEVICES")
            .is_some_and(|taken| taken.split_whitespace().any(|taken| taken == number));
    }
    // An X server that a sign-in screen started as root takes the card before it
    // answers anybody.
    let display = value(&session, "DISPLAY").and_then(|display| display.strip_prefix(':'));
    display.is_some_and(|display| answers(&format!("/tmp/.X11-unix/X{display}")))
}

/// Whether an X server answers at this socket, if only to refuse who asks.
fn answers(socket: &str) -> bool {
    // The start of a connection, without the proof that would let it in.
    const HELLO: [u8; 12] = [b'l', 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let ask = || {
        let mut server = UnixStream::connect(socket)?;
        server.set_read_timeout(Some(X_ANSWER))?;
        server.write_all(&HELLO)?;
        server.read_exact(&mut [0])
    };
    ask().is_ok()
}

fn active_session(state: &Path) -> Option<String> {
    let seat = fs::read_to_string(state.join("seats/seat0")).ok()?;
    read_session(state, value(&seat, "ACTIVE")?)
}

fn read_session(state: &Path, id: &str) -> Option<String> {
    fs::read_to_string(state.join("sessions").join(id)).ok()
}

/// Whether somebody is signed in with this session, and not only the programs are
/// left that they started.
fn is_sign_in(session: &str) -> bool {
    value(session, "CLASS").is_some_and(|class| class.starts_with("user"))
        && value(session, "STATE") != Some("closing")
}

/// The value of a line `key=value`.
fn value<'a>(file: &'a str, key: &str) -> Option<&'a str> {
    file.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a file of logind that is `age` seconds old.
    fn write(file: &Path, lines: &str, age: u64) {
        fs::write(file, lines).unwrap();
        let written = SystemTime::UNIX_EPOCH + Duration::from_secs(100 - age);
        let file = fs::File::options().write(true).open(file).unwrap();
        file.set_modified(written).unwrap();
    }

    #[test]
    fn the_screen_is_this_users_or_the_sign_in_screens() {
        let state = tempfile::tempdir().unwrap();
        let state = state.path();
        let is_ours = |terminal| {
            switched_to(&Stage::Ordinary, 1000, terminal, state)
                .ok()
                .flatten()
                .is_some()
        };
        assert!(is_ours("tty2"), "without logind");

        fs::create_dir(state.join("seats")).unwrap();
        assert!(!is_ours("tty2"), "without the file of the seat");
        fs::create_dir(state.join("sessions")).unwrap();
        let sessions = [
            ("c1", "UID=120\nACTIVE=1\nCLASS=greeter\nVTNR=1\n"),
            ("2", "UID=1000\nACTIVE=1\nCLASS=user\nVTNR=2\n"),
            ("3", "UID=1001\nACTIVE=1\nCLASS=user\nVTNR=3\n"),
            // A computer without virtual terminals.
            ("4", "UID=1000\nACTIVE=1\nCLASS=user\n"),
            // logind has written only the file of the seat yet.
            ("5", "UID=1000\nACTIVE=0\nCLASS=user\nVTNR=5\n"),
        ];
        for (session, lines) in sessions {
            write(&state.join("sessions").join(session), lines, 0);
        }
        let is_ours = |seat, terminal| {
            write(&state.join("seats/seat0"), seat, 0);
            is_ours(terminal)
        };
        assert!(is_ours("IS_SEAT0=1\nACTIVE=c1\n", "tty1"));
        assert!(is_ours("IS_SEAT0=1\nACTIVE=2\nACTIVE_UID=1000\n", "tty2"));
        assert!(is_ours("ACTIVE=4\n", ""));
        assert!(!is_ours("ACTIVE=3\nUIDS=1000 1001\n", "tty3"));
        assert!(!is_ours("ACTIVE=5\n", "tty5"));
        // The switch to another terminal, before logind has written it down.
        assert!(!is_ours("ACTIVE=2\n", "tty3"));
        // Nobody is signed in there, or no longer.
        assert!(!is_ours("UIDS=1000\n", "tty4"));
        assert!(!is_ours("ACTIVE=9\n", "tty4"));
    }

    /// The state of logind with these sessions, of which the first is on the screen.
    fn seat(sessions: &[(&str, &str)]) -> tempfile::TempDir {
        let state = tempfile::tempdir().unwrap();
        for folder in ["seats", "sessions"] {
            fs::create_dir(state.path().join(folder)).unwrap();
        }
        // One without lines gets no file.
        for (id, lines) in sessions.iter().filter(|(_, lines)| !lines.is_empty()) {
            let lines = lines.replace(' ', "\n");
            write(&state.path().join("sessions").join(id), &lines, 0);
        }
        let ids: Vec<&str> = sessions.iter().map(|(id, _)| *id).collect();
        let (active, ids) = (ids[0], ids.join(" "));
        let lines = format!("ACTIVE={active}\nSESSIONS={ids}\n");
        write(&state.path().join("seats/seat0"), &lines, 0);
        state
    }

    const GREETER: (&str, &str) = ("c1", "UID=120 ACTIVE=1 STATE=active CLASS=greeter");

    fn checked(state: &Path, ids: &[&str]) -> Seat {
        let seat = fs::read_to_string(state.join("seats/seat0")).unwrap();
        Seat::check(
            String::new(),
            seat,
            ids.iter().copied(),
            1000,
            "tty2",
            state,
        )
        .unwrap()
    }

    /// Their last picture stays until the sign-in screen paints, however long that
    /// takes.
    #[test]
    fn the_sign_in_screen_is_nobodys_while_another_user_is_signed_in() {
        let is_ours = |other| {
            let folder = seat(&[GREETER, other]);
            let state = folder.path();
            let shows = |stage| switched_to(stage, 1000, "tty1", state).unwrap().is_some();
            assert!(shows(&Stage::Ordinary));
            shows(&Stage::SignIn(checked(state, &["c1", "2"]).exclusive))
        };
        assert!(!is_ours(("2", "UID=1001 STATE=online CLASS=user")));
        assert!(!is_ours(("2", "UID=1001 STATE=online CLASS=user-light")));
        // A desktop that is locked stays signed in.
        assert!(!is_ours((
            "2",
            "UID=1001 STATE=online CLASS=user LOCKED_HINT=1"
        )));
        // A session that logind lists and nobody can read.
        assert!(!is_ours(("2", "")));

        assert!(is_ours(("2", "UID=1000 STATE=online CLASS=user")));
        assert!(is_ours(("2", "UID=1001 STATE=closing CLASS=user")));
        assert!(is_ours(("2", "UID=121 STATE=online CLASS=greeter")));
    }

    const OWN: (&str, &str) = (
        "2",
        "UID=1000 CLASS=user STATE=active TYPE=wayland ACTIVE=1 VTNR=2",
    );

    #[test]
    fn only_live_sessions_count_until_the_seat_changes() {
        let folder = seat(&[OWN, ("c1", "")]);
        let state = folder.path();
        // The seat file still lists the old greeter. Only logind can say
        // whether it is gone or its session file is missing.
        assert_eq!(checked(state, &["2", "c1"]).exclusive, None);
        assert_eq!(checked(state, &[]).exclusive, None);
        let stage = Stage::SignedIn(checked(state, &["2"]).exclusive.unwrap());
        let shows = || switched_to(&stage, 1000, "tty2", state).unwrap().is_some();
        assert!(shows());

        // A rewrite alone changes nothing. A new session needs a new check,
        // even if the same desktop is still in front.
        let file = state.join("seats/seat0");
        write(&file, "ACTIVE=2\nSESSIONS=2 c1\n", 1);
        assert!(shows());
        write(&file, "ACTIVE=2\nSESSIONS=2 3\n", 1);
        assert!(!shows());
        let other = seat(&[OWN, ("3", "UID=1001 STATE=online CLASS=user")]);
        let shared = checked(other.path(), &["2", "3"]);
        assert!(shared.on_desktop);
        assert_eq!(shared.exclusive, None);
        assert!(switched_to(&Stage::Ordinary, 1000, "tty2", other.path())
            .unwrap()
            .is_some());
    }

    #[test]
    fn only_the_active_desktop_of_this_user_gets_desktop_services() {
        let folder = seat(&[GREETER, OWN]);
        let state = folder.path();
        let seat = || checked(state, &["c1", "2"]).exclusive.unwrap();
        let greeter = Stage::SignIn(Some(seat()));
        let shows =
            |stage: &Stage, terminal| switched_to(stage, 1000, terminal, state).unwrap().is_some();
        assert!(shows(&greeter, "tty1"));
        assert!(!shows(&Stage::SignedIn(seat()), "tty1"));

        write(&state.join("seats/seat0"), "ACTIVE=2\nSESSIONS=c1 2\n", 0);
        let desktop = Stage::SignedIn(seat());
        assert!(!shows(&desktop, "tty1"));
        assert!(shows(&desktop, "tty2"));
        assert!(!shows(&greeter, "tty2"));
        assert!(switched_to(&desktop, 1001, "tty2", state)
            .unwrap()
            .is_none());

        fs::remove_file(state.join("seats/seat0")).unwrap();
        for stage in [&greeter, &desktop] {
            assert!(switched_to(stage, 1000, "tty2", state).is_err());
        }
    }

    #[test]
    fn a_desktop_is_more_than_a_connection_or_a_console() {
        let desktop = |lines: &str| is_desktop(&lines.replace(' ', "\n"));
        assert!(desktop("CLASS=user STATE=active TYPE=wayland SEAT=seat0"));
        assert!(desktop("CLASS=user STATE=active TYPE=x11"));
        assert!(desktop("CLASS=user STATE=active TYPE=tty CONTROLLER=:1.7"));
        assert!(!desktop("CLASS=user STATE=active TYPE=tty SEAT=seat0"));
        assert!(!desktop("CLASS=user STATE=active TYPE=tty REMOTE=1"));
        assert!(!desktop("CLASS=user STATE=closing TYPE=wayland"));
    }

    #[test]
    fn a_card_is_taken_once_somebody_draws_with_it() {
        let has_taken = |session: &str| {
            let lines = format!("CLASS=greeter {session}");
            let state = seat(&[("c1", lines.trim_end())]);
            // A device that every computer has, at 1:3.
            has_taken_from(Path::new("/dev/null"), state.path())
        };
        let with_devices = |devices: &str| {
            let state = seat(&[("c1", "")]);
            let lines = format!("CLASS=greeter\nCONTROLLER=:1.20\n{devices}");
            write(&state.path().join("sessions/c1"), &lines, 0);
            has_taken_from(Path::new("/dev/null"), state.path())
        };
        assert!(with_devices("DEVICES=13:64 1:3\n"));
        // It starts, or draws with another card.
        assert!(!with_devices(""));
        assert!(!with_devices("DEVICES=13:64 1:30\n"));
        // It writes text.
        assert!(!has_taken("TYPE=tty"));
        // An X server that is not there.
        assert!(!has_taken("TYPE=x11 DISPLAY=:4294967295"));
    }

    /// Whoever starts as root needs no logind, and tells nobody which cards it has.
    #[test]
    fn an_x_server_answers_once_it_has_started() {
        let folder = tempfile::tempdir().unwrap();
        let socket = folder.path().join("X0");
        let path = socket.to_str().unwrap();
        assert!(!answers(path));
        let server = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        // It takes connections before it reads them.
        assert!(!answers(path));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (_waited, _) = server.accept().unwrap();
                let (mut client, _) = server.accept().unwrap();
                client.read_exact(&mut [0; 12]).unwrap();
                // It lets nobody in without a proof.
                client.write_all(&[0, 24, 11, 0, 0, 0, 6, 0]).unwrap();
            });
            assert!(answers(path));
        });
    }

    #[test]
    fn only_a_switch_writes_both_files() {
        let state = tempfile::tempdir().unwrap();
        let state = state.path();
        fs::create_dir(state.join("seats")).unwrap();
        fs::create_dir(state.join("sessions")).unwrap();
        for (seat_age, session_age) in [(20, 20), (0, 20), (20, 0)] {
            write(&state.join("seats/seat0"), "ACTIVE=2\n", seat_age);
            let session = "UID=1000\nACTIVE=1\nVTNR=2\n";
            write(&state.join("sessions/2"), session, session_age);
            let switched = switched_to(&Stage::Ordinary, 1000, "tty2", state)
                .unwrap()
                .unwrap();
            assert_eq!(switched, SystemTime::UNIX_EPOCH + Duration::from_secs(80));
        }
    }
}
