//! Installers for the platform this runs on, checked and checksummed into
//! dist/. Windows gets an NSIS installer and Linux an AppImage. For Homebrew,
//! Linux and macOS get an archive with the command `bin/ipkvm-os-services` and
//! what belongs to it (.goreleaser.yaml).

use crate::{native, notices, process, root, Result};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const PRODUCT: &str = "IP-KVM OS Services";
const EXECUTABLE: &str = "ipkvm-os-services";

pub fn package() -> Result {
    crate::build::build()?;
    let dist = root().join("dist");
    if dist.exists() {
        fs::remove_dir_all(&dist).map_err(|error| format!("could not empty dist/: {error}"))?;
    }
    fs::create_dir_all(&dist).map_err(|error| error.to_string())?;
    if cfg!(windows) {
        windows(&dist)?;
    } else if cfg!(target_os = "macos") {
        macos(&dist)?;
    } else {
        linux(&dist)?;
    }
    write_checksums(&dist)
}

/// Runs the Linux ci command in the build container defined by the
/// Dockerfile, and copies its dist/ out.
pub fn docker() -> Result {
    process::run(
        Command::new("docker")
            .args([
                "build",
                "--target",
                "dist",
                "--output",
                "type=local,dest=dist",
                ".",
            ])
            .current_dir(root()),
    )
}

fn bundle_dir() -> PathBuf {
    root().join("target").join("release").join("bundle")
}

/// The name of the notices file in each installer.
const NOTICES: &str = "THIRD_PARTY_NOTICES.md";

/// Writes the notices that tauri.conf.json bundles into the Windows
/// installer and the macOS app.
fn vcpkg_notices() -> Result {
    let installed = native::vcpkg_root().join("installed");
    notices::write(
        &root().join("target").join("notices").join(NOTICES),
        notices::Native::Vcpkg {
            installed: &installed,
            triplet: native::triplet(),
        },
    )
}

/// Runs the Tauri bundler for this format and returns the folder of what it
/// makes. The folder keeps the installers of earlier builds, so it is emptied
/// first.
fn tauri_bundle(format: &str) -> Result<PathBuf> {
    let dir = bundle_dir().join(if format == "app" { "macos" } else { format });
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    }
    let mut command = process::cargo();
    command.args(["tauri", "bundle", "--bundles", format]);
    if cfg!(windows) {
        command.arg("--no-sign");
    }
    // Tauri reads an empty variable as set, so an empty one is removed.
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    for name in [
        "APPLE_CERTIFICATE",
        "APPLE_CERTIFICATE_PASSWORD",
        "APPLE_SIGNING_IDENTITY",
    ] {
        if !set(name) {
            command.env_remove(name);
        }
    }
    if cfg!(target_os = "macos") && !set("APPLE_SIGNING_IDENTITY") {
        println!(
            "Without APPLE_SIGNING_IDENTITY, the app is signed ad hoc: macOS forgets its \
             permissions when another build replaces it"
        );
        command.env("APPLE_SIGNING_IDENTITY", "-");
    }
    // Tauri sends the app to Apple whenever these are set, even to empty
    // values.
    for name in [
        "APPLE_ID",
        "APPLE_PASSWORD",
        "APPLE_TEAM_ID",
        "APPLE_API_KEY",
        "APPLE_API_ISSUER",
        "APPLE_API_KEY_PATH",
    ] {
        command.env_remove(name);
    }
    process::run(&mut command)?;
    Ok(dir)
}

fn windows(dist: &Path) -> Result {
    vcpkg_notices()?;
    let installers = tauri_bundle("nsis")?;
    smoke_test(&mut Command::new(
        root()
            .join("target/release")
            .join(format!("{EXECUTABLE}.exe")),
    ))?;
    copy_into(dist, &only_file(&installers, "exe")?)
}

