//! The files behind a direct connection. The service and its commands write
//! those in the program's own folder, each as a whole, and never the settings
//! of the user.

use super::{settings::Settings, Guest, Identity, Known, Listed, Mistake, Unreadable};
use jetkvm_desktop_pairing::{service::PasswordRegistration, Code, KeyPair, Name, PublicKey};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};
use tempfile::NamedTempFile;
use toml::Spanned;

pub(super) const FOLDER: &str = "ipkvm-os-services";
/// What a running service locks.
const SERVICE: &str = "direct.lock";
/// What a service of version 1.1.0 or earlier locks, which knows no password.
const SERVICE_WITHOUT_PASSWORDS: &str = "service.lock";
/// How many seconds a code is valid.
pub const CODE_LASTS: u64 = 120;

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
    #[cfg(not(target_os = "macos"))]
    pub fn of_user() -> Result<Self, String> {
        let (folder, settings) = dirs::data_local_dir()
            .zip(Settings::path())
            .ok_or("the user has no home folder")?;
        Ok(Self {
            folder: folder.join(FOLDER),
            settings,
        })
    }

    #[cfg(target_os = "macos")]
    pub fn of_user() -> Result<Self, String> {
        let home = dirs::home_dir().ok_or("the user has no home folder")?;
        Ok(Self::of_mac_home(&home))
    }

    #[cfg(target_os = "macos")]
    pub fn of_mac_home(home: &Path) -> Self {
        Self {
            folder: home.join("Library/Application Support").join(FOLDER),
            settings: Settings::mac_path(home),
        }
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

    /// The key pair of this computer, which is made when there is none.
    pub fn key(&self) -> Result<Arc<KeyPair>, String> {
        let read_or_make = || -> io::Result<Arc<KeyPair>> {
            let LockedKey { _lock, identity } = self.lock_key()?;
            if let Some(identity) = identity {
                return Ok(identity.key);
            }
            let key = Arc::new(KeyPair::generate());
            let identity = Identity {
                key: key.clone(),
                password: None,
            };
            self.create_key(&identity)?;
            Ok(key)
        };
        read_or_make().map_err(|error| self.cannot_use_key(&error))
    }

    /// Reads the file `key` without making one, also as root in the folder of an
    /// account.
    pub fn identity(&self) -> Result<Identity, String> {
        read_key(&self.key_file()).map_err(|error| self.cannot_use_key(&error))
    }

    /// Asks each viewer for this password from now on, and keeps the key.
    pub fn set_password(&self, password: PasswordRegistration) -> Result<(), String> {
        let set = || {
            let LockedKey { _lock, identity } = self.lock_key()?;
            let password = Some(password);
            let Some(now) = identity else {
                let key = Arc::new(KeyPair::generate());
                return self.create_key(&Identity { key, password });
            };
            let identity = Identity { password, ..now };
            self.replace(&self.key_file(), &identity.to_text())
        };
        set().map_err(|error| self.cannot_use_key(&error))
    }

    /// Keeps only the key. Returns whether there was a password.
    pub fn remove_password(&self) -> Result<bool, String> {
        let remove = || {
            // The lock would make the folder.
            if !self.key_file().try_exists()? {
                return Ok(false);
            }
            let LockedKey { _lock, identity } = self.lock_key()?;
            let Some(protected) = identity.filter(|now| now.password.is_some()) else {
                return Ok(false);
            };
            let identity = Identity {
                password: None,
                ..protected
            };
            self.replace(&self.key_file(), &identity.to_text())?;
            Ok(true)
        };
        remove().map_err(|error| self.cannot_use_key(&error))
    }

    /// Writes the first file `key`. One that is there after all stays, as an older
    /// version does not know the lock.
    fn create_key(&self, identity: &Identity) -> io::Result<()> {
        self.fresh_file(&identity.to_text())?
            .persist_noclobber(self.key_file())?;
        self.keep_new_names();
        Ok(())
    }

    /// The content of the file `key`, which no other process changes meanwhile. A
    /// broken one is an error, so that nothing replaces it.
    fn lock_key(&self) -> io::Result<LockedKey> {
        Ok(LockedKey {
            _lock: self.lock("key.lock")?,
            identity: match read_key(&self.key_file()) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                read => Some(read?),
            },
        })
    }

    fn cannot_use_key(&self, error: &io::Error) -> String {
        format!("cannot use the key {}: {error}", self.key_file().display())
    }

    pub fn known(&self) -> Known {
        Known::new(Settings::read(&self.settings), self.paired())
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

    /// Adds a viewer that a code paired, under a name that no other one has. One that
    /// is known already keeps its entry.
    pub fn add(&self, key: PublicKey, name: &Name) -> Result<Guest, String> {
        let mut list = self.lock_paired()?;
        let known = Known::new(Settings::read(&self.settings), Ok(list.paired.clone()));
        if let Some(guest) = known.guest(&key) {
            return Ok(guest.clone());
        }
        // One in the list can have another name in the settings, and keeps its own.
        let name = super::free_name(name, |name| {
            let mut paired = list.paired.iter();
            known.called(name.as_str()).is_some() || paired.any(|viewer| viewer.name == *name)
        });
        list.paired.push(Listed {
            name: name.clone(),
            key,
            line: 0,
        });
        list.save()?;
        Ok(Guest {
            key,
            name,
            declared: None,
            paired: true,
        })
    }

    /// Removes a viewer that a code paired.
    pub fn remove(&self, key: &PublicKey) -> Result<(), String> {
        let mut list = self.lock_paired()?;
        list.paired.retain(|viewer| viewer.key != *key);
        list.save()
    }

    /// The list of the paired viewers, which no other process changes meanwhile. One
    /// that cannot be read is an error, so that nothing replaces it.
    fn lock_paired(&self) -> Result<LockedList<'_>, String> {
        let lock = self.lock("paired.lock");
        Ok(LockedList {
            store: self,
            _lock: lock.map_err(|error| self.cannot_change_paired(&error))?,
            paired: self.paired().map_err(|error| error.to_string())?,
        })
    }

    fn cannot_change_paired(&self, error: &io::Error) -> String {
        format!("cannot change {}: {error}", self.paired_file().display())
    }

    /// A file that is there only to be locked. What it stands for is replaced as a
    /// whole, so that cannot be what is locked.
    fn open_lock(&self, name: &str) -> io::Result<fs::File> {
        make_private_folder(&self.folder)?;
        let mut file = fs::File::options();
        let file = file.create(true).truncate(false).write(true);
        file.open(self.folder.join(name))
    }

    /// Keeps the other processes that ask for the same lock out until the file is
    /// closed.
    fn lock(&self, name: &str) -> io::Result<fs::File> {
        let file = self.open_lock(name)?;
        file.lock()?;
        Ok(file)
    }

    /// Lets [`Self::service_runs`] say so for as long as the file is open.
    pub fn say_that_the_service_runs(&self) -> io::Result<fs::File> {
        let file = self.open_lock(SERVICE)?;
        // Another one can run at another port.
        file.lock_shared()?;
        Ok(file)
    }

    pub fn service_runs(&self) -> bool {
        self.is_locked(SERVICE) || self.service_without_passwords_runs()
    }

    /// Whether a service runs that is too old to ask for a password.
    pub fn service_without_passwords_runs(&self) -> bool {
        self.is_locked(SERVICE_WITHOUT_PASSWORDS)
    }

    fn is_locked(&self, name: &str) -> bool {
        let file = fs::File::open(self.folder.join(name));
        file.is_ok_and(|file| matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock)))
    }

    /// Shows this code to the service, which pairs one viewer with it.
    pub fn publish(&self, code: &Code) -> Result<(), String> {
        let path = self.code_file();
        let end = unix_time() + CODE_LASTS;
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
        fs::rename(self.fresh_file(text)?.into_temp_path(), path)?;
        self.keep_new_names();
        Ok(())
    }

    /// A file with `text` that only the user can read, which is gone when it gets
    /// no other name.
    fn fresh_file(&self, text: &str) -> io::Result<NamedTempFile> {
        make_private_folder(&self.folder)?;
        let mut file = tempfile::Builder::new().make_in(&self.folder, create_private)?;
        file.write_all(text.as_bytes())?;
        // The new name can reach the disk before the content, and a power failure
        // between the two would leave an empty file.
        file.as_file().sync_all()?;
        Ok(file)
    }

    /// Has the disk keep the new names in the folder through a power failure. They
    /// count already, and some file systems cannot do this for a folder, so an error
    /// says nothing about whether the file is saved.
    #[cfg(unix)]
    fn keep_new_names(&self) {
        let _ = fs::File::open(&self.folder).and_then(|folder| folder.sync_all());
    }

    /// Windows has no such call. NTFS writes a new name to its own log.
    #[cfg(windows)]
    fn keep_new_names(&self) {}
}

