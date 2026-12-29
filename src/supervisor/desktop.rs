//! The desktop of this user, as the service that starts with the computer sees it
//! come and go.
//!
//! Each desktop gives the user's systemd its variables, which stay there after it
//! has ended. Even a desktop behind the greeter can still answer. Only the
//! active desktop of this user can have desktop services.

use super::unit_files::{Start, SESSION_VARIABLES};
use crate::direct::{logind, Stage};
use std::{collections::HashMap, os::unix::net::UnixStream, path::Path, time::Duration};
use zbus::{as_variant, connection::Builder};

/// How long either bus has to answer.
const ANSWER: Duration = Duration::from_secs(2);

/// What a program needs to reach the desktop.
#[derive(Debug, Default, PartialEq, Eq)]
struct Desktop(HashMap<String, String>);

impl Desktop {
    /// The one of this program's own variables, which it got from the user's
    /// systemd when it started.
    fn own() -> Self {
        let variables = SESSION_VARIABLES.into_iter();
        Self(
            variables
                .filter_map(|name| Some((name.to_owned(), std::env::var(name).ok()?)))
                .collect(),
        )
    }

    fn from_environment(variables: &[&str]) -> Self {
        let pairs = variables.iter().filter_map(|line| line.split_once('='));
        Self(
            pairs
                .filter(|(name, _)| SESSION_VARIABLES.contains(name))
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
        )
    }

    /// Whether the desktop runs. The compositor counts where there is one, as an X
    /// server beside it starts later.
    fn answers(&self, x_sockets: &Path) -> bool {
        let socket = if let Some(name) = self.0.get("WAYLAND_DISPLAY") {
            dirs::runtime_dir().unwrap_or_default().join(name)
        } else if let Some(display) = self.0.get("DISPLAY") {
            // A screen can come after the number, as in `:0.0`.
            let number = display.trim_start_matches(':').split('.').next();
            x_sockets.join(format!("X{}", number.unwrap_or_default()))
        } else {
            return false;
        };
        UnixStream::connect(socket).is_ok()
    }
}

#[derive(PartialEq, Eq)]
struct Foreground {
    logind: String,
    exclusive: Option<String>,
    desktop: Option<Desktop>,
}

impl Foreground {
    fn current(system: &zbus::Connection, desktop: Desktop) -> zbus::Result<Self> {
        let seat = logind::seat(system)?;
        let active = seat.on_desktop && desktop.answers(Path::new("/tmp/.X11-unix"));
        Ok(Self {
            logind: seat.logind,
            exclusive: seat.exclusive,
            desktop: active.then_some(desktop),
        })
    }

    fn stage(&self) -> Stage {
        match &self.exclusive {
            Some(seat) if self.desktop.is_some() => Stage::SignedIn(seat.clone()),
            seat => Stage::SignIn(seat.clone()),
        }
    }
}

/// One run follows the foreground and the desktop environment it started with.
pub struct Run {
    foreground: Foreground,
    user: zbus::Connection,
    system: zbus::Connection,
}

impl Run {
    pub fn start() -> zbus::Result<Self> {
        let system = system_bus()?;
        let foreground = Foreground::current(&system, Desktop::own())?;
        Ok(Self {
            foreground,
            user: user_bus()?,
            system,
        })
    }

    pub fn stage(&self) -> Stage {
        self.foreground.stage()
    }

    /// Only a new process can reconnect after a lost bus. The seat files
    /// alone cannot tell us whether logind is still there to update them.
    pub fn is_over(&self) -> bool {
        !foreground(&self.system, &self.user).is_ok_and(|now| now == self.foreground)
    }
}

/// The installer can run over SSH, where its own variables say nothing about
/// the desktop that systemd would give the service.
pub fn active(start: Start) -> bool {
    system_bus()
        .and_then(|system| foreground(&system, &user_bus()?))
        .is_ok_and(|now| match start {
            Start::WithDesktop => now.desktop.is_some(),
            Start::BeforeSignIn => now.stage().has_desktop(),
        })
}

fn system_bus() -> zbus::Result<zbus::Connection> {
    zbus::block_on(Builder::system().method_timeout(ANSWER).build())
}

fn user_bus() -> zbus::Result<zbus::Connection> {
    zbus::block_on(Builder::session().method_timeout(ANSWER).build())
}

fn foreground(system: &zbus::Connection, user: &zbus::Connection) -> zbus::Result<Foreground> {
    let answer = zbus::block_on(user.call_method(
        Some("org.freedesktop.systemd1"),
        "/org/freedesktop/systemd1",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.freedesktop.systemd1.Manager", "Environment"),
    ))?;
    let body = answer.body();
    let variables: as_variant::Deserialize<Vec<&str>> = body.deserialize()?;
    Foreground::current(system, Desktop::from_environment(&variables.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// Over SSH only systemd knows the display. It keeps the variables even
    /// after the desktop is gone.
    #[test]
    fn systemd_knows_the_desktop_even_over_ssh() {
        let sockets = tempfile::tempdir().unwrap();
        let desktop = Desktop::from_environment(&["DISPLAY=:7.0", "LANG=C"]);
        assert!(!desktop.answers(sockets.path()));
        let server = UnixListener::bind(sockets.path().join("X7")).unwrap();
        assert!(!Desktop::default().answers(sockets.path()));
        assert!(desktop.answers(sockets.path()));
        drop(server);
        assert!(!desktop.answers(sockets.path()));
    }

    #[test]
    fn only_what_leads_to_the_desktop_makes_it_another_one() {
        let named = Desktop::from_environment;
        let first = named(&["DISPLAY=:0", "LANG=C"]);
        assert_eq!(first, named(&["LANG=de", "DISPLAY=:0"]));
        assert_ne!(first, named(&["DISPLAY=:1"]));
        assert_ne!(first, named(&["DISPLAY=:0", "XAUTHORITY=/tmp/a"]));
    }
}
