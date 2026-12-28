//! The service definitions the installers write.

/// A service that the program registers. Each has a unit, an agent or a task of
/// its own, so that neither of them ends with the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    /// Serves the KVM.
    Kvm,
    /// Serves viewers over the network, without a KVM.
    Direct,
}

#[cfg(target_os = "linux")]
impl Service {
    pub fn unit(self) -> &'static str {
        match self {
            Self::Kvm => "ipkvm-os-services.service",
            Self::Direct => "ipkvm-os-services-direct.service",
        }
    }

    /// The file name of the XDG autostart entry in `~/.config/autostart`.
    pub fn autostart_file(self) -> &'static str {
        match self {
            Self::Kvm => "ipkvm-os-services.desktop",
            Self::Direct => "ipkvm-os-services-direct.desktop",
        }
    }
}

#[cfg(any(target_os = "macos", test))]
impl Service {
    pub fn launchd_label(self) -> &'static str {
        match self {
            Self::Kvm => LAUNCHD_LABEL,
            Self::Direct => "com.jetkvm.os-services.direct",
        }
    }

    /// The file name of the agent in `~/Library/LaunchAgents`.
    pub fn agent_file(self) -> String {
        format!("{}.plist", self.launchd_label())
    }

    /// The service that opening the app starts, by the agents in this folder:
    /// the one for viewers where it is the only one, and else the one for the
    /// KVM. The user opens the app for a KVM, but macOS also opens it by
    /// itself, after the user allowed it to record the screen.
    pub fn of_opened_app(agents: &std::path::Path) -> Self {
        let has = |service: Self| agents.join(service.agent_file()).exists();
        if has(Self::Direct) && !has(Self::Kvm) {
            Self::Direct
        } else {
            Self::Kvm
        }
    }
}

#[cfg(windows)]
impl Service {
    /// The start of the task's name, which ends in the user's ID.
    pub fn task(self) -> &'static str {
        match self {
            Self::Kvm => "IP-KVM OS Services",
            Self::Direct => "IP-KVM OS Services Direct",
        }
    }

    /// What the task starts the program with. `--serve` alone is for a user, who
    /// wants to see what it says.
    pub fn task_arguments(self) -> &'static [&'static str] {
        match self {
            Self::Kvm => &["--run"],
            Self::Direct => &["--run", "--serve"],
        }
    }
}

#[cfg(any(not(windows), test))]
impl Service {
    /// What the program is started with.
    fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Kvm => &["--run"],
            Self::Direct => &["--serve"],
        }
    }
}

/// The systemd user unit that starts the service with the graphical session.
/// It skips system accounts, such as the display manager's login screen,
/// which would otherwise run the service before anyone logs in.
#[cfg(any(target_os = "linux", test))]
pub fn systemd_unit(service: Service, executable: &str) -> Result<String, &'static str> {
    // systemd refuses a command path that contains one of these characters,
    // with or without an escape.
    if executable.contains(|c: char| c.is_ascii_control() || matches!(c, '"' | '\'' | '\\')) {
        return Err(
            "systemd cannot start a program whose path contains a quote, a backslash or a control character",
        );
    }
    // systemd expands percent specifiers in the command path. It does not
    // expand dollar variables there, so a dollar sign stands for itself.
    let quoted = executable.replace('%', "%%");
    Ok(format!(
        "[Unit]
Description=IP-KVM OS Services
After=graphical-session.target
PartOf=graphical-session.target
ConditionUser=!@system

[Service]
ExecStart=\"{quoted}\" {arguments}
Restart=on-failure
RestartSec=2
KillMode=mixed
TimeoutStopSec=10

[Install]
WantedBy=graphical-session.target
",
        arguments = service.arguments().join(" ")
    ))
}

/// The variables of the desktop session that the service needs, which the
/// user manager does not always have.
#[cfg(target_os = "linux")]
pub const SESSION_VARIABLES: [&str; 4] = [
    "DISPLAY",
    "XAUTHORITY",
    "WAYLAND_DISPLAY",
    "XDG_SESSION_TYPE",
];

/// Has the program start the unit that is named after it.
#[cfg(target_os = "linux")]
pub const START_FLAG: &str = "--start-service";

