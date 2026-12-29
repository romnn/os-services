//! The right to show the sign-in screen, which an administrator gives to one
//! account and takes back.
//!
//! logind gives the graphics cards to whoever has the screen, and at the sign-in
//! screen that is an account of its own. To read the picture there, the service has
//! to open them too. That right counts at any time, also while somebody else is
//! signed in, so only this command gives it, after it said so.
//!
//! A record says who has the right and what the computer was like before. It is
//! there before anything changes and goes last, so both commands can go on after
//! they stopped halfway.

use super::{linux, run, unit_files::BEFORE_SIGN_IN_FLAG};
use crate::usb_access::{terminal_command, this_program};
use std::{
    error::Error,
    ffi::{c_char, CStr, CString},
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

pub const INSTALL_FLAG: &str = "--install-linux-sign-in-access";
pub const REMOVE_FLAG: &str = "--remove-linux-sign-in-access";
/// Has the service of the user who runs this start with the desktop again.
pub const WITH_DESKTOP_FLAG: &str = "--start-with-desktop";

const RECORD: &str = "/var/lib/ipkvm-os-services/sign-in.json";
/// Its one member has the right.
const GROUP: &str = "ipkvm-sign-in";
const RULE: &str = include_str!("../../packaging/linux/74-ipkvm-sign-in.rules");
const RULE_PATH: &str = "/etc/udev/rules.d/74-ipkvm-sign-in.rules";
/// Stands in the rule for the program that changes an access list.
const SETFACL: &str = "@SETFACL@";
/// Has a file for each account whose services start with the computer.
const LINGER: &str = "/var/lib/systemd/linger";
/// systemd starts no service of an account below it. Those are of programs.
const FIRST_PERSON: u32 = 1000;
const NOBODY: u32 = 65534;

/// What the command that takes the right back has to know.
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Record {
    account: String,
    /// Whether the services of the account started with the computer before.
    lingered: bool,
    /// Only a finished installation lets the service start at boot.
    #[serde(default)]
    pub(super) complete: bool,
}

impl Record {
    fn read(file: &Path) -> Result<Option<Self>, Box<dyn Error>> {
        match fs::read(file) {
            Ok(text) => serde_json::from_slice(&text)
                .map(Some)
                .map_err(|error| format!("cannot read {}: {error}", file.display()).into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("cannot read {}: {error}", file.display()).into()),
        }
    }

    /// The record for `name`: what an earlier attempt wrote, since that changed the
    /// computer already, or else how the computer is now.
    fn of(name: &str, earlier: Option<Self>, lingers: bool) -> Result<Self, String> {
        match earlier {
            None => Ok(Self {
                account: name.into(),
                lingered: lingers,
                complete: false,
            }),
            Some(earlier) if earlier.account == name => Ok(Self {
                complete: false,
                ..earlier
            }),
            Some(earlier) => Err(format!(
                "{} has the right, and only one account can; {REMOVE_FLAG} takes it back",
                earlier.account
            )),
        }
    }

    /// Leaves the old file or the new one, whatever happens meanwhile.
    fn write(&self, file: &Path) -> Result<(), Box<dyn Error>> {
        let folder = file.parent().ok_or("the record has no folder")?;
        fs::create_dir_all(folder)?;
        let mut new = tempfile::NamedTempFile::new_in(folder)?;
        new.write_all(&serde_json::to_vec(self)?)?;
        // The account looks into it too.
        let everybody = std::os::unix::fs::PermissionsExt::from_mode(0o644);
        new.as_file().set_permissions(everybody)?;
        new.as_file().sync_all()?;
        new.persist(file)?;
        Ok(fs::File::open(folder)?.sync_all()?)
    }
}

/// Gives the right to `name`, once whoever runs this has read what it means and has
/// said yes.
pub fn install(name: &str) -> Result<(), Box<dyn Error>> {
    linux::require_root()?;
    let lingers = Path::new(LINGER).join(name).exists();
    let mut record = Record::of(name, Record::read(Path::new(RECORD))?, lingers)?;
    let account = entry(name).ok_or_else(|| format!("there is no account {name}"))?;
    let setfacl = look_first(&account)?;
    let people = accounts().into_iter().filter(is_person);
    let others: Vec<String> = people
        .map(|person| person.name)
        .filter(|other| other != name)
        .collect();
    println!("{}", explanation(name, &others));
    if !says_yes()? {
        return Err("nothing was changed".into());
    }

    record.write(Path::new(RECORD))?;
    let mut give = || -> Result<(), Box<dyn Error>> {
        run("groupadd", &["-f", GROUP])?;
        run("gpasswd", &["--members", name, GROUP])?;
        let rule = RULE.replace(SETFACL, &setfacl.to_string_lossy());
        linux::install_rule(RULE_PATH, &rule)?;
        run("loginctl", &["enable-linger", name])?;
        record.complete = true;
        record.write(Path::new(RECORD))
    };
    give().map_err(|error| {
        format!("{error}; run this again, or take back what was changed with {REMOVE_FLAG}")
    })?;
    println!(
        "{name} has the right after a restart of the computer. Before that, have the service start \
         with the computer, as {name}:\n\n  ipkvm-os-services --install-service --serve \
         {BEFORE_SIGN_IN_FLAG}"
    );
    Ok(())
}

/// Finds what would stop the installation halfway, or keep the service from starting
/// before the sign-in. Returns the program that changes access lists.
fn look_first(account: &Account) -> Result<PathBuf, Box<dyn Error>> {
    let Account { name, home, .. } = account;
    if !can_have_services(account.uid) {
        return Err(
            format!("{name} is no account of a person: systemd starts nothing for it").into(),
        );
    }
    if let Some(reason) = comes_with_sign_in(name, home) {
        return Err(format!(
            "the home folder of {name} is there only after the sign-in ({reason}), and the service \
             with it"
        )
        .into());
    }
    for (group, flag) in [
        (linux::CAPTURE_GROUP, linux::CAPTURE_ACCESS_FLAG),
        (linux::INPUT_GROUP, linux::INPUT_ACCESS_FLAG),
    ] {
        if !is_in_group(account, group) {
            return Err(format!(
                "{name} may not see the screen and type yet: run this with {flag} first, and then \
                 `usermod -aG {group} {name}`"
            )
            .into());
        }
    }
    let is_known = group_id(GROUP).is_some();
    let is_local = fs::read_to_string("/etc/group")?
        .lines()
        .any(|line| line.split(':').next() == Some(GROUP));
    if is_known && !is_local {
        return Err(format!("a directory of the network has a group {GROUP} already").into());
    }
    for name in ["groupadd", "groupdel", "gpasswd", "loginctl", "udevadm"] {
        program(name).ok_or_else(|| format!("there is no program {name}"))?;
    }
    let setfacl =
        program("setfacl").ok_or("there is no program setfacl; it is in the package acl")?;
    run("udevadm", &["control", "--ping"])?;
    for folder in ["/etc", "/etc/udev/rules.d", "/var/lib"] {
        let path = CString::new(folder)?;
        // SAFETY: the path is a string that ends with a zero.
        if unsafe { libc::access(path.as_ptr(), libc::W_OK) } != 0 {
            return Err(format!("cannot write to {folder}: {}", io::Error::last_os_error()).into());
        }
    }
    Ok(setfacl)
}

/// Takes the right back, and all that came with it. It goes on after a failure and
/// keeps the record then, so that it can be run again.
pub fn remove() -> Result<(), Box<dyn Error>> {
    linux::require_root()?;
    let record = Path::new(RECORD);
    let Some(mut previous) = Record::read(record)? else {
        println!("no account has the right to the sign-in screen");
        return Ok(());
    };
    previous.complete = false;
    previous.write(record)?;
    let account = &previous.account;
    let is_there = entry(account).is_some();
    let mut left = false;
    let mut report = |what: &str, done: Result<(), String>| match done {
        Ok(()) => println!("{what}: as before"),
        Err(error) => {
            left = true;
            println!("{what}: NOT as before: {error}");
        }
    };
    // Restoring the unit needs the user's systemd, which ending linger can stop.
    if is_there {
        report("the start of the service", start_with_desktop(account));
    }
    report("the rule for the graphics cards", remove_rule());
    let lists = clear_lists();
    let cleared = lists.is_ok();
    report("the access lists of the graphics cards", lists);
    if cleared {
        report("the group", remove_group());
    }
    if is_there && !previous.lingered {
        report(
            "the start of the account's services",
            run("loginctl", &["disable-linger", account]),
        );
    }
    if left {
        return Err("something is left; run this again once that is solved".into());
    }
    fs::remove_file(record)?;
    println!("restart the computer: until then, what has the screen open can go on reading it");
    Ok(())
}

fn remove_rule() -> Result<(), String> {
    match fs::remove_file(RULE_PATH) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(format!("cannot delete {RULE_PATH}: {error}"))
        }
        _ => run("udevadm", &["control", "--reload-rules"]),
    }
}

