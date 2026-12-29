//! The desktop of this user, as the service that starts with the computer sees it
//! come and go.
//!
//! Each desktop gives the user's systemd its variables, which stay there after it
//! has ended. So a desktop is there when logind has one of this user and something
//! answers where the variables say.

use super::unit_files::SESSION_VARIABLES;
use crate::direct::logind;
use std::{collections::HashMap, os::unix::net::UnixStream, path::Path, time::Duration};
use zbus::{connection::Builder, OwnedVariant};

/// How long the user's systemd has to answer.
const ANSWER: Duration = Duration::from_secs(2);

/// What a program needs to reach the desktop.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Desktop(HashMap<String, String>);

impl Desktop {
    /// The one of this program's own variables, which it got from the user's
    /// systemd when it started.
    pub fn own() -> Option<Self> {
        let variables = SESSION_VARIABLES.into_iter();
        Self::among(variables.filter_map(|name| Some((name.to_owned(), std::env::var(name).ok()?))))
    }

    fn among(variables: impl Iterator<Item = (String, String)>) -> Option<Self> {
        let own = Self::named(variables);
        (logind::has_desktop() && own.answers(Path::new("/tmp/.X11-unix"))).then_some(own)
    }

    fn named(variables: impl Iterator<Item = (String, String)>) -> Self {
        Self(
            variables
                .filter(|(name, _)| SESSION_VARIABLES.contains(&name.as_str()))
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

/// The user's systemd, which knows the variables of the desktop.
pub struct Manager(zbus::Connection);

impl Manager {
    pub fn connect() -> zbus::Result<Self> {
        let connection = Builder::session().method_timeout(ANSWER).build();
        zbus::block_on(connection).map(Self)
    }

    /// The desktop that is there now, if any.
    pub fn desktop(&self) -> zbus::Result<Option<Desktop>> {
        let answer = zbus::block_on(self.0.call_method(
            Some("org.freedesktop.systemd1"),
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.systemd1.Manager", "Environment"),
        ))?;
        let variables: OwnedVariant = answer.body().deserialize()?;
        let variables: Vec<String> = variables.try_into()?;
        let pairs = variables.into_iter().filter_map(|variable| {
            let (name, value) = variable.split_once('=')?;
            Some((name.to_owned(), value.to_owned()))
        });
        Ok(Desktop::among(pairs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn named(variables: &[(&str, &str)]) -> Desktop {
        let owned = |&(name, value): &(&str, &str)| (name.to_owned(), value.to_owned());
        Desktop::named(variables.iter().map(owned))
    }

    /// The variables of the last desktop stay with systemd after its end.
    #[test]
    fn a_desktop_that_is_gone_does_not_answer() {
        let sockets = tempfile::tempdir().unwrap();
        let desktop = named(&[("DISPLAY", ":7.0"), ("HOME", "/home/anna")]);
        assert!(!desktop.answers(sockets.path()));
        let server = UnixListener::bind(sockets.path().join("X7")).unwrap();
        assert!(desktop.answers(sockets.path()));
        drop(server);
        assert!(!desktop.answers(sockets.path()));
        assert!(!named(&[]).answers(sockets.path()));
    }

    #[test]
    fn only_what_leads_to_the_desktop_makes_it_another_one() {
        let first = named(&[("DISPLAY", ":0"), ("LANG", "C")]);
        assert_eq!(first, named(&[("LANG", "de"), ("DISPLAY", ":0")]));
        assert_ne!(first, named(&[("DISPLAY", ":1")]));
        assert_ne!(first, named(&[("DISPLAY", ":0"), ("XAUTHORITY", "/tmp/a")]));
    }
}