/// The XDG autostart entry, which runs the program with these arguments at
/// login: to start the unit, or without systemd to keep the service running
/// itself (see `keeper`). GNOME and KDE also start the unit through
/// graphical-session.target, but Xfce, MATE and Cinnamon do not start that
/// target. Every desktop runs autostart entries. A window manager alone, such
/// as sway or i3, runs neither.
#[cfg(any(target_os = "linux", test))]
pub fn autostart_entry(program: &str, arguments: &str) -> Result<String, &'static str> {
    Ok(format!(
        "[Desktop Entry]
Type=Application
Name=IP-KVM OS Services
Exec={program} {arguments}
NoDisplay=true
",
        program = exec_argument(program)?
    ))
}

/// Whether a systemd unit starts this program.
#[cfg(any(target_os = "linux", test))]
pub fn unit_starts(unit: &str, program: &str) -> bool {
    let quoted = format!("\"{}\"", program.replace('%', "%%"));
    unit.lines()
        .filter_map(|line| line.strip_prefix("ExecStart="))
        .any(|command| command.starts_with(&quoted))
}

/// The file name of the applications menu entry in
/// `~/.local/share/applications`.
#[cfg(target_os = "linux")]
pub const MENU_FILE: &str = "ipkvm-os-services.desktop";

/// The applications menu entry of the installed program. Opening it starts
/// the program without arguments, which registers the service again and
/// restarts it.
#[cfg(any(target_os = "linux", test))]
pub fn menu_entry(program: &str, icon: &str) -> Result<String, &'static str> {
    let exec = exec_argument(program)?;
    if icon.contains(|c: char| c.is_ascii_control()) {
        return Err(CONTROL_CHARACTER);
    }
    Ok(format!(
        "[Desktop Entry]
Type=Application
Name=IP-KVM OS Services
Exec={exec}
Icon={icon}
Categories=Utility;
Terminal=false
",
        icon = icon.replace('\\', r"\\")
    ))
}

#[cfg(any(target_os = "linux", test))]
const CONTROL_CHARACTER: &str = "a desktop entry cannot name a path with a control character";

/// A program's path as the quoted first argument of the Exec key of a
/// desktop entry.
#[cfg(any(target_os = "linux", test))]
fn exec_argument(program: &str) -> Result<String, &'static str> {
    if program.contains(|c: char| c.is_ascii_control()) {
        return Err(CONTROL_CHARACTER);
    }
    // A desktop entry reads `\\` in a value as one backslash. In the quoted
    // argument of Exec, a backslash then escapes the characters that a shell
    // would expand, and `%%` is a percent sign.
    let mut exec = String::from("\"");
    for character in program.chars() {
        match character {
            '\\' => exec.push_str(r"\\\\"),
            '"' | '`' | '$' => {
                exec.push_str(r"\\");
                exec.push(character);
            }
            '%' => exec.push_str("%%"),
            other => exec.push(other),
        }
    }
    exec.push('"');
    Ok(exec)
}

/// The label of the agent that serves the KVM. It is upstream's, so that the
/// agent takes the place of upstream's instead of running beside it.
#[cfg(any(target_os = "macos", test))]
pub const LAUNCHD_LABEL: &str = "com.jetkvm.os-services";

/// The app's bundle identifier, as in tauri.conf.json. macOS keeps the
/// permissions for it together with the certificate that signed the app, so it
/// is not upstream's, whose app has another certificate.
#[cfg(any(target_os = "macos", test))]
const APP_IDENTIFIER: &str = "com.romnn.os-services";

