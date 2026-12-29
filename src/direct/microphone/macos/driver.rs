//! The driver of the microphone, which is a part of the program (`driver.cpp`).
//! It is a plug-in of the sound system, outside of the kernel. An administrator
//! installs it for all users of the Mac.

use super::{output, property, string, version, INPUT, VERSION};
use objc2_core_audio::{
    kAudioDevicePropertyDeviceUID, kAudioHardwarePropertyDefaultInputDevice,
    kAudioObjectSystemObject, kAudioObjectUnknown, AudioObjectID,
};
use std::{
    error::Error,
    ffi::CString,
    fs,
    io::{self, Write as _},
    path::Path,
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

/// Installs it, or replaces the one that is there, which comes back if macOS does not
/// load the new one.
pub fn install() -> Result<(), Box<dyn Error>> {
    let _lock = lock_folder()?;
    let staging = tempfile::tempdir_in(Path::new(FOLDER).parent().unwrap())?;
    unpack(staging.path())?;
    // Save the UID before Core Audio sees the new device. A reinstall
    // with our microphone selected keeps the original choice.
    let saved = staging.path().join("input");
    if !Path::new(DEFAULT_INPUT).try_exists()? {
        if let Some(uid) = default_input()? {
            fs::write(&saved, uid)?;
        }
    }
    let installed = Path::new(PATH);
    let prepared = staging.path().join(installed.file_name().unwrap());
    let replaces = installed.try_exists()?;
    // A previous removal can have left the driver loaded without a file.
    let restart = replaces || output() != Ok(None);
    if replaces {
        exchange(&prepared, installed)?;
    } else {
        fs::rename(&prepared, installed)?;
    }
    if let Err(error) = load(restart) {
        if replaces {
            if let Err(rollback) = exchange(&prepared, installed) {
                let saved = staging.keep();
                return Err(format!(
                    "{error}. Could not restore the driver from {}: {rollback}",
                    saved.display()
                )
                .into());
            }
            restart_the_sound_system()?;
        } else {
            fs::rename(installed, &prepared)?;
        }
        return Err(error);
    }
    if saved.try_exists()? {
        fs::rename(saved, DEFAULT_INPUT)?;
    }
    println!(
        "Choose jetkvm-desktop as the microphone. While no viewer is connected, allow IP-KVM \
         OS Services to use the microphone when a program first records. Without permission \
         or the direct service, programs hear silence. While connected, they hear only the \
         viewer, or silence when muted. After disconnecting, reopen the microphone."
    );
    Ok(())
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
    let is_loaded = || {
        let loaded = output().ok().flatten().map(version);
        loaded.is_some_and(|version| version.as_deref() == Ok(VERSION))
    };
    if !restart && wait_until(FIRST_PATIENCE, is_loaded) {
        return Ok(());
    }
    restart_the_sound_system()?;
    if !wait_until(PATIENCE, is_loaded) {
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
    if !wait_until(PATIENCE, || output() == Ok(None)) {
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
