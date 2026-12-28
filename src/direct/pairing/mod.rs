//! Whom the service lets in: the viewers whose keys stand in the user's
//! settings, and those that a code paired. ADR 38 of the viewer,
//! jetkvm-desktop, specifies the exchange, the files and the rules for them.

mod codes;
pub mod commands;
mod settings;
mod store;

pub use codes::Codes;
use jetkvm_desktop_pairing::{Name, PublicKey};
use serde::de::DeserializeOwned;
pub use settings::Settings;
use std::{collections::BTreeMap, fmt};
pub use store::Store;
use toml::Spanned;

/// A viewer in one of the lists.
#[derive(Clone, Debug)]
pub struct Listed {
    pub name: Name,
    pub key: PublicKey,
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

/// Both lists, as they are at one moment.
pub struct Known {
    pub settings: Result<Settings, Unreadable>,
    paired: Result<Vec<Listed>, Unreadable>,
}

impl Known {
    fn declared(&self) -> &[Listed] {
        self.settings
            .as_ref()
            .map_or(&[], |settings| &settings.viewers)
    }

    fn paired(&self) -> &[Listed] {
        self.paired.as_ref().map_or(&[], Vec::as_slice)
    }

    /// Each known viewer once, the ones from the settings first. The name there
    /// counts before the other one.
    fn all(&self) -> Vec<&Listed> {
        let mut all: Vec<&Listed> = self.declared().iter().collect();
        let paired = self.paired().iter();
        let declared = |key| self.declared().iter().any(|viewer| viewer.key == key);
        all.extend(paired.filter(|viewer| !declared(viewer.key)));
        all
    }

    /// What the viewer with this key is called, if it is in one of the lists.
    pub fn name_of(&self, key: &PublicKey) -> Option<&Name> {
        let mut all = self.declared().iter().chain(self.paired());
        all.find(|viewer| viewer.key == *key)
            .map(|viewer| &viewer.name)
    }

    /// The list that cannot be read, if there is one. A viewer that is in
    /// neither may then still be known.
    pub fn unreadable(&self) -> Option<&Unreadable> {
        let settings = self.settings.as_ref().err();
        settings.or(self.paired.as_ref().err())
    }

    /// `wanted`, or that with a number when another viewer has the name.
    fn free_name(&self, wanted: &Name) -> Name {
        let taken = |name: &Name| {
            let mut all = self.declared().iter().chain(self.paired());
            all.any(|viewer| viewer.name == *name)
        };
        std::iter::once(wanted.clone())
            .chain((2..).map(|number| numbered(wanted, number)))
            .find(|name| !taken(name))
            .expect("there are more numbers than viewers")
    }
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
    toml::from_str(text).map_err(|error| Mistake {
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
