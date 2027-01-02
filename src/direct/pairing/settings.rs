//! What the user sets in `config.toml`. No program writes that file, so that a
//! dotfile manager can own it.

use super::{store::FOLDER, Listed, Mistake, Unreadable};
use jetkvm_desktop_pairing::PublicKey;
use serde::{de::Error as _, Deserialize, Deserializer};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};
use toml::Spanned;

/// The default denies everything when the file cannot be read. A missing
/// file counts as an empty one, which allows sound and the microphone.
#[derive(Debug, Default)]
pub struct Settings {
    /// Whether a viewer or a KVM can open a shell. A viewer with this
    /// permission can also restart the computer, put it to sleep or shut it down.
    pub allow_terminal: bool,
    /// Whether a viewer can get files and folders from the clipboard.
    pub allow_file_copy: bool,
    /// Whether viewers can connect from the local network, without Tailscale.
    pub reachable_from_local_network: bool,
    /// Whether a viewer can hear this computer.
    pub allow_sound: bool,
    /// Whether programs on this computer can hear the viewer.
    pub allow_microphone: bool,
    /// Whether the computer and its display sleep as usual while a viewer is
    /// connected, for `keep-awake = false`.
    pub allow_idle_sleep: bool,
    /// Whether VideoToolbox encodes with its low-latency rate control for viewers.
    #[cfg(target_os = "macos")]
    pub low_bandwidth_video: bool,
    /// The local devices behind the virtual ones.
    #[cfg(target_os = "linux")]
    pub audio: Audio,
    #[cfg(target_os = "macos")]
    pub audio: Option<Audio>,
    /// Video limits of this computer.
    pub video: Video,
    /// The viewers that the user lets in.
    pub viewers: Vec<Listed>,
    /// The keys that this version does not know, such as those of a newer one.
    unknown: Vec<String>,
}

/// Settings under `[video]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Video {
    pub direct: DirectVideo,
}

/// Optional limits for direct connections under `[video.direct]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct DirectVideo {
    #[serde(default, deserialize_with = "resolution")]
    pub resolution: Option<(usize, usize)>,
    #[serde(default, deserialize_with = "rate")]
    pub frame_rate: Option<u32>,
    #[serde(default, deserialize_with = "rate")]
    pub bitrate: Option<u32>,
}

