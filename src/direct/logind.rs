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
    path::Path,
    time::{Duration, SystemTime},
};

/// What the viewer reads while this user does not have the screen.
pub const ANOTHERS: &str =
    "another user has the screen, or nobody; the picture comes back with your own desktop";

const STATE: &str = "/run/systemd";
/// Names the virtual terminal that is on the screen.
pub(super) const TERMINAL: &str = "/sys/class/tty/tty0/active";
/// How long the picture of the last desktop can stay on the screen. The next one
/// has to paint over it first.
const REPAINT_TIME: Duration = Duration::from_secs(1);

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

fn switched_to_us() -> Option<SystemTime> {
    let terminal = fs::read_to_string(TERMINAL).unwrap_or_default();
    // SAFETY: this only reads a number of the process.
    let user = unsafe { libc::getuid() };
    switched_to(user, terminal.trim(), Path::new(STATE))
}

/// When this user got the screen, or None while it is somebody else's or
/// nobody's. The sign-in screen counts as this user's, since some desktops lock
/// by switching to it, and so does everything on a computer without logind.
fn switched_to(user: u32, terminal: &str, state: &Path) -> Option<SystemTime> {
    if !state.join("seats").is_dir() {
        return Some(SystemTime::UNIX_EPOCH);
    }
    // The first seat has every screen, unless somebody set up a second one.
    // logind deletes its file when it cannot write it. Then nobody knows.
    let seat_file = state.join("seats/seat0");
    let seat = fs::read_to_string(&seat_file).ok()?;
    let session_file = state.join("sessions").join(value(&seat, "ACTIVE")?);
    let session = fs::read_to_string(&session_file).ok()?;
    let is = |key, wanted: &str| value(&session, key) == Some(wanted);
    let is_ours = is("UID", &user.to_string()) || is("CLASS", "greeter");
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
