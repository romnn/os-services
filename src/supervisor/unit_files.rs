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

/// When the user's systemd starts the service for viewers.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    WithDesktop,
    /// With the computer, for an account whose systemd starts then too. It ends when
    /// the desktop comes or goes, and has to start anew each time: whoever is far
    /// away cannot do it.
    BeforeSignIn,
}

/// Has `--serve` show the sign-in screen while the user has no desktop.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
pub const BEFORE_SIGN_IN_FLAG: &str = "--before-sign-in";

/// The systemd user unit that starts the service with the graphical session.
/// It skips system accounts, such as the display manager's login screen,
/// which would otherwise run the service before anyone logs in.
#[cfg(any(target_os = "linux", test))]
pub fn systemd_unit(
    service: Service,
    start: Start,
    executable: &str,
) -> Result<String, &'static str> {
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
    let mut arguments = service.arguments().join(" ");
    let (lifetime, restart, target) = match start {
        Start::WithDesktop => (
            "After=graphical-session.target\nPartOf=graphical-session.target\n",
            "on-failure\nRestartSec=2",
            "graphical-session.target",
        ),
        Start::BeforeSignIn => {
            arguments = format!("{arguments} {BEFORE_SIGN_IN_FLAG}");
            (
                "StartLimitIntervalSec=0\n",
                "always\nRestartSec=500ms",
                "default.target",
            )
        }
    };
    Ok(format!(
        "[Unit]
Description=IP-KVM OS Services
{lifetime}ConditionUser=!@system

[Service]
ExecStart=\"{quoted}\" {arguments}
Restart={restart}
KillMode=mixed
TimeoutStopSec=10

[Install]
WantedBy={target}
"
    ))
}

/// The variables of the desktop session that the service needs, which the
/// user manager does not always have.
#[cfg(target_os = "linux")]
pub const SESSION_VARIABLES: [&str; 7] = [
    "DISPLAY",
    "XAUTHORITY",
    "WAYLAND_DISPLAY",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "XCURSOR_THEME",
    "XCURSOR_PATH",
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

#[cfg(any(target_os = "linux", test))]
impl Start {
    /// When the installed unit starts the service.
    pub fn of_unit(unit: &str) -> Self {
        let mut commands = unit
            .lines()
            .filter_map(|line| line.strip_prefix("ExecStart="));
        if commands
            .any(|command| command.split_whitespace().next_back() == Some(BEFORE_SIGN_IN_FLAG))
        {
            Self::BeforeSignIn
        } else {
            Self::WithDesktop
        }
    }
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
/// which live capture needs to keep its frame rate. KeepAlive also starts
/// the new program after an update (see `update::RESTART_STATUS`). The
/// service for viewers starts again after a clean exit too: macOS quits the
/// program after the user allowed it to record the screen.
#[cfg(any(target_os = "macos", test))]
pub fn launchd_plist(service: Service, executable: &str, log: &str) -> String {
    let label = service.launchd_label();
    let arguments = service
        .arguments()
        .iter()
        .map(|argument| format!("<string>{argument}</string>"))
        .collect::<String>();
    let (executable, log) = (xml_escape(executable), xml_escape(log));
    let keep_alive = match service {
        Service::Kvm => "<dict><key>SuccessfulExit</key><false/></dict>",
        Service::Direct => "<true/>",
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>AssociatedBundleIdentifiers</key><string>{APP_IDENTIFIER}</string>
  <key>ProgramArguments</key><array><string>{executable}</string>{arguments}</array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key>{keep_alive}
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
pub(super) const LOGIN_WINDOW_LABEL: &str = "com.jetkvm.os-services.sign-in";

#[cfg(any(target_os = "macos", test))]
pub(super) fn login_window_plist(executable: &str, user: &str) -> String {
    let (executable, serves) = (xml_escape(executable), serves(user));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LOGIN_WINDOW_LABEL}</string>
  <key>AssociatedBundleIdentifiers</key><string>{APP_IDENTIFIER}</string>
  <key>ProgramArguments</key><array>
    <string>{executable}</string><string>--serve</string>
    {serves}
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>LimitLoadToSessionType</key><string>LoginWindow</string>
  <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
"#
    )
}

/// The arguments in a [`login_window_plist`] that name the user whose viewers it lets in.
#[cfg(any(target_os = "macos", test))]
pub(super) fn serves(user: &str) -> String {
    let user = xml_escape(user);
    format!("<string>{BEFORE_SIGN_IN_FLAG}</string><string>{user}</string>")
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
            let program = "/opt/a b/100% $HOME ${HOME}/svc";
            let unit = systemd_unit(service, Start::WithDesktop, program).unwrap();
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
            let unit = systemd_unit(Service::Kvm, Start::WithDesktop, path);
            assert!(unit.is_err(), "{path:?}");
        }
    }

    /// Only the one that starts with the computer goes on after a sign-out, and starts
    /// again by itself.
    #[test]
    fn a_unit_lives_as_long_as_the_desktop_or_the_computer() {
        let unit = |start| systemd_unit(Service::Direct, start, "/x").unwrap();
        let with_desktop = unit(Start::WithDesktop);
        assert_eq!(Start::of_unit(&with_desktop), Start::WithDesktop);
        for line in [
            "PartOf=graphical-session.target",
            "Restart=on-failure",
            "WantedBy=graphical-session.target",
        ] {
            assert!(with_desktop.contains(&format!("\n{line}\n")), "{line}");
        }
        let before_sign_in = unit(Start::BeforeSignIn);
        assert_eq!(Start::of_unit(&before_sign_in), Start::BeforeSignIn);
        for line in [
            "ExecStart=\"/x\" --serve --before-sign-in",
            "Restart=always",
            "WantedBy=default.target",
        ] {
            assert!(before_sign_in.contains(&format!("\n{line}\n")), "{line}");
        }
        assert!(!before_sign_in.contains("graphical-session"));
    }

    #[test]
    fn a_unit_starts_the_program_that_its_command_names() {
        let image = "/home/u/Down loads/100% x.AppImage";
        let unit = systemd_unit(Service::Kvm, Start::WithDesktop, image).unwrap();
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
    fn the_login_window_agent_names_its_session_program_and_user() {
        let plist = login_window_plist("/Applications/A&B.app/x", "owner");
        assert!(plist.contains("<key>LimitLoadToSessionType</key><string>LoginWindow</string>"));
        assert!(
            plist.contains("<string>/Applications/A&amp;B.app/x</string><string>--serve</string>")
        );
        assert!(plist.contains("<string>--before-sign-in</string><string>owner</string>"));
        assert!(
            plist.contains("<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>")
        );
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
        // Only the one for viewers starts again after a clean exit.
        assert!(kvm.contains("<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>"));
        assert!(direct.contains("<key>KeepAlive</key><true/>"));
        // Both belong to the app.
        let app = "<key>AssociatedBundleIdentifiers</key><string>com.romnn.os-services</string>";
        assert!(kvm.contains(app) && direct.contains(app));
    }
}
