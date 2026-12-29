//! An administrator builds the module once for this PipeWire. Only users
//! who install the direct service ask their sound server to load it.

use crate::direct::pairing::Settings;
use serde_json::{json, Value};
use std::{error::Error, fs, io, path::PathBuf, process::Command};

pub const CLIENT: &str = "/usr/local/libexec/ipkvm-pipewire";
const MODULE: &str = "libpipewire-module-ipkvm";

#[derive(Debug, PartialEq, Eq)]
pub enum ModuleAction {
    Install,
    Remove,
}

pub fn module(action: ModuleAction) -> Result<(), Box<dyn Error>> {
    super::linux::require_root()?;
    let folder = tempfile::tempdir()?;
    fs::write(
        folder.path().join("switch.c"),
        include_bytes!("../../packaging/linux/sound/switch.c"),
    )?;
    fs::write(
        folder.path().join("viewer.c"),
        include_bytes!("../../packaging/linux/sound/viewer.c"),
    )?;
    let status = Command::new("sh")
        .current_dir(folder.path())
        .args([
            "-c",
            include_str!("../../packaging/linux/sound/install.sh"),
            "sound",
            match action {
                ModuleAction::Install => "install",
                ModuleAction::Remove => "remove",
            },
        ])
        .status()?;
    if !status.success() {
        return Err("could not install or remove the PipeWire module".into());
    }
    Ok(())
}

fn path() -> Result<PathBuf, &'static str> {
    Ok(dirs::config_dir()
        .ok_or("no user configuration folder")?
        .join("pipewire/pipewire.conf.d/90-ipkvm.conf"))
}

pub fn enabled() -> bool {
    std::path::Path::new(CLIENT).is_file() && path().is_ok_and(|config| config.is_file())
}

pub fn disable() -> io::Result<()> {
    let path = path().map_err(io::Error::other)?;
    if path.exists() {
        fs::remove_file(path)?;
        println!("The devices go away the next time PipeWire starts.");
    }
    Ok(())
}

pub fn enable() -> Result<(), Box<dyn Error>> {
    if !std::path::Path::new(CLIENT).is_file() {
        return Ok(());
    }
    let path = path()?;
    let settings = Settings::read(&Settings::path().ok_or("no settings folder")?)
        .map_err(|error| error.to_string())?;
    // Keep the original defaults even on a reinstall with our devices selected.
    let defaults = if path.exists() {
        let config: Value = serde_json::from_slice(&fs::read(&path)?)?;
        config["context.modules"][0]["args"]["defaults"].clone()
    } else {
        let dump = Command::new("pw-dump").output()?;
        let graph: Vec<Value> = serde_json::Deserializer::from_slice(&dump.stdout)
            .into_iter()
            .next()
            .ok_or("no PipeWire graph")??;
        defaults(&graph)?
    };
    let config = configuration(&settings, defaults)?;
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&file, &config)?;
    file.persist(path)?;
    println!("You can stay signed in. Restart sound as the desktop user.");
    println!("Sound stops for a moment and you may need to restart some programs.");
    println!("systemctl --user restart pipewire pipewire-pulse wireplumber");
    println!("Then select jetkvm-desktop as both output and microphone and reconnect the viewer.");
    Ok(())
}

/// Read the session manager's choices once, before publishing our devices.
fn defaults(graph: &[Value]) -> Result<Value, &'static str> {
    let metadata = graph
        .iter()
        .find(|o| o["props"]["metadata.name"] == "default")
        .and_then(|o| o["metadata"].as_array())
        .ok_or("no default PipeWire devices")?;
    let name = |key| {
        metadata
            .iter()
            .find(|entry| entry["subject"] == 0 && entry["key"] == key)
            .and_then(|entry| entry["value"]["name"].as_str())
    };
    Ok(json!({
        "speakers": name("default.audio.sink"),
        "microphone": name("default.audio.source"),
    }))
}

fn configuration(settings: &Settings, defaults: Value) -> Result<Value, &'static str> {
    let mut args = json!({});
    for (key, configured) in [
        ("speakers", &settings.audio.speakers),
        ("microphone", &settings.audio.microphone),
    ] {
        if let Some(name) = configured.as_deref().or_else(|| defaults[key].as_str()) {
            if name.is_empty()
                || name.starts_with("ipkvm.")
                || name.ends_with(".monitor")
                || name.parse::<u32>().is_ok()
            {
                return Err("give the PipeWire node name of a real device in [audio]");
            }
            args[key] = json!(name);
        }
    }
    args["defaults"] = defaults;
    Ok(json!({"context.modules": [{
        "name": MODULE, "args": args, "flags": ["ifexists", "nofail"]
    }]}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_named_device_overrides_the_original_default() {
        let graph = [json!({"props": {"metadata.name": "default"}, "metadata": [
            {"subject": 0, "key": "default.audio.sink", "value": {"name": "speakers"}},
            {"subject": 0, "key": "default.audio.source", "value": {"name": "mic"}}
        ]})];
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.toml");
        fs::write(&path, "[audio]\nspeakers = 'headphones'").unwrap();
        let settings = Settings::read(&path).unwrap();
        let config = configuration(&settings, defaults(&graph).unwrap()).unwrap();
        let args = &config["context.modules"][0]["args"];
        assert_eq!(args["speakers"], "headphones");
        assert_eq!(args["microphone"], "mic");
        assert_eq!(args["defaults"]["speakers"], "speakers");
    }

    #[test]
    fn neither_a_monitor_nor_our_own_device_can_back_a_microphone() {
        for name in ["ipkvm.input", "ipkvm.viewer", "speakers.monitor", "42"] {
            let defaults = json!({"microphone":name});
            assert!(configuration(&Settings::default(), defaults).is_err());
        }
    }
}