/// Makes the program's own folder, for its user alone from the first moment. One
/// that is there, as an earlier version made it, is so from now on.
#[cfg(unix)]
pub fn make_private_folder(folder: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    const ITS_USER: u32 = 0o700;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(ITS_USER).create(folder)?;
    fs::set_permissions(folder, fs::Permissions::from_mode(ITS_USER))
}

/// The profile of a user is for that user, the system and administrators.
#[cfg(windows)]
pub fn make_private_folder(folder: &Path) -> io::Result<()> {
    fs::create_dir_all(folder)
}

/// The content of the file `key`, if there is one, locked for as long as this lives.
struct LockedKey {
    _lock: fs::File,
    identity: Option<Identity>,
}

/// The list of the paired viewers, locked for as long as this lives.
struct LockedList<'a> {
    store: &'a Store,
    _lock: fs::File,
    paired: Vec<Listed>,
}

impl LockedList<'_> {
    fn save(self) -> Result<(), String> {
        let viewers = self.paired.iter();
        let viewers = viewers.map(|viewer| (viewer.name.as_str(), viewer.key));
        toml::to_string(&Pairing {
            viewers: viewers.collect(),
        })
        .map_err(io::Error::other)
        .and_then(|text| self.store.replace(&self.store.paired_file(), &text))
        .map_err(|error| self.store.cannot_change_paired(&error))
    }
}

