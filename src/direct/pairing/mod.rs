//! Whom the service lets in: the viewers whose keys stand in the user's
//! settings, and those that a code paired. ADR 38 of the viewer,
//! jetkvm-desktop, specifies the exchange, the files and the rules for them.

mod codes;
pub mod commands;
mod identity;
mod settings;
pub mod store;
pub mod watch;

pub use codes::Codes;
pub use identity::{Identities, Identity};
use jetkvm_desktop_pairing::{Name, PublicKey};
use serde::de::DeserializeOwned;
pub use settings::{DirectVideo, Settings};
use std::{collections::BTreeMap, fmt};
pub use store::Store;
use toml::Spanned;

/// A line of one of the lists.
#[derive(Clone, Debug)]
pub struct Listed {
    name: Name,
    key: PublicKey,
    /// Where it stands in the file.
    line: usize,
}

/// A file that is there, but does not say whom it lets in.
#[derive(Debug)]
pub struct Unreadable {
    /// The sentence for a viewer that is refused meanwhile.
    pub told: String,
    /// The file and the reason, for the user of this computer.
    reason: String,
}

impl fmt::Display for Unreadable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.reason)
    }
}

/// Who may connect, as both files had it when they were read.
pub struct Known {
    /// Each viewer once, and each name too, the declared ones first.
    guests: Vec<Guest>,
    /// Why nobody in the settings may connect now, if that is so.
    settings: Option<Unreadable>,
    /// The same for those that a code paired.
    paired: Option<Unreadable>,
}

/// A viewer that may connect, and which lists say so.
#[derive(Clone, Debug)]
pub struct Guest {
    pub key: PublicKey,
    /// The name in the settings counts before the one in the other list.
    pub name: Name,
    /// Its line in the settings, if it is there.
    declared: Option<usize>,
    /// Whether a code paired it.
    paired: bool,
}

impl Known {
    fn new(
        settings: Result<Settings, Unreadable>,
        paired: Result<Vec<Listed>, Unreadable>,
    ) -> Self {
        let (declared, settings) = match settings {
            Ok(settings) => (settings.viewers, None),
            Err(unreadable) => (Vec::new(), Some(unreadable)),
        };
        let (listed, paired) = match paired {
            Ok(listed) => (listed, None),
            Err(unreadable) => (Vec::new(), Some(unreadable)),
        };
        let guests = declared.into_iter().map(|viewer| Guest {
            key: viewer.key,
            name: viewer.name,
            declared: Some(viewer.line),
            paired: false,
        });
        let mut known = Self {
            guests: guests.collect(),
            settings,
            paired,
        };
        for Listed { name, key, .. } in listed {
            let same = known.guests.iter_mut().find(|guest| guest.key == key);
            if let Some(guest) = same {
                guest.paired = true;
                continue;
            }
            known.guests.push(Guest {
                key,
                name: free_name(&name, |name| known.called(name.as_str()).is_some()),
                declared: None,
                paired: true,
            });
        }
        known
    }

    /// The viewer with this key, if it may connect.
    pub fn guest(&self, key: &PublicKey) -> Option<&Guest> {
        self.guests.iter().find(|guest| guest.key == *key)
    }

    fn called(&self, name: &str) -> Option<&Guest> {
        let mut guests = self.guests.iter();
        guests.find(|guest| guest.name.as_str() == name)
    }

    /// A file that cannot be read, if there is one.
    pub fn unreadable(&self) -> Option<&Unreadable> {
        self.settings.as_ref().or(self.paired.as_ref())
    }

    /// The viewer that is connected, as the lists have it now, or None when it has to
    /// go. A list that cannot be read keeps whom it had `before`, so that
    /// nobody who edits the settings through the viewer is shut out by a mistake.
    fn still(&self, before: Guest) -> Option<Guest> {
        let now = self.guest(&before.key);
        let declared = match self.settings {
            Some(_) => before.declared,
            None => now.and_then(|guest| guest.declared),
        };
        let paired = match self.paired {
            Some(_) => before.paired,
            None => now.is_some_and(|guest| guest.paired),
        };
        (declared.is_some() || paired).then(|| Guest {
            key: before.key,
            name: now.map_or(before.name, |guest| guest.name.clone()),
            declared,
            paired,
        })
    }
}

