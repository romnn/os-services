//! Whether this user has the screen, which the desktops of all users share. The
//! capture reads what is on it, and an input device types into it, so after a
//! switch of the user both would serve the desktop of somebody else.
//!
//! logind keeps the answer in the files that its library reads for
//! `sd_seat_get_active` and `sd_session_get_class`. They are no interface that
//! systemd promises to keep. But linking the library would keep the program from
//! starting on a computer without it, and a question over D-Bus takes a
//! millisecond, for each picture and each move of the mouse.

use std::{
    fs,
    io::{Read as _, Write as _},
    os::unix::{fs::MetadataExt as _, net::UnixStream},
    path::Path,
    time::{Duration, SystemTime},
};

const STATE: &str = "/run/systemd";
/// Names the virtual terminal that is on the screen.
const TERMINAL: &str = "/sys/class/tty/tty0/active";
/// How long the picture of the last desktop can stay on the screen. The next one
/// has to paint over it first.
const REPAINT_TIME: Duration = Duration::from_secs(1);
/// How long an X server has to answer. One that is still starting does not.
const X_ANSWER: Duration = Duration::from_millis(200);

/// Whether the screen is not this user's.
pub fn is_anothers() -> bool {
    switched_to_us().is_none()
}

/// Whether the screen can show the desktop of another user: it is not this
/// user's, or was not a moment ago.
pub fn can_show_anothers() -> bool {
    // A switch in the future was before somebody set the clock back.
    let since = switched_to_us().map(|switched| switched.elapsed().unwrap_or(REPAINT_TIME));
    since.is_none_or(|since| since < REPAINT_TIME)
}

/// Whether this user has a desktop on the computer, whatever is on the screen now.
/// A connection over SSH has none, nor does a sign-in to a text console.
pub fn has_desktop() -> bool {
    has_desktop_as(own_user(), Path::new(STATE))
}

/// Whether the sign-in screen is on the screen.
pub fn is_at_sign_in() -> bool {
    let active = active_session(Path::new(STATE));
    active.is_some_and(|session| value(&session, "CLASS") == Some("greeter"))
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

fn switched_to_us() -> Option<SystemTime> {
    let terminal = fs::read_to_string(TERMINAL).unwrap_or_default();
    switched_to(own_user(), terminal.trim(), Path::new(STATE))
}

/// When this user got the screen, or None while it is somebody else's or
/// nobody's. Everything counts as this user's on a computer without logind.
///
/// So does the sign-in screen, before a sign-in and since some desktops lock by
/// switching to it, but only while nobody else is signed in. The last picture of
/// their desktop stays there until the sign-in screen paints over it, and nobody
/// can say when that is.
fn switched_to(user: u32, terminal: &str, state: &Path) -> Option<SystemTime> {
    if !state.join("seats").is_dir() {
        return Some(SystemTime::UNIX_EPOCH);
    }
    // The first seat has every screen, unless somebody set up a second one.
    // logind deletes its file when it cannot write it. Then nobody knows.
    let seat_file = state.join("seats/seat0");
    let seat = fs::read_to_string(&seat_file).ok()?;
    let active = value(&seat, "ACTIVE")?;
    let session_file = state.join("sessions").join(active);
    let session = fs::read_to_string(&session_file).ok()?;
    let is = |key, wanted: &str| value(&session, key) == Some(wanted);
    let user = user.to_string();
    let is_ours = is("UID", &user)
        || is("CLASS", "greeter")
            && value(&seat, "SESSIONS")
                .unwrap_or_default()
                .split_whitespace()
                .filter(|&id| id != active)
                .all(|id| {
                    // One that cannot be read can be anybody's.
                    read_session(state, id).is_some_and(|other| {
                        value(&other, "UID") == Some(&user) || !is_sign_in(&other)
                    })
                });
    // logind writes the files some milliseconds after the switch, that of the
    // session last, and takes the rights to the graphics card away before that.
    let is_written = is("ACTIVE", "1")
        && value(&session, "VTNR").is_none_or(|number| terminal == format!("tty{number}"));
    // At a switch it writes both files. At other times it writes one, as when a
    // session ends or the user locks the screen.
    let written = |file| fs::metadata(file).ok()?.modified().ok();
    let switched = written(&seat_file)?.min(written(&session_file)?);
    (is_ours && is_written).then_some(switched)
}

fn has_desktop_as(user: u32, state: &Path) -> bool {
    let Ok(user) = fs::read_to_string(state.join("users").join(user.to_string())) else {
        return false;
    };
    let mut sessions = value(&user, "SESSIONS")
        .unwrap_or_default()
        .split_whitespace();
    sessions.any(|id| {
        read_session(state, id).is_some_and(|session| {
            let kind = value(&session, "TYPE").unwrap_or_default();
            // One that was started from a text console has only a controller.
            let draws =
                ["wayland", "x11"].contains(&kind) || value(&session, "CONTROLLER").is_some();
            is_sign_in(&session) && draws
        })
    })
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
        let is_ours = |terminal| switched_to(1000, terminal, state).is_some();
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
        for folder in ["seats", "sessions", "users"] {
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

    /// Their last picture stays until the sign-in screen paints, however long that
    /// takes.
    #[test]
    fn the_sign_in_screen_is_nobodys_while_another_user_is_signed_in() {
        let is_ours = |other| {
            let state = seat(&[GREETER, other]);
            switched_to(1000, "tty1", state.path()).is_some()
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

    #[test]
    fn a_desktop_is_more_than_a_connection_or_a_console() {
        let has_desktop = |lines| {
            let state = seat(&[("2", lines)]);
            write(&state.path().join("users/1000"), "SESSIONS=2\n", 0);
            has_desktop_as(1000, state.path())
        };
        assert!(has_desktop(
            "CLASS=user STATE=active TYPE=wayland SEAT=seat0"
        ));
        assert!(has_desktop("CLASS=user STATE=online TYPE=x11"));
        assert!(has_desktop(
            "CLASS=user STATE=active TYPE=tty CONTROLLER=:1.7"
        ));
        assert!(!has_desktop("CLASS=user STATE=active TYPE=tty SEAT=seat0"));
        assert!(!has_desktop("CLASS=user STATE=active TYPE=tty REMOTE=1"));
        // What is left after a sign-out.
        assert!(!has_desktop("CLASS=user STATE=closing TYPE=wayland"));
        // The services that start with the computer.
        let state = seat(&[GREETER]);
        write(&state.path().join("users/1000"), "STATE=lingering\n", 0);
        assert!(!has_desktop_as(1000, state.path()));
        assert!(!has_desktop_as(1001, state.path()));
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
            let switched = switched_to(1000, "tty2", state).unwrap();
            assert_eq!(switched, SystemTime::UNIX_EPOCH + Duration::from_secs(80));
        }
    }
}