/// The seconds since 1970, as the clock of the computer says.
pub fn unix_time() -> u64 {
    let time = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    time.map_or(0, |time| time.as_secs())
}

/// Creates a file that only its user can read.
#[cfg(unix)]
fn create_private(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut options = fs::File::options();
    options.mode(0o600).create_new(true).write(true).open(path)
}

/// The same. `tempfile` itself would mark the file as one that need not reach the
/// disk, and the mark would stay.
#[cfg(windows)]
fn create_private(path: &Path) -> io::Result<fs::File> {
    fs::File::create_new(path)
}

/// Reads the key and the password that no other user of this computer can read.
fn read_key(path: &Path) -> io::Result<Identity> {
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
    Identity::parse(&io::read_to_string(file)?).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jetkvm_desktop_pairing::Password;
    use std::thread;

    #[test]
    fn reading_the_key_does_not_create_it() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::in_folder(folder.path());
        assert!(store.identity().is_err());
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 0);
        assert_eq!(
            store.key().unwrap().public(),
            store.identity().unwrap().key.public()
        );
    }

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

    fn registration(password: &str) -> PasswordRegistration {
        PasswordRegistration::new(&Password::new(password).unwrap())
    }

    #[test]
    fn the_key_stays_when_the_password_changes() {
        let (_folder, store) = in_a_new_folder();
        let key = store.key().unwrap().to_text();
        let file = || fs::read_to_string(store.key_file()).unwrap();
        let alone = file();
        let current = || store.identity().unwrap().password.map(|now| now.to_text());
        assert!(current().is_none());

        for password in ["first", "second"] {
            let new = registration(password);
            store.set_password(new.clone()).unwrap();
            assert_eq!(current(), Some(new.to_text()));
            let expected = format!("key = \"{}\"\npassword = \"{}\"\n", *key, *new.to_text());
            assert_eq!(file(), expected);
            assert_eq!(store.key().unwrap().to_text(), key);
        }
        for had_one in [true, false] {
            assert_eq!(store.remove_password(), Ok(had_one));
            assert_eq!(file(), alone);
        }
    }

    #[test]
    fn a_broken_file_with_a_password_is_never_one_without() {
        let (_folder, store) = in_a_new_folder();
        store.set_password(registration("first")).unwrap();
        let whole = fs::read_to_string(store.key_file()).unwrap();
        let (key, password) = whole.split_once('\n').unwrap();
        // What stands between the quotes.
        let [secret_key, secret] = [key, password].map(|line| line.split('"').nth(1).unwrap());
        for broken in [
            format!("{key}\n"),
            password.to_owned(),
            // The secrets where a name belongs.
            format!("{whole}{secret_key} = 1\n"),
            format!("{whole}\"{secret}\" = 1\n"),
            format!("{secret_key}\n{secret}\n"),
            format!("{key}\npassword = \"\"\n"),
            format!("{whole}later = true\n"),
            whole.replace("private_", ""),
            whole[..whole.len() - 9].to_owned(),
            String::new(),
        ] {
            fs::write(store.key_file(), &broken).unwrap();
            let Err(error) = store.identity() else {
                panic!("{broken}");
            };
            let (_, reason) = error.rsplit_once(": ").unwrap();
            let lines = [1, 2, 3].map(|line| format!("it is damaged in line {line}"));
            assert!(lines.contains(&reason.to_owned()), "{error}");
            assert!(store.key().is_err());
            assert!(store.remove_password().is_err());
            assert!(store.set_password(registration("new")).is_err());
            assert_eq!(fs::read_to_string(store.key_file()).unwrap(), broken);
        }
    }

    /// The link looks like a missing file, as one that an older version is about to
    /// write.
    #[cfg(unix)]
    #[test]
    fn a_first_key_replaces_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::in_folder(folder.path());
        std::os::unix::fs::symlink("elsewhere", store.key_file()).unwrap();
        assert!(store.key().is_err());
        let password = PasswordRegistration::new(&Password::new("secret").unwrap());
        assert!(store.set_password(password).is_err());
        assert!(store.key_file().is_symlink());
    }

    /// Somebody could otherwise connect between the key and its password.
    #[test]
    fn the_first_key_comes_with_its_password_and_none_is_made_to_remove_one() {
        let (_folder, store) = in_a_new_folder();
        assert_eq!(store.remove_password(), Ok(false));
        assert!(!store.folder.exists());
        thread::scope(|scope| {
            let setting = scope.spawn(|| store.set_password(registration("first")).unwrap());
            while !setting.is_finished() {
                assert!(store.identity().map_or(true, |now| now.password.is_some()));
            }
        });
        assert!(store.identity().unwrap().password.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn the_files_are_for_their_user_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_folder, store) = in_a_new_folder();
        // As the setup of an earlier version leaves it.
        fs::create_dir(&store.folder).unwrap();
        fs::set_permissions(&store.folder, fs::Permissions::from_mode(0o755)).unwrap();
        store.set_password(registration("first")).unwrap();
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
        assert_eq!(
            store.known().guest(&paired).unwrap().name.as_str(),
            "laptop"
        );
        assert_eq!(
            store.known().guest(&declared).unwrap().name.as_str(),
            "desk"
        );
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

    /// The settings can give a name to another viewer later.
    #[test]
    fn a_new_viewer_never_replaces_one_of_the_same_name() {
        let (_folder, store) = in_a_new_folder();
        let [phone, other, new] = [(); 3].map(|()| new_key());
        let name = Name::new("phone").unwrap();
        store.add(phone, &name).unwrap();
        // The first one has another name in the settings, so nobody shows this one.
        let line = format!("[viewers]\nmobile = \"{phone}\"\n");
        fs::write(&store.settings, line).unwrap();
        store.add(new, &name).unwrap();
        fs::write(&store.settings, format!("[viewers]\nphone = \"{other}\"\n")).unwrap();
        let known = store.known();
        let names: std::collections::BTreeSet<_> = [phone, other, new]
            .iter()
            .map(|key| known.guest(key).unwrap().name.as_str())
            .collect();
        assert_eq!(names.len(), 3, "{names:?}");
        assert_eq!(known.guest(&other).unwrap().name.as_str(), "phone");
    }

    #[cfg(windows)]
    #[test]
    fn a_file_is_none_that_windows_may_leave_in_memory() {
        use std::os::windows::fs::MetadataExt as _;
        const TEMPORARY: u32 = 0x100;
        let (_folder, store) = in_a_new_folder();
        store.key().unwrap();
        store.add(new_key(), &Name::new("laptop").unwrap()).unwrap();
        for file in [store.key_file(), store.paired_file()] {
            assert_eq!(fs::metadata(file).unwrap().file_attributes() & TEMPORARY, 0);
        }
    }

    #[test]
    fn a_broken_list_of_paired_viewers_lets_nobody_in_and_stays() {
        let (_folder, store) = in_a_new_folder();
        let laptop = new_key();
        store.add(laptop, &Name::new("laptop").unwrap()).unwrap();
        fs::write(store.paired_file(), "[viewers]\nlaptop = 1\n").unwrap();
        let known = store.known();
        assert!(known.guest(&laptop).is_none());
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
        assert!(known.guest(&declared).is_none());
        assert!(known.guest(&paired).is_some());
        assert!(known.unreadable().unwrap().told.ends_with("line 3"));
    }
}