/// The lists name the group, so they lose it before it goes.
fn clear_lists() -> Result<(), String> {
    if group_id(GROUP).is_none() {
        return Ok(());
    }
    let nodes = match fs::read_dir("/dev/dri") {
        Ok(nodes) => nodes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot read /dev/dri: {error}")),
    };
    for node in nodes {
        let path = node.map_err(|error| error.to_string())?.path();
        let path = path.to_string_lossy();
        let is_card = path.contains("/card") || path.contains("/renderD");
        if is_card {
            run("setfacl", &["-x", &format!("g:{GROUP}"), &path])?;
        }
    }
    Ok(())
}

fn remove_group() -> Result<(), String> {
    if group_id(GROUP).is_none() {
        return Ok(());
    }
    run("groupdel", &[GROUP])
}

/// Asks the account itself, as the unit is in its home folder and its systemd has
/// read it.
fn start_with_desktop(account: &str) -> Result<(), String> {
    let program = this_program().ok_or("the program has no path")?;
    let machine = format!("--machine={account}@.host");
    let program = program.to_string_lossy();
    let ask = [
        "--quiet",
        "--wait",
        "--pipe",
        "--user",
        &machine,
        &program,
        WITH_DESKTOP_FLAG,
    ];
    run("systemd-run", &ask)
}