/// `wanted`, or that with a number when another viewer has the name.
fn free_name(wanted: &Name, is_taken: impl Fn(&Name) -> bool) -> Name {
    std::iter::once(wanted.clone())
        .chain((2..).map(|number| numbered(wanted, number)))
        .find(|name| !is_taken(name))
        .expect("there are more numbers than viewers")
}

/// `name` and a number, for which a long name gets shorter.
fn numbered(name: &Name, number: u32) -> Name {
    let mut start = name.as_str().to_owned();
    loop {
        if let Ok(numbered) = Name::new(&format!("{start} {number}")) {
            return numbered;
        }
        start.pop();
    }
}

/// A mistake in one of the files.
#[derive(Debug)]
struct Mistake {
    line: usize,
    reason: String,
}

fn parse<T: DeserializeOwned>(text: &str) -> Result<T, Mistake> {
    parse_with(text, |_| {})
}

/// Reads `text` and tells `ignored` of each key in it that `T` has not, such as
/// one of a newer version.
fn parse_with<T: DeserializeOwned>(
    text: &str,
    mut ignored: impl FnMut(String),
) -> Result<T, Mistake> {
    toml::Deserializer::parse(text)
        .and_then(|text| serde_ignored::deserialize(text, |key| ignored(key.to_string())))
        .map_err(|error| Mistake {
            line: line_at(text, error.span().map_or(0, |span| span.start)),
            reason: error.message().to_owned(),
        })
}

/// The viewers of a table, each of which is there once.
fn listed(text: &str, table: BTreeMap<String, Spanned<PublicKey>>) -> Result<Vec<Listed>, Mistake> {
    let mut viewers: Vec<Listed> = Vec::with_capacity(table.len());
    for (name, key) in table {
        let line = line_at(text, key.span().start);
        let mistake = |reason| Mistake { line, reason };
        let name = Name::new(&name).map_err(|error| mistake(error.to_string()))?;
        let key = key.into_inner();
        viewers.push(Listed { name, key, line });
    }
    // The second of two is the mistake, also when its name comes first.
    viewers.sort_by_key(|viewer| viewer.line);
    for (at, viewer) in viewers.iter().enumerate() {
        if let Some(first) = viewers[..at].iter().find(|first| first.key == viewer.key) {
            return Err(Mistake {
                line: viewer.line,
                reason: format!("{} has the same key as {}", viewer.name, first.name),
            });
        }
    }
    Ok(viewers)
}

fn line_at(text: &str, at: usize) -> usize {
    1 + text[..at].matches('\n').count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jetkvm_desktop_pairing::KeyPair;
    use std::fs;

    /// Whoever is connected can type a mistake into the settings, and would stay for
    /// good if that kept those too whom a code let in.
    #[test]
    fn a_mistake_keeps_only_those_who_came_with_the_same_list() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::in_folder(folder.path());
        let paired_file = folder.path().join("paired.toml");
        let lines = |key: &PublicKey| format!("[viewers]\nlaptop = \"{key}\"\n");
        let key = KeyPair::generate().public();
        for (came_with, other) in [
            (&store.settings, &paired_file),
            (&paired_file, &store.settings),
        ] {
            fs::write(came_with, lines(&key)).unwrap();
            fs::write(other, "").unwrap();
            let guest = store.known().guest(&key).unwrap().clone();
            let stays = || store.known().still(guest.clone()).is_some();
            assert!(stays());
            // It is in its list, or nobody can say that it is not.
            fs::write(other, "broken").unwrap();
            assert!(stays());
            fs::write(came_with, "broken").unwrap();
            assert!(stays());
            // Its list says that it is gone.
            fs::write(came_with, "").unwrap();
            assert!(!stays(), "with a mistake in {}", other.display());
            fs::write(other, "").unwrap();
            assert!(!stays());
        }
    }
}