/// The launchd agent that starts the service in the user's Aqua session.
/// AssociatedBundleIdentifiers names the app, so that Login Items shows it.
/// ProcessType Interactive gives it the scheduling of a foreground app,
/// which live capture needs to keep its frame rate. KeepAlive starts it again
/// however it ended: macOS quits it after the user allowed it to record the
/// screen, and an update ends it (see `update::RESTART_STATUS`). Only
/// unloading the agent ends it for good.
#[cfg(any(target_os = "macos", test))]
pub fn launchd_plist(service: Service, executable: &str, log: &str) -> String {
    let label = service.launchd_label();
    let arguments = service
        .arguments()
        .iter()
        .map(|argument| format!("<string>{argument}</string>"))
        .collect::<String>();
    let (executable, log) = (xml_escape(executable), xml_escape(log));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>AssociatedBundleIdentifiers</key><string>{APP_IDENTIFIER}</string>
  <key>ProgramArguments</key><array><string>{executable}</string>{arguments}</array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>{log}</string>
  <key>StandardOutPath</key><string>{log}</string>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
"#
    )
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_unit_quotes_the_executable() {
        for (service, arguments) in [(Service::Kvm, "--run"), (Service::Direct, "--serve")] {
            let unit = systemd_unit(service, "/opt/a b/100% $HOME ${HOME}/svc").unwrap();
            let start = r#"ExecStart="/opt/a b/100%% $HOME ${HOME}/svc""#;
            assert!(unit.contains(&format!("{start} {arguments}\n")), "{unit}");
        }
    }

    #[test]
    fn systemd_unit_refuses_a_path_that_systemd_refuses() {
        for path in [
            "/opt/a\"b/svc",
            "/opt/a'b/svc",
            "/opt/a\\b/svc",
            "/opt/a\nb/svc",
            "/opt/a\x7fb/svc",
        ] {
            assert!(systemd_unit(Service::Kvm, path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn a_unit_starts_the_program_that_its_command_names() {
        let image = "/home/u/Down loads/100% x.AppImage";
        let unit = systemd_unit(Service::Kvm, image).unwrap();
        assert!(unit_starts(&unit, image));
        assert!(!unit_starts(&unit, "/home/u/Down loads/100% x"));
        assert!(!unit_starts(&unit, "/home/u/.local/share/app/AppRun"));
    }

    #[test]
    fn the_menu_entry_quotes_the_program_for_a_desktop_entry() {
        let entry = menu_entry(
            r#"/home/a b/50% $x `y` "z" \w/AppRun"#,
            r"/home/a b/i\con.png",
        )
        .unwrap();
        assert!(
            entry.contains(r#"Exec="/home/a b/50%% \\$x \\`y\\` \\"z\\" \\\\w/AppRun""#),
            "{entry}"
        );
        assert!(entry.contains(r"Icon=/home/a b/i\\con.png"), "{entry}");
        assert!(menu_entry("/home/a\nb/AppRun", "/icon.png").is_err());
    }

    #[test]
    fn the_autostart_entry_runs_the_program() {
        let entry = autostart_entry("/home/a b/50%/AppRun", "--run").unwrap();
        assert!(
            entry.contains("\nExec=\"/home/a b/50%%/AppRun\" --run\n"),
            "{entry}"
        );
        assert!(autostart_entry("/home/a\nb/AppRun", "--run").is_err());
    }

    #[test]
    fn launchd_plist_escapes_paths() {
        let plist = launchd_plist(Service::Kvm, "/Applications/A&B.app/x", "/Users/u/<log>");
        assert!(plist.contains("<string>/Applications/A&amp;B.app/x</string>"));
        assert!(plist.contains("<string>/Users/u/&lt;log&gt;</string>"));
    }

    #[test]
    fn an_opened_app_starts_the_service_that_the_mac_has() {
        let agents = tempfile::tempdir().unwrap();
        let opened = || Service::of_opened_app(agents.path());
        assert_eq!(opened(), Service::Kvm);
        std::fs::write(agents.path().join(Service::Direct.agent_file()), "").unwrap();
        assert_eq!(opened(), Service::Direct);
        std::fs::write(agents.path().join(Service::Kvm.agent_file()), "").unwrap();
        assert_eq!(opened(), Service::Kvm);
    }

    #[test]
    fn each_service_has_an_agent_of_its_own() {
        let agent = |service| launchd_plist(service, "/x", "/log");
        let kvm = agent(Service::Kvm);
        assert!(kvm.contains("<key>Label</key><string>com.jetkvm.os-services</string>"));
        assert!(kvm.contains("<string>/x</string><string>--run</string>"));
        let direct = agent(Service::Direct);
        assert!(direct.contains("<key>Label</key><string>com.jetkvm.os-services.direct</string>"));
        assert!(direct.contains("<string>/x</string><string>--serve</string></array>"));
        // Both belong to the app.
        let app = "<key>AssociatedBundleIdentifiers</key><string>com.romnn.os-services</string>";
        assert!(kvm.contains(app) && direct.contains(app));
    }
}