/// An interrupted setup still needs removal, but cannot start the service.
pub(super) fn of_user() -> Result<Option<Record>, Box<dyn Error>> {
    let record = Record::read(Path::new(RECORD))?;
    Ok(record.filter(|record| own_name().as_ref() == Some(&record.account)))
}

/// The command that gives the right to this user.
pub fn install_command() -> String {
    let name = own_name().unwrap_or_else(|| "<account>".into());
    let program = this_program().unwrap_or_else(|| "ipkvm-os-services".into());
    format!("{} {name}", terminal_command(&program, INSTALL_FLAG))
}

/// Has an administrator take the right back, who types a password for it.
pub fn remove_as_root() -> Result<(), String> {
    let program = this_program().ok_or("the program has no path")?;
    println!("taking back the right to the sign-in screen, for which sudo can ask for a password");
    run("sudo", &[&program.to_string_lossy(), REMOVE_FLAG])
        .map_err(|error| format!("{error}; run: {}", terminal_command(&program, REMOVE_FLAG)))
}

fn explanation(name: &str, others: &[String]) -> String {
    let others = if others.is_empty() {
        "I found no other accounts of people on this computer.".to_owned()
    } else {
        format!("Others who have an account here: {}.", others.join(", "))
    };
    format!(
        "This lets the service of {name} show the sign-in screen, before anybody has signed in.

It allows, at any time:
- Every program that {name} runs can read the screen, whoever is signed in. It can also take
  the graphics card while nobody has it, and keep the sign-in screen from starting.
- A viewer already known to {name} can try passwords at the sign-in screen and restart
  the computer or switch it off if the screen offers that. Pairing is off there.
- The services of {name} start with the computer, and go on after a sign-out.

{others}
Accounts from a network can be missing here. Their screen can be read too.

It works after a restart only if:
- the disk and the home folder of {name} open without anybody there;
- the sign-in screen does not put the computer to sleep. Many do after some minutes; look at
  its power settings, for mains and for battery;
- nobody else stays signed in: the viewer sees nothing until they sign out;
- the sign-in screen does not run on Xorg with NVIDIA's own driver.
With several displays, only the keyboard works before the sign-in.
"
    )
}

