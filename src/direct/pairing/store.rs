//! The files behind a direct connection. The service and its commands write
//! those in the program's own folder, each as a whole, and never the settings
//! of the user.

use super::{settings::Settings, Known, Listed, Mistake, Unreadable};
use jetkvm_desktop_pairing::{Code, KeyPair, Name, PublicKey};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tempfile::NamedTempFile;
use toml::Spanned;

const FOLDER: &str = "ipkvm-os-services";
/// How long a code is valid.
pub const CODE_LASTS: Duration = Duration::from_secs(120);

/// Where the files are.
#[derive(Clone)]
pub struct Store {
    /// The program's own folder. It is for its user alone.
    pub folder: PathBuf,
    pub settings: PathBuf,
}

/// The file `paired.toml`.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Paired {
    viewers: BTreeMap<String, Spanned<PublicKey>>,
}

/// The same, to write it.
#[derive(Serialize)]
struct Pairing<'a> {
    viewers: BTreeMap<&'a str, PublicKey>,
}

impl Store {
    pub fn of_user() -> Result<Self, String> {
        // A Mac's own folder for settings is hidden from people, and the viewer
        // reads its settings here too.
        let settings = if cfg!(target_os = "macos") {
            dirs::home_dir().map(|home| home.join(".config"))
        } else {
            dirs::config_dir()
        };
        let (folder, settings) = dirs::data_local_dir()
            .zip(settings)
            .ok_or("the user has no home folder")?;
        Ok(Self {
            folder: folder.join(FOLDER),
            settings: settings.join(FOLDER).join("config.toml"),
        })
    }

    /// All files in one folder, for a test.
    #[cfg(test)]
    pub fn in_folder(folder: &Path) -> Self {
        Self {
            folder: folder.to_owned(),
            settings: folder.join("config.toml"),
        }
    }

    fn key_file(&self) -> PathBuf {
        self.folder.join("key")
    }

    fn code_file(&self) -> PathBuf {
        self.folder.join("code")
    }

    fn paired_file(&self) -> PathBuf {
        self.folder.join("paired.toml")
    }

    fn service_file(&self) -> PathBuf {
        self.folder.join("service.lock")
    }

    /// The key pair of this computer, which is made when there is none.
    pub fn key(&self) -> Result<KeyPair, String> {
        let path = self.key_file();
        self.read_or_make_key(&path)
            .map_err(|error| format!("cannot use the key {}: {error}", path.display()))
    }

    fn read_or_make_key(&self, path: &Path) -> io::Result<KeyPair> {
        match read_key(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            read => return read,
        }
        let pair = KeyPair::generate();
        match self.fresh_file(&pair.to_text())?.persist_noclobber(path) {
            Ok(_) => Ok(pair),
            // Another process was faster, and its key counts.
            Err(failed) if failed.error.kind() == io::ErrorKind::AlreadyExists => read_key(path),
            Err(failed) => Err(failed.error),
        }
    }

    pub fn known(&self) -> Known {
        Known {
            settings: Settings::read(&self.settings),
            paired: self.paired(),
        }
    }

    /// The viewers that a code paired.
    fn paired(&self) -> Result<Vec<Listed>, Unreadable> {
        let path = self.paired_file();
        let unreadable = |reason: String| Unreadable {
            told: "The list of paired viewers on this computer cannot be read".into(),
            reason: format!("{}: {reason}", path.display()),
        };
        let text = match fs::read_to_string(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            text => text.map_err(|error| unreadable(error.to_string()))?,
        };
        super::parse(&text)
            .and_then(|Paired { viewers }| super::listed(&text, viewers))
            .map_err(|Mistake { line, reason }| unreadable(format!("line {line}: {reason}")))
    }

    /// Adds a viewer that a code paired, under a name that no other one has. One
    /// that is known already keeps its entry.
    pub fn add(&self, key: PublicKey, name: &Name) -> Result<(), String> {
        self.change_paired(|known, paired| {
            if known.name_of(&key).is_none() {
                let name = known.free_name(name);
                paired.push(Listed { name, key, line: 0 });
            }
        })
    }