fn resolution<'de, D: Deserializer<'de>>(d: D) -> Result<Option<(usize, usize)>, D::Error> {
    let Some(text) = Option::<String>::deserialize(d)? else {
        return Ok(None);
    };
    let side = |s: &str| {
        s.parse()
            .ok()
            .filter(|v| !s.starts_with('+') && (2..=16_384).contains(v))
    };
    text.split_once('x')
        .and_then(|(w, h)| side(w).zip(side(h)))
        .map(Some)
        .ok_or_else(|| D::Error::custom(r#"expected WIDTHxHEIGHT, such as "3840x2160""#))
}

fn rate<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    match Option::<u32>::deserialize(d)? {
        Some(n) if !(1..=1_000).contains(&n) => Err(D::Error::custom("expected 1..=1000")),
        value => Ok(value),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Audio {
    #[cfg(target_os = "linux")]
    pub speakers: Option<String>,
    pub microphone: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct Text {
    allow_terminal: bool,
    allow_file_copy: bool,
    reachable_from_local_network: bool,
    allow_sound: Option<bool>,
    allow_microphone: Option<bool>,
    keep_awake: Option<bool>,
    #[cfg(target_os = "macos")]
    low_bandwidth_video: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    audio: Audio,
    video: Video,
    viewers: BTreeMap<String, Spanned<PublicKey>>,
}

impl Settings {
    /// What the user set. Settings that cannot be read allow nothing.
    pub fn of_user() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        Self::load(&path)
    }

    /// Reports a mistake to the user and denies all permissions in that case. A
    /// key that this version does not know changes nothing.
    pub fn load(path: &Path) -> Self {
        let settings = Self::read(path).unwrap_or_else(|unreadable| {
            #[cfg(target_os = "macos")]
            eprintln!("ipkvm-os-services: the settings do not count and the real microphone stays off: {unreadable}");
            #[cfg(not(target_os = "macos"))]
            eprintln!("ipkvm-os-services: the settings do not count: {unreadable}");
            Self::default()
        });
        for key in &settings.unknown {
            eprintln!(
                "ipkvm-os-services: this version ignores the setting {key}, which it does not know"
            );
        }
        settings
    }

    /// Where the user sets it. None for a user without a home folder.
    pub fn path() -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            dirs::home_dir().as_deref().map(Self::mac_path)
        }
        #[cfg(not(target_os = "macos"))]
        dirs::config_dir().map(|folder| folder.join(FOLDER).join("config.toml"))
    }

    // The viewer uses this settings folder on macOS too.
    #[cfg(target_os = "macos")]
    pub(super) fn mac_path(home: &Path) -> PathBuf {
        home.join(".config").join(FOLDER).join("config.toml")
    }

    pub fn read(path: &Path) -> Result<Self, Unreadable> {
        let unreadable = |problem: &str, reason: &dyn std::fmt::Display| Unreadable {
            told: format!("The settings of OS Services on this computer {problem}"),
            reason: format!("{}: {reason}", path.display()),
        };
        let text = match fs::read_to_string(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            // PowerShell writes UTF-16 with `>`.
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Err(unreadable("are not saved as UTF-8", &"save it as UTF-8"));
            }
            Err(error) => return Err(unreadable("cannot be read", &error)),
            Ok(text) => text,
        };
        Self::parse(&text).map_err(|Mistake { line, reason }| {
            let place = format!("line {line}");
            unreadable(
                &format!("have a mistake in {place}"),
                &format_args!("{place}: {reason}"),
            )
        })
    }

    fn parse(text: &str) -> Result<Self, Mistake> {
        let mut unknown = Vec::new();
        let Text {
            allow_terminal,
            allow_file_copy,
            reachable_from_local_network,
            allow_sound,
            allow_microphone,
            keep_awake,
            #[cfg(target_os = "macos")]
            low_bandwidth_video,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            audio,
            video,
            viewers,
        } = super::parse_with(text, |key| unknown.push(key))?;
        Ok(Self {
            allow_terminal,
            allow_file_copy,
            reachable_from_local_network,
            allow_sound: allow_sound.unwrap_or(true),
            allow_microphone: allow_microphone.unwrap_or(true),
            allow_idle_sleep: keep_awake == Some(false),
            #[cfg(target_os = "macos")]
            low_bandwidth_video,
            #[cfg(target_os = "linux")]
            audio,
            #[cfg(target_os = "macos")]
            audio: Some(audio),
            video,
            viewers: super::listed(text, viewers)?,
            unknown,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "pair_11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo";

    #[test]
    fn only_sound_and_the_microphone_are_allowed_by_default() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.toml");
        for text in [None, Some(""), Some("[viewers]\n")] {
            if let Some(text) = text {
                fs::write(&path, text).unwrap();
            }
            let settings = Settings::read(&path).unwrap();
            assert!(settings.allow_sound && settings.allow_microphone);
            assert!(!settings.allow_terminal);
            assert!(!settings.allow_file_copy);
            assert!(!settings.reachable_from_local_network);
            assert!(settings.viewers.is_empty());
        }
    }

    #[test]
    fn only_the_user_allows_idle_sleep() {
        assert!(!Settings::default().allow_idle_sleep);
        assert!(!Settings::parse("").unwrap().allow_idle_sleep);
        let settings = Settings::parse("keep-awake = false").unwrap();
        assert!(settings.allow_idle_sleep);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn fast_video_is_the_default_and_the_mac_can_use_less_bandwidth() {
        assert!(!Settings::parse("").unwrap().low_bandwidth_video);
        assert!(
            Settings::parse("low-bandwidth-video = true")
                .unwrap()
                .low_bandwidth_video
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_local_microphone_is_independent_of_the_viewers_permission() {
        let settings =
            Settings::parse("allow-microphone = false\n[audio]\nmicrophone = 'desk-input'")
                .unwrap();
        assert!(!settings.allow_microphone);
        #[cfg(target_os = "linux")]
        let audio = settings.audio;
        #[cfg(target_os = "macos")]
        let audio = settings.audio.unwrap();
        assert_eq!(audio.microphone.as_deref(), Some("desk-input"));
        assert!(Settings::parse("[audio]\nmicrophone = 1").is_err());
    }

    #[test]
    fn says_what_is_wrong_with_a_file_in_utf_16() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.toml");
        fs::write(&path, b"\xFF\xFEa\0").unwrap();
        let unreadable = Settings::read(&path).unwrap_err();
        assert!(unreadable.told.ends_with("are not saved as UTF-8"));
        assert!(unreadable.reason.ends_with("config.toml: save it as UTF-8"));
    }

    #[test]
    fn reads_what_the_user_wrote() {
        let text = format!(
            "allow-terminal = true\n\
             allow-file-copy = true\n\
             reachable-from-local-network = true\n\n\
             [viewers]\n\
             \"my laptop\" = \"{KEY}\"\n"
        );
        let settings = Settings::parse(&text).unwrap();
        assert!(settings.allow_file_copy);
        assert!(settings.allow_terminal && settings.reachable_from_local_network);
        assert_eq!(settings.video.direct, DirectVideo::default());
        let [viewer] = &settings.viewers[..] else {
            panic!("{settings:?}");
        };
        assert_eq!(viewer.name.as_str(), "my laptop");
        assert_eq!(viewer.key.to_string(), KEY);
        assert_eq!(viewer.line, 6);
    }

    /// One mistake, and the whole file declares nobody. The viewer learns the line.
    #[test]
    fn a_mistake_names_its_line() {
        let twice = format!("[viewers]\nlaptop = \"{KEY}\"\n\ntablet = \"{KEY}\"\n");
        let private = KEY.replace("pair_", "private_pair_");
        let long = format!(
            "[viewers]\nlaptop = \"{KEY}\"\n{} = \"{KEY}\"\n",
            "x".repeat(65)
        );
        for (text, line) in [
            ("allow-terminal = true\nlaptop =\n".to_owned(), 2),
            ("allow-terminal = 1\n".to_owned(), 1),
            ("allow-sound = 'false'".to_owned(), 1),
            ("allow-microphone = 0".to_owned(), 1),
            ("[viewers]\nlaptop = \"pair_short\"\n".to_owned(), 2),
            (format!("[viewers]\nlaptop = \"{private}\"\n"), 2),
            (twice, 4),
            (long, 3),
            ("[video.direct]\nresolution = \"4K\"\n".to_owned(), 2),
            ("[video.direct]\nframe-rate = 0\n".to_owned(), 2),
            ("[video.direct]\nbitrate = 0\n".to_owned(), 2),
        ] {
            let mistake = Settings::parse(&text).unwrap_err();
            assert_eq!(mistake.line, line, "{text}: {}", mistake.reason);
        }

        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.toml");
        fs::write(&path, "\n\n\n]").unwrap();
        let unreadable = Settings::read(&path).unwrap_err();
        assert_eq!(
            unreadable.told,
            "The settings of OS Services on this computer have a mistake in line 4"
        );
    }

    /// A file for a newer version still lets its viewers in.
    #[test]
    fn a_key_of_a_newer_version_changes_nothing() {
        let text = format!(
            "allow-terminal = true\nholograms = true\n\n[smell]\nstrength = 3\n\n[video]\ndepth = 3\n\n[video.direct]\nbitrate = 50\ncodec = \"h267\"\n\n[viewers]\nlaptop = \"{KEY}\"\n"
        );
        let settings = Settings::parse(&text).unwrap();
        assert!(settings.allow_terminal);
        assert_eq!(settings.viewers[0].name.as_str(), "laptop");
        assert_eq!(settings.video.direct.bitrate, Some(50));
        assert_eq!(
            settings.unknown,
            ["holograms", "smell", "video.depth", "video.direct.codec"]
        );
    }

    /// As `Set-Content -Encoding UTF8` of Windows PowerShell writes it.
    #[test]
    fn a_mark_at_the_start_and_the_line_ends_of_windows_are_no_mistake() {
        let text = format!("\u{feff}allow-terminal = true\r\n[viewers]\r\nlaptop = '{KEY}'\r\n");
        let settings = Settings::parse(&text).unwrap();
        assert!(settings.allow_terminal);
        assert_eq!(settings.viewers[0].line, 3);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_an_empty_one() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("config.toml");
        fs::write(&path, [0xff]).unwrap();
        assert!(Settings::read(&path).is_err());
        // The folder itself is no file.
        assert!(Settings::read(folder.path()).is_err());
    }

    #[test]
    fn reads_direct_video_limits() {
        let text = "[video.direct]\nresolution = \"3840x2160\"\nframe-rate = 60\nbitrate = 100\n";
        let video = Settings::parse(text).unwrap().video.direct;
        assert_eq!(
            (video.resolution, video.frame_rate, video.bitrate),
            (Some((3840, 2160)), Some(60), Some(100))
        );
    }
}