fn says_yes() -> io::Result<bool> {
    print!("Go on? Type yes: ");
    io::stdout().flush()?;
    let mut said = String::new();
    io::stdin().read_line(&mut said)?;
    Ok(said.trim() == "yes")
}

/// Where a program is. The rule names it whole, as udev has no PATH.
fn program(name: &str) -> Option<PathBuf> {
    let folders = [
        "/usr/bin",
        "/usr/sbin",
        "/bin",
        "/sbin",
        "/run/current-system/sw/bin",
    ];
    let mut programs = folders.iter().map(|folder| Path::new(folder).join(name));
    programs.find(|program| program.exists())
}

/// Why the home folder opens only with the sign-in, for the ways that can be seen
/// from here.
fn comes_with_sign_in(name: &str, home: &Path) -> Option<&'static str> {
    if Path::new(&format!("/var/lib/systemd/home/{name}.identity")).exists() {
        return Some("systemd-homed has it");
    }
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    match file_system(&mounts, home)? {
        "ecryptfs" => Some("ecryptfs encrypts it"),
        kind if kind.starts_with("fuse.") => Some("a program of the account mounts it"),
        _ => None,
    }
}

/// The kind of the file system that has this folder. The last one that was mounted
/// at the longest path covers the others.
fn file_system<'a>(mounts: &'a str, folder: &Path) -> Option<&'a str> {
    let mounted = mounts.lines().filter_map(|mount| {
        let (place, source) = mount.split_once(" - ")?;
        let point = Path::new(place.split(' ').nth(4)?);
        let kind = source.split(' ').next()?;
        folder
            .starts_with(point)
            .then_some((point.as_os_str().len(), kind))
    });
    let (_, kind) = mounted.max_by_key(|&(length, _)| length)?;
    Some(kind)
}

struct Account {
    name: String,
    uid: u32,
    group: u32,
    home: PathBuf,
    shell: String,
}

/// Whether systemd starts services of this account, which it skips for those of
/// programs (`ConditionUser` in the unit).
fn can_have_services(uid: u32) -> bool {
    uid >= FIRST_PERSON && uid != NOBODY
}

/// Whether somebody signs in with this account, as far as its number and its shell
/// say.
fn is_person(account: &Account) -> bool {
    let signs_in = !["nologin", "false"].contains(&account.shell.rsplit('/').next().unwrap_or(""));
    can_have_services(account.uid) && signs_in
}

/// The accounts that the system lists. Those of a network can be missing.
fn accounts() -> Vec<Account> {
    let mut accounts = Vec::new();
    // SAFETY: no other thread of a command goes through the list, and each entry is
    // copied before the next one.
    unsafe {
        libc::setpwent();
        while let Some(entry) = libc::getpwent().as_ref() {
            accounts.push(Account::copy(entry));
        }
        libc::endpwent();
    }
    accounts
}

impl Account {
    /// # Safety
    ///
    /// The entry comes from the system, and nothing asked for another one since.
    unsafe fn copy(entry: &libc::passwd) -> Self {
        Self {
            name: text(entry.pw_name),
            uid: entry.pw_uid,
            group: entry.pw_gid,
            home: text(entry.pw_dir).into(),
            shell: text(entry.pw_shell),
        }
    }
}

fn entry(name: &str) -> Option<Account> {
    let name = CString::new(name).ok()?;
    // SAFETY: the entry is copied before the next call.
    unsafe {
        libc::getpwnam(name.as_ptr())
            .as_ref()
            .map(|entry| Account::copy(entry))
    }
}

fn own_name() -> Option<String> {
    // SAFETY: as above.
    unsafe { Some(text(libc::getpwuid(libc::getuid()).as_ref()?.pw_name)) }
}

fn group_id(group: &str) -> Option<u32> {
    let group = CString::new(group).ok()?;
    // SAFETY: as above.
    unsafe { Some(libc::getgrnam(group.as_ptr()).as_ref()?.gr_gid) }
}