    /// Changes the list in one step for all processes. One that cannot be read is
    /// never replaced.
    pub fn change_paired<T>(
        &self,
        change: impl FnOnce(&Known, &mut Vec<Listed>) -> T,
    ) -> Result<T, String> {
        let path = self.paired_file();
        let failed = |error: io::Error| format!("cannot change {}: {error}", path.display());
        self.make_folder().map_err(failed)?;
        // The list itself is replaced, so it cannot be what is locked. The lock
        // ends with the file.
        let mut lock = fs::File::options();
        let lock = lock.create(true).truncate(false).write(true);
        let lock = lock.open(self.folder.join("paired.lock")).map_err(failed)?;
        lock.lock().map_err(failed)?;
        let known = self.known();
        let mut paired = match &known.paired {
            Ok(paired) => paired.clone(),
            Err(unreadable) => return Err(unreadable.to_string()),
        };
        let count = paired.len();
        let changed = change(&known, &mut paired);
        if paired.len() != count {
            let viewers = paired
                .iter()
                .map(|viewer| (viewer.name.as_str(), viewer.key));
            let text = toml::to_string(&Pairing {
                viewers: viewers.collect(),
            })
            .map_err(|error| failed(io::Error::other(error)))?;
            self.replace(&path, &text).map_err(failed)?;
        }
        Ok(changed)
    }

    /// Lets [`Self::service_runs`] say so for as long as the file is open.
    pub fn say_that_the_service_runs(&self) -> io::Result<fs::File> {
        self.make_folder()?;
        let mut file = fs::File::options();
        let file = file.create(true).truncate(false).write(true);
        let file = file.open(self.service_file())?;
        // Another one can run at another port.
        file.lock_shared()?;
        Ok(file)
    }

    pub fn service_runs(&self) -> bool {
        let file = fs::File::open(self.service_file());
        file.is_ok_and(|file| matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock)))
    }

    /// Shows this code to the service, which pairs one viewer with it.
    pub fn publish(&self, code: &Code) -> Result<(), String> {
        let path = self.code_file();
        let end = (SystemTime::now() + CODE_LASTS)
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        self.replace(&path, &format!("{} {end}\n", code.as_str()))
            .map_err(|error| format!("cannot write {}: {error}", path.display()))
    }

    /// The file with the last code that was shown, if there is one.
    pub fn code(&self) -> Option<String> {
        fs::read_to_string(self.code_file()).ok()
    }

    /// Puts `text` in the place of the file at once.
    fn replace(&self, path: &Path, text: &str) -> io::Result<()> {
        // Windows lets the standard library replace a file that a process reads
        // at this moment, and not the function of `tempfile`.
        fs::rename(self.fresh_file(text)?.into_temp_path(), path)
    }

    /// A file with `text` that only the user can read, which is gone when it gets
    /// no other name.
    fn fresh_file(&self, text: &str) -> io::Result<NamedTempFile> {
        self.make_folder()?;
        let mut file = NamedTempFile::new_in(&self.folder)?;
        file.write_all(text.as_bytes())?;
        // The new name can reach the disk before the content, and a power failure
        // between the two would leave an empty file.
        file.as_file().sync_all()?;
        Ok(file)
    }

    /// The setup of an `AppImage` makes the same folder, for all to read.
    #[cfg(unix)]
    fn make_folder(&self) -> io::Result<()> {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        const ITS_USER: u32 = 0o700;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(ITS_USER)
            .create(&self.folder)?;
        fs::set_permissions(&self.folder, fs::Permissions::from_mode(ITS_USER))
    }

    /// The profile of a user is for that user, the system and administrators.
    #[cfg(windows)]
    fn make_folder(&self) -> io::Result<()> {
        fs::create_dir_all(&self.folder)
    }
}

