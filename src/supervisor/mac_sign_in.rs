//! Registers the global launchd agent that serves the macOS login window.

use super::unit_files::{login_window_plist, serves, LOGIN_WINDOW_LABEL};
use crate::direct::{self, pairing::Store};
use std::{
    error::Error,
    ffi::{CStr, CString, OsStr},
    fs, io,
    os::unix::{ffi::OsStrExt as _, fs::MetadataExt as _},
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

/// Has the copy of the app that launchd runs as root, in a new folder for each
/// installation. An administrator can replace an app in /Applications without a
/// password, and only root can replace one here.
const COPIES: &str = "/Library/PrivilegedHelperTools/com.jetkvm.os-services.sign-in";

pub const REMOVE_FLAG: &str = "--uninstall-mac-sign-in";

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Install(String),
    Uninstall,
    Serve(String),
}

impl Action {
    pub(super) fn perform(self) -> Result<(), Box<dyn Error>> {
        require_root()?;
        match self {
            Self::Install(user) => install(&user),
            Self::Uninstall => uninstall(),
            Self::Serve(user) => serve(&user),
        }
    }
}

fn install(user: &str) -> Result<(), Box<dyn Error>> {
    let Account { name, home } = Account::named(user)?;
    Store::of_mac_home(&home).identity().map_err(|error| {
        format!(
            "{error}. Sign in as {user}, run ipkvm-os-services --install-service --serve and \
                 let a viewer in first"
        )
    })?;
    let (copy, executable) = copy_app()?;
    let executable = executable.to_str().ok_or("invalid app path")?;
    let plist = copy.path().join("agent.plist");
    fs::write(&plist, login_window_plist(executable, &name))?;
    fs::rename(plist, agent())?;
    let copy = copy.keep();
    for other in fs::read_dir(COPIES)? {
        let other = other?.path();
        if other != copy {
            fs::remove_dir_all(other)?;
        }
    }
    println!(
        "In System Settings, allow IP-KVM OS Services to record the screen under Screen & System \
         Audio Recording and control the keyboard and mouse under Accessibility.\n\
         The first viewer sees the macOS screen recording prompt over the login window and clicks Allow.\n\
         With FileVault on, unlock the disk after starting the Mac before OS Services can run.\n\
         Run this again after each update of OS Services."
    );
    Ok(())
}

fn uninstall() -> Result<(), Box<dyn Error>> {
    unless_missing(fs::remove_file(agent()))?;
    unless_missing(fs::remove_dir_all(COPIES))?;
    Ok(())
}

/// Has an administrator remove the agent if it serves this user, who types a password for it.
pub fn remove_as_root() -> Result<(), Box<dyn Error>> {
    let plist = fs::read_to_string(agent()).unwrap_or_default();
    if !own_name().is_some_and(|user| plist.contains(&serves(&user))) {
        return Ok(());
    }
    let program = std::env::current_exe()?;
    println!("removing the service of the login window, for which sudo can ask for a password");
    let status = Command::new("/usr/bin/sudo")
        .args([program.as_os_str(), OsStr::new(REMOVE_FLAG)])
        .status()?;
    if status.success() {
        return Ok(());
    }
    Err(format!(
        "the login window still has its service; run: sudo \"{}\" {REMOVE_FLAG}",
        program.display()
    )
    .into())
}

fn own_name() -> Option<String> {
    // SAFETY: the account stays valid until the next lookup, and its name is copied before.
    let name = unsafe { CStr::from_ptr(libc::getpwuid(libc::getuid()).as_ref()?.pw_name) };
    name.to_str().ok().map(str::to_owned)
}

fn unless_missing(removed: io::Result<()>) -> io::Result<()> {
    removed.or_else(|error| match error.kind() {
        io::ErrorKind::NotFound => Ok(()),
        _ => Err(error),
    })
}

/// Copies the app that runs this into a new folder, and returns that and the
/// program in it. The agent runs the earlier copy until its plist names this one.
fn copy_app() -> Result<(TempDir, PathBuf), Box<dyn Error>> {
    let executable = std::env::current_exe()?.canonicalize()?;
    let app = executable
        .ancestors()
        .find(|path| path.extension() == Some(OsStr::new("app")))
        .ok_or("run this from the IP-KVM OS Services app")?;
    // Nobody but root may write to what this makes.
    // SAFETY: nothing else in this process makes files meanwhile.
    unsafe { libc::umask(0o022) };
    fs::create_dir_all(COPIES)?;
    let copy = tempfile::tempdir_in(COPIES)?;
    // Without -p, root owns the copy. -X leaves out the attributes, such as the
    // mark of a download.
    let copied = Command::new("/bin/cp")
        .arg("-RX")
        .args([app, copy.path()])
        .status()?;
    if !copied.success() {
        return Err(format!("could not copy {} to {COPIES}", app.display()).into());
    }
    let parent = app.parent().ok_or("the app has no folder")?;
    let executable = copy.path().join(executable.strip_prefix(parent)?);
    Ok((copy, executable))
}

fn serve(user: &str) -> Result<(), Box<dyn Error>> {
    let plist = agent();
    let installed = match fs::metadata(&plist) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        metadata => metadata?,
    };
    let store = Store::of_mac_home(&Account::named(user)?.home);
    let served = crate::macos::run_with_event_loop(
        || {},
        move || {
            // launchd keeps a loaded job when its plist goes. Each installation
            // writes a new file, so this run ends with the one that started it.
            direct::run_login_window(store, || {
                !fs::metadata(&plist)
                    .is_ok_and(|now| (now.dev(), now.ino()) == (installed.dev(), installed.ino()))
            })
            .map_err(|error| error.to_string())
        },
    );
    Ok(served?)
}

fn agent() -> PathBuf {
    Path::new("/Library/LaunchAgents").join(format!("{LOGIN_WINDOW_LABEL}.plist"))
}

fn require_root() -> Result<(), &'static str> {
    // SAFETY: this takes no arguments and returns the process's effective user ID.
    if unsafe { libc::geteuid() } == 0 {
        Ok(())
    } else {
        Err("run this command with sudo")
    }
}

struct Account {
    /// Its own name, also when it was looked up by another one that leads to it.
    name: String,
    home: PathBuf,
}

impl Account {
    fn named(user: &str) -> Result<Self, Box<dyn Error>> {
        let name = CString::new(user)?;
        // SAFETY: this command resolves the account on the main thread before any
        // workers start, and copies what it needs before another lookup.
        let (name, home) = unsafe {
            let account = libc::getpwnam(name.as_ptr())
                .as_ref()
                .filter(|account| account.pw_uid != 0 && !account.pw_dir.is_null())
                .ok_or_else(|| format!("no user account named {user}"))?;
            (
                CStr::from_ptr(account.pw_name).to_str()?.to_owned(),
                CStr::from_ptr(account.pw_dir).to_bytes().to_vec(),
            )
        };
        let home = Path::new(OsStr::from_bytes(&home)).to_owned();
        if !home.is_absolute() {
            return Err(format!("{user} has no absolute home directory").into());
        }
        Ok(Self { name, home })
    }
}