/// Asks for the groups of the account, as a sign-in does. The members that a group
/// lists are not all of them.
fn is_in_group(account: &Account, group: &str) -> bool {
    let Some((group, name)) = group_id(group).zip(CString::new(account.name.as_str()).ok()) else {
        return false;
    };
    // No account has more on Linux.
    let mut groups = vec![0; 65536];
    let mut count = groups.len() as libc::c_int;
    // SAFETY: the list has room for `count` groups, and the call says how many there
    // are.
    let found = unsafe {
        libc::getgrouplist(
            name.as_ptr(),
            account.group,
            groups.as_mut_ptr(),
            &mut count,
        )
    };
    found >= 0 && groups[..count as usize].contains(&group)
}

/// # Safety
///
/// `text` is null or a string that ends with a zero.
unsafe fn text(text: *const c_char) -> String {
    if text.is_null() {
        return String::new();
    }
    CStr::from_ptr(text).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_says_whose_screen_it_is_about_and_what_it_does_not_know() {
        let others = ["anna".to_owned(), "ben".to_owned()];
        let text = explanation("office", &others);
        assert!(text.contains("Every program that office runs can read the screen, whoever"));
        assert!(text.contains("have an account here: anna, ben.\n"));
        assert!(explanation("office", &[]).contains("I found no other accounts"));
        assert!(text.contains("Accounts from a network can be missing"));
        assert!(text.contains("Pairing is off there."));
    }

    /// The first attempt has changed the computer already when the next one looks.
    #[test]
    fn a_second_attempt_keeps_what_the_first_one_found() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("new/sign-in.json");
        assert_eq!(Record::read(&file).unwrap(), None);
        let first = Record::of("anna", None, false).unwrap();
        first.write(&file).unwrap();

        let mut again = Record::of("anna", Record::read(&file).unwrap(), true).unwrap();
        assert!(!again.lingered);
        assert!(!again.complete);
        again.complete = true;
        again.write(&file).unwrap();
        let installed = Record::read(&file).unwrap();
        assert!(installed.as_ref().unwrap().complete);
        let retry = Record::of("anna", installed, true).unwrap();
        assert!(!retry.complete && !retry.lingered);
        let error = Record::of("ben", Some(again), true).unwrap_err();
        assert!(error.starts_with("anna has the right"), "{error}");
        assert!(Record::of("anna", None, true).unwrap().lingered);

        fs::write(&file, "nonsense").unwrap();
        assert!(Record::read(&file).is_err());
    }

    #[test]
    fn people_sign_in_and_programs_do_not() {
        let is_person = |uid, shell: &str| {
            is_person(&Account {
                name: String::new(),
                uid,
                group: uid,
                home: PathBuf::new(),
                shell: shell.to_owned(),
            })
        };
        assert!(is_person(1000, "/bin/bash"));
        // One of a directory.
        assert!(is_person(1_100_000_500, ""));
        assert!(!is_person(0, "/bin/bash"));
        assert!(!is_person(120, "/bin/bash"));
        assert!(!is_person(1001, "/usr/sbin/nologin"));
        assert!(!is_person(1001, "/bin/false"));
        assert!(!is_person(NOBODY, "/bin/sh"));
    }

    #[test]
    fn the_file_system_of_a_folder_is_the_nearest_one() {
        let mounts = "22 1 259:2 / / rw shared:1 - ext4 /dev/a rw\n\
                      30 22 0:40 / /home/anna rw - ecryptfs /home/.a rw\n\
                      31 22 0:41 / /home/ann rw shared:2 - fuse.gocryptfs b rw\n";
        let of = |folder| file_system(mounts, Path::new(folder));
        assert_eq!(of("/home/anna"), Some("ecryptfs"));
        assert_eq!(of("/home/ann/x"), Some("fuse.gocryptfs"));
        assert_eq!(of("/home/ben"), Some("ext4"));
    }

    /// The right goes to cards of the first seat alone, and to nothing else. Which
    /// seat a card has is known after `73-seat-late.rules`.
    #[test]
    fn the_rule_is_about_cards() {
        assert_eq!(RULE.matches(SETFACL).count(), 2);
        assert!(RULE.contains(&format!("-m g:{GROUP}:rw $devnode")));
        assert!(RULE.starts_with('#') && RULE.contains("SUBSYSTEM!=\"drm\", GOTO="));
        assert!(RULE_PATH > "/etc/udev/rules.d/73-seat-late.rules");
    }
}
