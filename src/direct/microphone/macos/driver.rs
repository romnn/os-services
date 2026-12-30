//! The driver of the microphone, which is a part of the program (`driver.cpp`).
//! It is a plug-in of the sound system, outside of the kernel. An administrator
//! installs it for all users of the Mac.

use super::{device, expect_ours, model, property, string, INPUT, OUTPUT, ROOM};
use objc2_core_audio::{
    kAudioDevicePropertyDeviceUID, kAudioHardwarePropertyDefaultInputDevice,
    kAudioObjectSystemObject, kAudioObjectUnknown, AudioObjectID,
};
use std::{
    error::Error,
    ffi::CString,
    fs,
    io::{self, Write as _},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Where macOS looks for plug-ins.
const FOLDER: &str = "/Library/Audio/Plug-Ins/HAL";
/// Where it is once it is installed.
pub const PATH: &str = "/Library/Audio/Plug-Ins/HAL/jetkvm-desktop.driver";
/// Outside the signed bundle so that saving a UID leaves its signature intact.
pub(super) const DEFAULT_INPUT: &str = "/Library/Audio/jetkvm-desktop.input";
/// The plug-in as build.rs built it.
const ARCHIVE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/jetkvm-desktop.driver.tar"));
/// How long macOS has to load it by itself.
const FIRST_PATIENCE: Duration = Duration::from_secs(3);
/// How long macOS has to start its sound system again.
const PATIENCE: Duration = Duration::from_secs(30);

/// Installs it, or replaces the one that is there, leaving the Mac as it was
/// found if macOS does not load the new one.
pub fn install() -> Result<(), Box<dyn Error>> {
    let _lock = lock_folder()?;
    let staging = tempfile::tempdir_in(Path::new(FOLDER).parent().unwrap())?;
    unpack(staging.path())?;
    let installed = Path::new(PATH);
    let prepared = staging.path().join(installed.file_name().unwrap());
    let replaces = installed.try_exists()?;
    let previous = loaded_model();
    // A previous removal can have left the driver loaded without a file.
    let restart = replaces || device(OUTPUT) != Ok(None);
    let saved_input = prepare_default_input(staging.path())?;
    place(&prepared, installed, replaces)?;
    let loaded = load(restart).and_then(|()| {
        if let Some(saved) = saved_input {
            fs::rename(saved, DEFAULT_INPUT)?;
        }
        Ok(())
    });
    if let Err(err) = loaded {
        if let Err(rollback) = place(installed, &prepared, replaces) {
            let saved = staging.keep();
            return Err(format!(
                "{err}. Could not restore the driver from {}: {rollback}",
                saved.display()
            )
            .into());
        }
        restart_the_sound_system()?;
        if !wait_until(PATIENCE, || match (replaces, &previous) {
            (true, Some(model)) => loaded_model().as_ref() == Some(model),
            (true, None) => true,
            (false, _) => driver_absent(),
        }) {
            return Err(format!(
                "{err}. macOS did not reload the restored state. Restart the Mac."
            )
            .into());
        }
        return Err(err);
    }
    println!("Choose jetkvm-desktop as the microphone. Allow IP-KVM OS Services to use the real microphone when a program first records.");
    if !Path::new(DEFAULT_INPUT).try_exists()? {
        eprintln!("Select a real microphone and rerun the installer, or set [audio] microphone in config.toml.");
    }
    Ok(())
}

/// Saves the real input in staging so a failed install leaves the old choice alone.
fn prepare_default_input(staging: &Path) -> Result<Option<PathBuf>, Box<dyn Error>> {
    if Path::new(DEFAULT_INPUT).try_exists()? {
        return Ok(None);
    }
    let Some(uid) = default_input()? else {
        return Ok(None);
    };
    let saved = staging.join("input");
    fs::write(&saved, uid)?;
    fs::set_permissions(&saved, fs::Permissions::from_mode(0o644))?;
    Ok(Some(saved))
}

fn place(from: &Path, to: &Path, replaces: bool) -> io::Result<()> {
    if replaces {
        exchange(from, to)
    } else {
        fs::rename(from, to)
    }
}

fn loaded_model() -> Option<String> {
    let id = device(OUTPUT).ok().flatten()?;
    model(id).ok()
}

fn driver_absent() -> bool {
    [INPUT, OUTPUT, ROOM]
        .into_iter()
        .all(|uid| device(uid) == Ok(None))
}

fn default_input() -> Result<Option<String>, String> {
    // SAFETY: this property returns an AudioObjectID without a qualifier.
    let device = unsafe {
        property(
            kAudioObjectSystemObject as AudioObjectID,
            kAudioHardwarePropertyDefaultInputDevice,
            &(),
            kAudioObjectUnknown,
        )
    }?;
    if device == kAudioObjectUnknown {
        return Ok(None);
    }
    let uid = string(device, kAudioDevicePropertyDeviceUID)?;
    Ok((uid != INPUT).then_some(uid))
}

/// Both directories stay in place until the swap succeeds.
fn exchange(prepared: &Path, installed: &Path) -> io::Result<()> {
    let from = CString::new(prepared.as_os_str().as_encoded_bytes())?;
    let to = CString::new(installed.as_os_str().as_encoded_bytes())?;
    // SAFETY: both paths are terminated and live until the call returns.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Writes the plug-in beside its place. It comes from here and not from a file, which
/// another program of the user could replace before root reads it.
fn unpack(folder: &Path) -> Result<(), Box<dyn Error>> {
    let mut unpack = Command::new("/usr/bin/tar")
        .args(["-x", "--no-same-owner", "-f", "-", "-C"])
        .arg(folder)
        .stdin(Stdio::piped())
        .spawn()?;
    let written = unpack.stdin.take().map(|mut tar| tar.write_all(ARCHIVE));
    if !unpack.wait()?.success() {
        return Err(format!("could not write the driver in {}", folder.display()).into());
    }
    written.transpose()?;
    Ok(())
}

/// A previously loaded plug-in stays until the sound system ends.
fn load(restart: bool) -> Result<(), Box<dyn Error>> {
    let loaded = || {
        [INPUT, OUTPUT, ROOM].into_iter().all(|uid| {
            device(uid)
                .ok()
                .flatten()
                .is_some_and(|id| expect_ours(id, uid).is_ok())
        })
    };
    if !restart && wait_until(FIRST_PATIENCE, loaded) {
        return Ok(());
    }
    restart_the_sound_system()?;
    if !wait_until(PATIENCE, loaded) {
        return Err("macOS does not load the microphone".into());
    }
    Ok(())
}

pub fn uninstall() -> Result<(), Box<dyn Error>> {
    let _lock = lock_folder()?;
    if !Path::new(PATH).try_exists()? {
        return Err("the microphone is not installed".into());
    }
    fs::remove_dir_all(PATH)?;
    if Path::new(DEFAULT_INPUT).try_exists()? {
        fs::remove_file(DEFAULT_INPUT)?;
    }
    restart_the_sound_system()?;
    if !wait_until(PATIENCE, driver_absent) {
        return Err("macOS still has the microphone. Restart the Mac.".into());
    }
    println!("The microphone jetkvm-desktop is gone.");
    Ok(())
}

/// Serialize installation and removal through the check of what macOS loaded.
fn lock_folder() -> Result<fs::File, Box<dyn Error>> {
    // SAFETY: this only reads who runs the program.
    if unsafe { libc::geteuid() } != 0 {
        return Err("this takes an administrator: put `sudo` in front of the command".into());
    }
    fs::create_dir_all(FOLDER)?;
    let folder = fs::File::open(FOLDER)?;
    folder.lock()?;
    Ok(folder)
}

fn wait_until(patience: Duration, is_done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + patience;
    while !is_done() {
        if Instant::now() > deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
    true
}

/// Ends the sound system, and waits until macOS has started it again, which then has the
/// plug-ins that are there. `launchctl` cannot do it since macOS 14.4.
fn restart_the_sound_system() -> Result<(), Box<dyn Error>> {
    println!("The sound of this Mac stops for a moment.");
    let before = sound_system()?;
    let status = Command::new("/usr/bin/killall")
        .arg("coreaudiod")
        .status()?;
    // What still answers until then is the one before.
    let is_another = || matches!(sound_system(), Ok(Some(now)) if Some(now) != before);
    if !status.success() || !wait_until(PATIENCE, is_another) {
        return Err("could not restart the sound of macOS. Restart the Mac.".into());
    }
    Ok(())
}

/// The process of the sound system. None while it does not run.
fn sound_system() -> Result<Option<u32>, Box<dyn Error>> {
    let found = Command::new("/usr/bin/pgrep")
        .args(["-x", "coreaudiod"])
        .output()?;
    let process = String::from_utf8(found.stdout)?;
    Ok(process.lines().next().map(str::parse).transpose()?)
}