fn macos(dist: &Path) -> Result {
    vcpkg_notices()?;
    let folder = tauri_bundle("app")?;
    let app = folder.join(format!("{PRODUCT}.app"));
    check_app(&app)?;
    process::run(
        Command::new("codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&app),
    )?;
    smoke_test(&mut Command::new(
        app.join("Contents/MacOS").join(EXECUTABLE),
    ))?;
    // The command is a link into the app. Homebrew leaves such a link where the
    // app was, so it also works after Homebrew moved that.
    let bin = folder.join("bin");
    fs::create_dir(&bin).map_err(|error| format!("{}: {error}", bin.display()))?;
    process::run(
        Command::new("ln")
            .arg("-s")
            .arg(format!("../{PRODUCT}.app/Contents/MacOS/{EXECUTABLE}"))
            .arg(bin.join(EXECUTABLE)),
    )?;
    archive(
        dist,
        "app.tar.gz",
        &folder,
        &[&format!("{PRODUCT}.app"), "bin"],
    )
}

/// Packs these files of a folder into dist/, for the processor this runs on.
fn archive(dist: &Path, extension: &str, folder: &Path, files: &[&str]) -> Result {
    let name = format!(
        "{}_{}.{extension}",
        PRODUCT.replace(' ', "-"),
        std::env::consts::ARCH
    );
    process::run(
        Command::new("tar")
            .arg("-czf")
            .arg(dist.join(name))
            .arg("-C")
            .arg(folder)
            .args(files),
    )
}

/// The bundle runs as a background agent, can ask for the sound, carries the
/// configured identifier and contains the notices.
fn check_app(app: &Path) -> Result {
    if !app.join("Contents/Resources").join(NOTICES).exists() {
        return Err(format!("the app bundle lacks Contents/Resources/{NOTICES}"));
    }
    let plist = app.join("Contents/Info.plist");
    let read = |key: &str| {
        process::output(
            Command::new("plutil")
                .args(["-extract", key, "raw", "-o", "-"])
                .arg(&plist),
        )
        .map(|value| value.trim().to_owned())
    };
    if read("NSLocalNetworkUsageDescription")?.is_empty() {
        return Err("the app must explain why it needs the local network".into());
    }
    if read("LSUIElement")? != "true" {
        return Err("the app bundle must run without a Dock icon (LSUIElement)".into());
    }
    // Without a text, macOS asks nobody for this permission.
    read("NSAudioCaptureUsageDescription")?;
    let config: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(root().join("tauri.conf.json")).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    if config["identifier"].as_str() != Some(read("CFBundleIdentifier")?.as_str()) {
        return Err("the app bundle identifier differs from tauri.conf.json".into());
    }
    Ok(())
}

fn linux(dist: &Path) -> Result {
    let dir = bundle_dir().join("appimage");
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    }
    let script = root().join("packaging/linux/package.sh");
    process::run(Command::new(&script).arg("deploy"))?;
    let appdir = root().join("target").join("release").join("appdir");
    notices::write(
        &appdir.join(DOC).join(NOTICES),
        notices::Native::AppImage {
            appdir: &appdir,
            installed: &native::vcpkg_root().join("installed"),
            triplet: native::triplet(),
        },
    )?;
    process::run(Command::new(&script).arg("appimage"))?;
    let appimage = only_file(&dir, "AppImage")?;
    check_appimage(&appimage)?;
    copy_into(dist, &appimage)?;
    archive(
        dist,
        "tar.gz",
        &appdir.join("usr"),
        &["bin", "lib", "share/doc"],
    )
}

/// Where the AppImage keeps the notices.
const DOC: &str = "usr/share/doc/ipkvm-os-services";

/// The AppImage must carry the capture helper and its library at the paths
/// the sender looks in; without them the sender installs but cannot capture.
/// It must also carry the notices.
const BUNDLED: [&str; 3] = [
    "usr/lib/ipkvm-os-services/drmtap-helper",
    "usr/lib/ipkvm-os-services/libdrmtap.so.0",
    "usr/share/doc/ipkvm-os-services/THIRD_PARTY_NOTICES.md",
];

fn check_appimage(appimage: &Path) -> Result {
    let mut run = Command::new(appimage);
    run.env("APPIMAGE_EXTRACT_AND_RUN", "1");
    smoke_test(&mut run)?;
    let scratch = root().join("target").join("appimage-check");
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).map_err(|error| error.to_string())?;
    process::output(
        Command::new(appimage)
            .arg("--appimage-extract")
            .current_dir(&scratch),
    )?;
    let extracted = scratch.join("squashfs-root");
    match BUNDLED.iter().find(|file| !extracted.join(file).exists()) {
        Some(missing) => Err(format!("{} lacks {missing}", appimage.display())),
        None => Ok(()),
    }
}

/// The built program starts and rejects an unknown option with its usage.
fn smoke_test(program: &mut Command) -> Result {
    let output = program
        .args(["--invalid", "value"])
        .output()
        .map_err(|error| format!("could not run the packaged program: {error}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() || !stderr.contains("usage:") {
        return Err(format!(
            "the packaged program did not print its usage: {stderr}"
        ));
    }
    Ok(())
}

/// The one file with this extension in `dir`.
fn only_file(dir: &Path, extension: &str) -> Result<PathBuf> {
    let entries = fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let matching: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == extension))
        .collect();
    match matching.as_slice() {
        [file] => Ok(file.clone()),
        _ => Err(format!(
            "expected one .{extension} in {}, found {}",
            dir.display(),
            matching.len()
        )),
    }
}

fn copy_into(dist: &Path, file: &Path) -> Result {
    let name = file.file_name().ok_or("a file name")?;
    fs::copy(file, dist.join(name)).map_err(|error| format!("{}: {error}", file.display()))?;
    Ok(())
}

/// SHA256SUMS in the format `sha256sum --check` reads.
fn write_checksums(dist: &Path) -> Result {
    let mut names: Vec<String> = fs::read_dir(dist)
        .map_err(|error| error.to_string())?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    let mut sums = String::new();
    for name in names {
        let bytes = fs::read(dist.join(&name)).map_err(|error| error.to_string())?;
        sums.push_str(&format!("{}  {name}\n", hex(&Sha256::digest(&bytes))));
    }
    fs::write(dist.join("SHA256SUMS"), sums).map_err(|error| error.to_string())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_use_the_sha256sum_format() {
        let dist = std::env::temp_dir().join(format!("xtask-sums-{}", std::process::id()));
        fs::create_dir_all(&dist).unwrap();
        fs::write(dist.join("b.txt"), "abc").unwrap();
        fs::write(dist.join("a.txt"), "").unwrap();
        write_checksums(&dist).unwrap();
        let sums = fs::read_to_string(dist.join("SHA256SUMS")).unwrap();
        fs::remove_dir_all(&dist).unwrap();
        assert_eq!(
            sums,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  a.txt\n\
             ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  b.txt\n"
        );
    }
}
