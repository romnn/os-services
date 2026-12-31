//! Who this computer is, and which password it asks for: what the file `key` has,
//! and whether a viewer that came by an earlier content of it may go on.

use super::{Mistake, Store};
use crate::direct::signaling::End;
use jetkvm_desktop_pairing::{service::PasswordRegistration, KeyPair};
use serde::{de::Error as _, Deserialize, Deserializer};
use std::{
    str::FromStr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// What the file `key` has.
pub struct Identity {
    pub key: Arc<KeyPair>,
    /// What checks the password that viewers need besides their key, if there is one.
    pub password: Option<PasswordRegistration>,
}

/// The form of the file with a password. Without one, the file is the key alone, on
/// one line.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WithPassword {
    #[serde(deserialize_with = "parsed")]
    key: KeyPair,
    #[serde(deserialize_with = "parsed")]
    password: PasswordRegistration,
}

fn parsed<'de, D: Deserializer<'de>, T: FromStr>(value: D) -> Result<T, D::Error> {
    let text = String::deserialize(value)?;
    text.parse().map_err(|_| D::Error::custom("broken"))
}

impl Identity {
    /// Reads the content of the file. The error has only the line: what a parser says
    /// can repeat a part of the secrets.
    pub fn parse(text: &str) -> Result<Self, String> {
        let damaged = |line| format!("it is damaged in line {line}");
        // The other form has a line for each field.
        if text.trim_end().lines().count() < 2 {
            return Ok(Self {
                key: text.parse().map(Arc::new).map_err(|_| damaged(1))?,
                password: None,
            });
        }
        let parsed = super::parse(text);
        let WithPassword { key, password } =
            parsed.map_err(|Mistake { line, .. }| damaged(line))?;
        Ok(Self {
            key: Arc::new(key),
            password: Some(password),
        })
    }

    pub fn to_text(&self) -> String {
        let key = self.key.to_text();
        match &self.password {
            None => key.to_string(),
            Some(password) => format!(
                "key = \"{}\"\npassword = \"{}\"\n",
                *key,
                *password.to_text()
            ),
        }
    }

    /// Whether a viewer that came by this one may go on now that the file has `now`.
    /// Each registration has random numbers of its own, so the same password set
    /// again is another one too.
    fn counts_beside(&self, now: &Self) -> Result<(), End> {
        if self.key.public() != now.key.public() {
            return Err(End::NewKey);
        }
        let text = |identity: &Self| identity.password.as_ref().map(|one| one.to_text());
        match text(now) {
            Some(password) if text(self) != Some(password.clone()) => Err(End::NewPassword),
            _ => Ok(()),
        }
    }
}

/// Decides for the whole service whether an [`Identity`] still counts.
pub struct Identities {
    store: Store,
    /// Held from reading the file until [`Self::latest`] has it, or a slow thread
    /// would bring an earlier content back.
    reading: Mutex<()>,
    /// What the file had last. None while it is missing or broken: nobody can tell then
    /// whether there is a password, so nobody gets in and nobody stays.
    latest: Mutex<Option<Arc<Identity>>>,
}

impl Identities {
    pub fn open(store: &Store) -> Result<Self, String> {
        Ok(Self {
            store: store.clone(),
            reading: Mutex::default(),
            latest: Mutex::new(Some(Arc::new(store.identity()?))),
        })
    }

    /// Who this computer is now, for a connection that begins.
    pub fn read(&self) -> Result<Arc<Identity>, End> {
        let _reading = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.store.identity();
        let mut latest = self.latest();
        *latest = match now {
            Ok(identity) => Some(Arc::new(identity)),
            Err(error) => {
                if latest.is_some() {
                    eprintln!("direct: {error}");
                }
                None
            }
        };
        latest.clone().ok_or(End::KeyUnreadable)
    }

    /// Fails when a viewer that came by `identity` may not go on, as the file is now.
    pub fn read_and_check(&self, identity: &Identity) -> Result<(), End> {
        identity.counts_beside(&*self.read()?)
    }

    /// The same as the file was when any thread last read it, for the network thread,
    /// which opens no files.
    pub fn check(&self, identity: &Identity) -> Result<(), End> {
        let latest = self.latest().clone().ok_or(End::KeyUnreadable)?;
        identity.counts_beside(&latest)
    }

    fn latest(&self) -> MutexGuard<'_, Option<Arc<Identity>>> {
        self.latest.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jetkvm_desktop_pairing::Password;
    use std::fs;

    #[test]
    fn an_identity_counts_until_the_key_or_the_password_is_another_one() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::in_folder(folder.path());
        let file = folder.path().join("key");
        store.key().unwrap();
        let identities = Identities::open(&store).unwrap();
        let with = |key: &Arc<KeyPair>, password: Option<&str>| Identity {
            key: key.clone(),
            password: password
                .map(|password| PasswordRegistration::new(&Password::new(password).unwrap())),
        };
        let [own, other] = [(); 2].map(|()| Arc::new(KeyPair::generate()));
        let [open, first, again] = [None, Some("first"), Some("first")].map(|one| with(&own, one));
        let [other_open, other_first] = [None, Some("first")].map(|one| with(&other, one));

        let (new_key, new_password) = (Err(End::NewKey), Err(End::NewPassword));
        for (came_by, now, expected) in [
            (&open, &open, Ok(())),
            (&open, &first, new_password),
            (&first, &first, Ok(())),
            (&first, &again, new_password),
            (&first, &open, Ok(())),
            (&open, &other_open, new_key),
            (&first, &other_open, new_key),
            (&first, &other_first, new_key),
        ] {
            fs::write(&file, now.to_text()).unwrap();
            assert_eq!(identities.read_and_check(came_by), expected);
            // The network thread hears the same without the file.
            assert_eq!(identities.check(came_by), expected);
        }

        fs::write(&file, "broken").unwrap();
        assert!(identities.read().is_err());
        for came_by in [&open, &first] {
            assert_eq!(identities.check(came_by), Err(End::KeyUnreadable));
        }
        fs::write(&file, first.to_text()).unwrap();
        assert_eq!(identities.read_and_check(&first), Ok(()));
        assert_eq!(identities.check(&first), Ok(()));
    }
}