/// Reads a key that no other user of this computer can read.
fn read_key(path: &Path) -> io::Result<KeyPair> {
    let file = fs::File::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "other users of this computer can read it; delete it for a new one, or run \
                 `chmod 600` on it if nobody has",
            ));
        }
    }
    io::read_to_string(file)?.parse().map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn in_a_new_folder() -> (tempfile::TempDir, Store) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::in_folder(&folder.path().join("own"));
        (folder, store)
    }

    fn new_key() -> PublicKey {
        KeyPair::generate().public()
    }

    #[test]
    fn a_key_is_made_once_and_a_broken_one_stays() {
        let (_folder, store) = in_a_new_folder();
        // Processes that all find none agree on one.
        let keys = thread::scope(|scope| {
            let made = [0; 8].map(|_| scope.spawn(|| store.key().unwrap().public()));
            made.map(|key| key.join().unwrap())
        });
        assert!(keys.iter().all(|key| *key == keys[0]));
        assert_eq!(store.key().unwrap().public(), keys[0]);

        fs::write(store.key_file(), "private_pair_").unwrap();
        assert!(store.key().is_err());
        assert_eq!(fs::read(store.key_file()).unwrap(), b"private_pair_");
    }

    #[cfg(unix)]
    #[test]
    fn the_files_are_for_their_user_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_folder, store) = in_a_new_folder();
        // As the setup of an AppImage leaves it.
        fs::create_dir(&store.folder).unwrap();
        fs::set_permissions(&store.folder, fs::Permissions::from_mode(0o755)).unwrap();
        store.key().unwrap();
        store.publish(&Code::random()).unwrap();
        store.add(new_key(), &Name::new("laptop").unwrap()).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&store.folder), 0o700);
        for file in [store.key_file(), store.code_file(), store.paired_file()] {
            assert_eq!(mode(&file), 0o600, "{}", file.display());
        }

        for others in [0o640, 0o604] {
            fs::set_permissions(store.key_file(), fs::Permissions::from_mode(others)).unwrap();
            assert!(store.key().unwrap_err().contains("other users"));
        }
    }

    #[test]
    fn processes_that_pair_at_once_lose_nobody() {
        let (_folder, store) = in_a_new_folder();
        let laptop = Name::new("laptop").unwrap();
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| store.add(new_key(), &laptop).unwrap());
            }
        });
        let paired = store.paired().unwrap();
        let mut names: Vec<_> = paired.iter().map(|viewer| viewer.name.as_str()).collect();
        names.sort_unstable();
        let numbered = (2..=8).map(|number| format!("laptop {number}"));
        let expected: Vec<_> = std::iter::once("laptop".to_owned())
            .chain(numbered)
            .collect();
        assert_eq!(names, expected);
    }

    #[test]
    fn a_service_is_known_to_run_until_it_ends() {
        let (_folder, store) = in_a_new_folder();
        assert!(!store.service_runs());
        let services = [(); 2].map(|()| store.say_that_the_service_runs().unwrap());
        for _service in services {
            assert!(store.service_runs());
        }
        assert!(!store.service_runs());
    }

    #[test]
    fn a_viewer_that_pairs_again_keeps_its_entry() {
        let (_folder, store) = in_a_new_folder();
        let [paired, declared] = [new_key(), new_key()];
        fs::create_dir(&store.folder).unwrap();
        fs::write(
            &store.settings,
            format!("[viewers]\ndesk = \"{declared}\"\n"),
        )
        .unwrap();
        for name in ["laptop", "another"] {
            for key in [paired, declared] {
                store.add(key, &Name::new(name).unwrap()).unwrap();
            }
        }
        let list = store.paired().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(store.known().name_of(&paired).unwrap().as_str(), "laptop");
        assert_eq!(store.known().name_of(&declared).unwrap().as_str(), "desk");
    }

    #[test]
    fn a_long_name_gets_its_number_too() {
        let (_folder, store) = in_a_new_folder();
        // 64 bytes, of which the last two are one character.
        let long = Name::new(&format!("{}ü", "x".repeat(62))).unwrap();
        for _ in 0..2 {
            store.add(new_key(), &long).unwrap();
        }
        let numbered = &store.paired().unwrap()[0].name;
        assert_eq!(numbered.as_str(), format!("{} 2", "x".repeat(62)));
    }

    #[test]
    fn a_broken_list_of_paired_viewers_lets_nobody_in_and_stays() {
        let (_folder, store) = in_a_new_folder();
        let laptop = new_key();
        store.add(laptop, &Name::new("laptop").unwrap()).unwrap();
        fs::write(store.paired_file(), "[viewers]\nlaptop = 1\n").unwrap();
        let known = store.known();
        assert_eq!(known.name_of(&laptop), None);
        assert!(known.unreadable().is_some());
        assert!(store.add(new_key(), &Name::new("tablet").unwrap()).is_err());
        let left = fs::read_to_string(store.paired_file()).unwrap();
        assert_eq!(left, "[viewers]\nlaptop = 1\n");
    }

    /// Nobody whom a code paired is shut out by the user's mistake.
    #[test]
    fn a_mistake_in_the_settings_declares_nobody_and_forgets_nobody() {
        let (_folder, store) = in_a_new_folder();
        let [paired, declared] = [new_key(), new_key()];
        store.add(paired, &Name::new("tablet").unwrap()).unwrap();
        let settings = format!("[viewers]\ndesk = \"{declared}\"\nlaptop =\n");
        fs::write(&store.settings, settings).unwrap();
        let known = store.known();
        assert_eq!(known.name_of(&declared), None);
        assert!(known.name_of(&paired).is_some());
        assert!(known.unreadable().unwrap().told.ends_with("line 3"));
    }
}
