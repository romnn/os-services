//! How the sender runs under the operating system. The sender runs in the
//! desktop user's session, started by the OS: a systemd user unit on Linux,
//! a launchd agent on macOS, and a scheduled task on Windows. The OS owns
//! startup, restart and logs; the KVM owns every streaming and access
//! setting. A Linux computer without systemd has no such service manager,
//! and `keeper` does those jobs there. Task Scheduler does not start a
//! failed program again, so on Windows the sender's own program does that
//! job (see `windows::keep`).
//!
//! The OS starts the sender with `--run`. Without arguments, the sender is
//! the app a user opens from a file manager, shortcut or menu: it registers
//! and starts the service, tells the user, and exits.
//!
//! A sender that is asked to stop ends its session with session.close, so
//! the KVM drops the session at once. On Linux and macOS the service manager
//! asks with a signal. Windows has no signal for a program without a
//! console; `windows` holds what replaces it, and `--stop` asks from the
//! command line.

#[cfg(all(windows, target_arch = "x86_64"))]
mod authenticode;
#[cfg(windows)]
pub mod console;
#[cfg(target_os = "linux")]
mod desktop;
#[cfg(target_os = "linux")]
mod installed;
#[cfg(target_os = "linux")]
pub mod keeper;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
mod mac_sign_in;
#[cfg(target_os = "linux")]
mod publisher;
#[cfg(target_os = "linux")]
mod sign_in;
mod unit_files;
pub mod update;
#[cfg(windows)]
pub mod windows;

#[cfg(target_os = "macos")]
use crate::direct::microphone::driver;
use crate::{
    approval::PinStore,
    direct::pairing::commands::{self, AfterSetup},
    protocol::Fingerprint,
};
use std::{
    error::Error,
    ffi::OsString,
    path::{Path, PathBuf},
};
pub use unit_files::Service;

#[cfg(target_os = "macos")]
const USAGE: &str = "usage: ipkvm-os-services [--run | \
                     --serve [<address:port>] | \
                     --install-service [--serve] | \
                     --uninstall-service [--serve] | \
                     --install-mac-sign-in <user> | --uninstall-mac-sign-in | \
                     --install-microphone | --uninstall-microphone | \
                     --pair | --print-key | --list-viewers | --forget-viewer <name> | \
                     --set-password | --remove-password | \
                     --approve-kvm <fingerprint> | --forget-kvm <fingerprint> | --version]";
#[cfg(target_os = "linux")]
const USAGE: &str = "usage: ipkvm-os-services [--run | \
                     --serve [<address:port>] | \
                     --install-service [--serve] | \
                     --uninstall-service [--serve] | \
                     --pair | --print-key | --list-viewers | --forget-viewer <name> | \
                     --set-password | --remove-password | \
                     --approve-kvm <fingerprint> | --forget-kvm <fingerprint> | --version]";
#[cfg(windows)]
const USAGE: &str = "usage: ipkvm-os-services [--run | --stop [--serve] | \
                     --serve [<address:port>] | \
                     --install-service [--serve] | \
                     --uninstall-service [--serve] | \
                     --pair | --print-key | --list-viewers | --forget-viewer <name> | \
                     --set-password | --remove-password | \
                     --approve-kvm <fingerprint> | --forget-kvm <fingerprint> | --version]";

/// Prints the version. An update on Linux and on macOS runs the new program
/// with this flag to see that it starts (see `update::start`).
pub const VERSION_FLAG: &str = "--version";

/// What the user sees after opening the app.
const OPENED: &str = "IP-KVM OS Services is running, and starts each time you sign in.";

/// What this invocation does.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Register and start the service, and show the user the result.
    Open,
    /// Serve the KVM until stopped. The registered service runs this.
    Run,
    /// Serve a viewer over the network, without a KVM, until stopped.
    Serve {
        /// None for this computer's address in its tailnet.
        address: Option<std::net::SocketAddr>,
    },
    /// Do the same from the start of the computer on: show the sign-in screen while
    /// the user has no desktop.
    #[cfg(target_os = "linux")]
    ServeBeforeSignIn,
    /// Do the same as the registered service, which writes to its log.
    #[cfg(windows)]
    RunDirect,
    /// Ask this user's running service to end its session and exit, and wait
    /// until it has. The registration stays, so the service starts again at
    /// the next sign-in.
    #[cfg(windows)]
    Stop(Service),
    /// Register and start the service without a message; for installers.
    InstallService,
    UninstallService,
    /// Register and start the service that serves viewers over the network,
    /// beside or without the one that serves the KVM.
    InstallDirectService,
    /// Register it to start with the computer, before anybody has signed in.
    #[cfg(target_os = "linux")]
    InstallBeforeSignIn,
    /// Install, remove or run the macOS login-window agent. Needs root.
    #[cfg(target_os = "macos")]
    MacSignIn(mac_sign_in::Action),
    UninstallDirectService,
    /// Install the driver through which programs hear a viewer. Needs root.
    #[cfg(target_os = "macos")]
    InstallMicrophone,
    #[cfg(target_os = "macos")]
    UninstallMicrophone,
    /// Show a code that lets one viewer in.
    Pair,
    /// Print the key that viewers know this computer by.
    PrintKey,
    ListViewers,
    /// Remove a viewer that a code let in.
    ForgetViewer(String),
    /// Ask for the password that viewers need besides their key.
    SetPassword,
    RemovePassword,
    /// Start this unit for the desktop that the user signed in to. The
    /// autostart entry runs this.
    #[cfg(target_os = "linux")]
    StartService(String),
    /// Print the version.
    Version,
    /// Add a KVM to the user's approved list.
    ApproveKvm(Fingerprint),
    /// Remove a KVM from the user's approved list.
    ForgetKvm(Fingerprint),
    /// Show the approval dialog with this text; the service runs it as a
    /// separate process.
    #[cfg(windows)]
    ApprovalDialog(String),
    /// Install the udev rule that lets desktop users open the KVM. Needs
    /// root.
    #[cfg(target_os = "linux")]
    InstallUsbAccess,
    /// Install the capture helper and its group. Needs root.
    #[cfg(target_os = "linux")]
    InstallCaptureAccess,
    /// Both installs, and the capture group for the user who ran pkexec or
    /// sudo. Needs root.
    #[cfg(target_os = "linux")]
    InstallAccess,
    /// Install the udev rule that lets the input group enter keyboard and
    /// mouse input, and add the user who ran sudo to it. Needs root.
    #[cfg(target_os = "linux")]
    InstallInputAccess,
    /// Give this account the right to show the sign-in screen. Needs root, and
    /// asks first.
    #[cfg(target_os = "linux")]
    InstallSignInAccess(String),
    /// Take that right back. Needs root.
    #[cfg(target_os = "linux")]
    RemoveSignInAccess,
    /// Have the service of this user start with the desktop again, as part of that.
    #[cfg(target_os = "linux")]
    StartWithDesktop,
}

impl Action {
    /// The action for the arguments after the program name.
    pub fn from_args(args: &[OsString]) -> Result<Self, String> {
        let args = args.iter().map(|arg| arg.to_str().unwrap_or_default());
        match args.collect::<Vec<_>>()[..] {
            [] => Ok(Self::Open),
            ["--run"] => Ok(Self::Run),
            #[cfg(windows)]
            ["--run", "--serve"] => Ok(Self::RunDirect),
            ["--serve"] => Ok(Self::Serve { address: None }),
            ["--serve", address] if !address.starts_with("--") => match address.parse() {
                Ok(address) => Ok(Self::Serve {
                    address: Some(address),
                }),
                Err(_) => Err(format!("{address} is not an address and a port")),
            },
            #[cfg(target_os = "linux")]
            ["--serve", unit_files::BEFORE_SIGN_IN_FLAG] => Ok(Self::ServeBeforeSignIn),
            #[cfg(target_os = "macos")]
            ["--serve", unit_files::BEFORE_SIGN_IN_FLAG, user] => {
                Ok(Self::MacSignIn(mac_sign_in::Action::Serve(user.into())))
            }
            #[cfg(target_os = "linux")]
            ["--install-service", "--serve", unit_files::BEFORE_SIGN_IN_FLAG] => {
                Ok(Self::InstallBeforeSignIn)
            }
            [VERSION_FLAG] => Ok(Self::Version),
            #[cfg(windows)]
            ["--stop"] => Ok(Self::Stop(Service::Kvm)),
            #[cfg(windows)]
            ["--stop", "--serve"] => Ok(Self::Stop(Service::Direct)),
            ["--approve-kvm", kvm] => Ok(Self::ApproveKvm(Fingerprint::parse(kvm)?)),
            ["--forget-kvm", kvm] => Ok(Self::ForgetKvm(Fingerprint::parse(kvm)?)),
            #[cfg(windows)]
            ["--approval-dialog", text] => Ok(Self::ApprovalDialog(text.into())),
            ["--install-service"] => Ok(Self::InstallService),
            ["--uninstall-service"] => Ok(Self::UninstallService),
            ["--install-service", "--serve"] => Ok(Self::InstallDirectService),
            ["--uninstall-service", "--serve"] => Ok(Self::UninstallDirectService),
            #[cfg(target_os = "macos")]
            ["--install-mac-sign-in", user] => {
                Ok(Self::MacSignIn(mac_sign_in::Action::Install(user.into())))
            }
            #[cfg(target_os = "macos")]
            [mac_sign_in::REMOVE_FLAG] => Ok(Self::MacSignIn(mac_sign_in::Action::Uninstall)),
            #[cfg(target_os = "macos")]
            ["--install-microphone"] => Ok(Self::InstallMicrophone),
            #[cfg(target_os = "macos")]
            ["--uninstall-microphone"] => Ok(Self::UninstallMicrophone),
            ["--pair"] => Ok(Self::Pair),
            ["--print-key"] => Ok(Self::PrintKey),
            ["--list-viewers"] => Ok(Self::ListViewers),
            ["--forget-viewer", name] => Ok(Self::ForgetViewer(name.into())),
            ["--set-password"] => Ok(Self::SetPassword),
            ["--remove-password"] => Ok(Self::RemovePassword),
            #[cfg(target_os = "linux")]
            ref args => Self::linux(args),
            #[cfg(not(target_os = "linux"))]
            _ => Err(USAGE.into()),
        }
    }

    #[cfg(target_os = "linux")]
    fn linux(args: &[&str]) -> Result<Self, String> {
        match *args {
            [unit_files::START_FLAG, unit] => Ok(Self::StartService(unit.into())),
            [linux::USB_ACCESS_FLAG] => Ok(Self::InstallUsbAccess),
            [linux::CAPTURE_ACCESS_FLAG] => Ok(Self::InstallCaptureAccess),
            [linux::ACCESS_FLAG] => Ok(Self::InstallAccess),
            [linux::INPUT_ACCESS_FLAG] => Ok(Self::InstallInputAccess),
            [sign_in::INSTALL_FLAG, account] => Ok(Self::InstallSignInAccess(account.into())),
            [sign_in::REMOVE_FLAG] => Ok(Self::RemoveSignInAccess),
            [sign_in::WITH_DESKTOP_FLAG] => Ok(Self::StartWithDesktop),
            _ => Err(USAGE.into()),
        }
    }

    /// Performs an administrative action; returns the process exit code.
    pub fn perform(self) -> i32 {
        let result: Result<(), Box<dyn Error>> = match self {
            Self::Open => open(),
            Self::Run => Ok(()),
            Self::Serve { address } => platform::serve(address),
            #[cfg(target_os = "linux")]
            Self::ServeBeforeSignIn => platform::serve_before_sign_in(),
            #[cfg(windows)]
            Self::RunDirect => platform::run_direct(),
            Self::Version => {
                println!("{}", crate::protocol::SENDER_VERSION);
                Ok(())
            }
            #[cfg(windows)]
            Self::Stop(service) => windows::stop_sender(service),
            Self::InstallService => install_service(true),
            Self::UninstallService => install_service(false),
            Self::InstallDirectService => install_direct_service(platform::install_direct),
            #[cfg(target_os = "linux")]
            Self::InstallBeforeSignIn => install_direct_service(platform::install_before_sign_in),
            #[cfg(target_os = "macos")]
            Self::MacSignIn(action) => action.perform(),
            Self::UninstallDirectService => uninstall_direct_service(),
            #[cfg(target_os = "macos")]
            Self::InstallMicrophone => driver::install(),
            #[cfg(target_os = "macos")]
            Self::UninstallMicrophone => driver::uninstall(),
            Self::Pair => about_viewers("pair", commands::pair),
            Self::PrintKey => about_viewers("print the key", commands::print_key),
            Self::ListViewers => about_viewers("list the viewers", commands::list_viewers),
            Self::ForgetViewer(name) => forget_viewer(&name),
            Self::SetPassword => set_password(),
            Self::RemovePassword => about_viewers("remove the password", commands::remove_password),
            #[cfg(target_os = "linux")]
            Self::StartService(unit) => platform::start_at_sign_in(&unit),
            Self::ApproveKvm(kvm) => approve_kvm(&kvm),
            Self::ForgetKvm(kvm) => forget_kvm(&kvm),
            #[cfg(windows)]
            Self::ApprovalDialog(text) => {
                return if crate::approval::message_box(&text) {
                    0
                } else {
                    1
                };
            }
            #[cfg(target_os = "linux")]
            Self::InstallUsbAccess => linux::install_usb_access(),
            #[cfg(target_os = "linux")]
            Self::InstallCaptureAccess => linux::install_capture_access(),
            #[cfg(target_os = "linux")]
            Self::InstallAccess => linux::install_access(),
            #[cfg(target_os = "linux")]
            Self::InstallInputAccess => linux::install_input_access(),
            #[cfg(target_os = "linux")]
            Self::InstallSignInAccess(account) => sign_in::install(&account),
            #[cfg(target_os = "linux")]
            Self::RemoveSignInAccess => sign_in::remove(),
            #[cfg(target_os = "linux")]
            Self::StartWithDesktop => platform::start_with_desktop(),
        };
        exit_code(result)
    }
}

fn exit_code(result: Result<(), Box<dyn Error>>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("ipkvm-os-services: {error}");
            1
        }
    }
}

/// Does what opening the app is for, and shows the user the result.
fn open() -> Result<(), Box<dyn Error>> {
    #[cfg(target_os = "macos")]
    let result = platform::open();
    #[cfg(not(target_os = "macos"))]
    let result = install_service(true);
    match &result {
        Ok(()) => platform::tell_user(OPENED, false),
        Err(error) => platform::tell_user(
            &format!("IP-KVM OS Services could not start: {error}."),
            true,
        ),
    }
    result
}

/// Opening the app while the service runs reaches the running service on
/// macOS instead of starting the program. The service shows the message and
/// starts the program on disk with `--install-service`, which may be a newer
/// version than this process. That registers the agent again and restarts
/// the service; it runs in its own process group, so it outlives this
/// process when launchd stops the agent. The service for viewers has no need
/// of that where it is the only one.
#[cfg(target_os = "macos")]
pub fn reopened() {
    use std::os::unix::process::CommandExt;
    platform::tell_user(OPENED, false);
    if platform::only_direct() {
        return;
    }
    let started = std::env::current_exe().and_then(|program| {
        std::process::Command::new(program)
            .arg("--install-service")
            .process_group(0)
            .spawn()
    });
    if let Err(error) = started {
        eprintln!("ipkvm-os-services: could not register the service again: {error}");
    }
}

/// See `platform::leave_appimage`.
#[cfg(target_os = "linux")]
pub fn leave_appimage() {
    platform::leave_appimage();
}

fn install_service(enable: bool) -> Result<(), Box<dyn Error>> {
    refuse_root("install the service")?;
    platform::install(enable)
}

/// The service for viewers after its setup.
struct DirectService {
    program: PathBuf,
    /// Whether it runs on a desktop that can accept a pairing code.
    runs: bool,
}

fn install_direct_service(
    install: impl FnOnce() -> Result<DirectService, Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    refuse_root("install the service")?;
    let DirectService { program, runs } = install()?;
    let pair = command(std::env::args_os().next(), &program, "--pair");
    match commands::after_setup(runs, &pair)? {
        AfterSetup::Code(text) => show(&text),
        AfterSetup::Hint(text) => println!("{text}"),
    }
    Ok(())
}

/// What the user types to run `program` with `flag`, on Windows in PowerShell.
/// `typed` is how this one was started.
fn command(typed: Option<OsString>, program: &Path, flag: &str) -> String {
    // The shell found it by its name alone, as after an installation with Homebrew.
    if let Some(name) = typed.filter(|typed| Path::new(typed).components().count() == 1) {
        return format!("{} {flag}", name.display());
    }
    let call = if cfg!(windows) { "& " } else { "" };
    format!("{call}\"{}\" {flag}", program.display())
}

fn uninstall_direct_service() -> Result<(), Box<dyn Error>> {
    refuse_root("remove the service")?;
    platform::uninstall_direct()?;
    #[cfg(target_os = "linux")]
    crate::direct::pipewire::remove();
    Ok(())
}

fn forget_viewer(name: &str) -> Result<(), Box<dyn Error>> {
    about_viewers("forget a viewer", || commands::forget_viewer(name))
}

#[cfg(not(windows))]
fn set_password() -> Result<(), Box<dyn Error>> {
    about_viewers("set the password", commands::set_password)
}

/// Asks in a console of its own. The shell does not wait for a program without a
/// console, and would read what the user types.
#[cfg(windows)]
fn set_password() -> Result<(), Box<dyn Error>> {
    console::open()
        .map_err(|error| format!("cannot open a console to ask for the password: {error}"))?;
    let said = commands::set_password();
    // The console closes with the program.
    let (text, failed) = match &said {
        Ok(text) => (text, false),
        Err(error) => (error, true),
    };
    platform::tell_user(text, failed);
    said?;
    Ok(())
}

/// Runs a command about the viewers of the direct service, and shows its answer.
fn about_viewers(
    action: &str,
    command: impl FnOnce() -> Result<String, String>,
) -> Result<(), Box<dyn Error>> {
    refuse_root(action)?;
    let said = command();
    #[cfg(windows)]
    if let (Err(error), false) = (&said, console::is_there()) {
        platform::tell_user(error, true);
    }
    show(&said?);
    Ok(())
}

/// Shows the user what a command has to say. Windows can start the program without
/// a console, as from its Run dialog, and a dialog says it then.
fn show(text: &str) {
    #[cfg(windows)]
    if !console::is_there() {
        return platform::tell_user(text, false);
    }
    println!("{text}");
}

fn approve_kvm(kvm: &Fingerprint) -> Result<(), Box<dyn Error>> {
    refuse_root("approve a KVM")?;
    PinStore::for_user()?.approve(kvm)?;
    println!("approved the KVM {kvm}");
    Ok(())
}

fn forget_kvm(kvm: &Fingerprint) -> Result<(), Box<dyn Error>> {
    refuse_root("forget a KVM")?;
    if !PinStore::for_user()?.forget(kvm)? {
        return Err(format!("the KVM {kvm} is not approved").into());
    }
    println!("forgot the KVM {kvm}");
    Ok(())
}

/// The service reads the settings of the desktop user, so a command run
/// with sudo would change root's settings instead.
#[cfg_attr(windows, allow(unused_variables))]
fn refuse_root(action: &str) -> Result<(), Box<dyn Error>> {
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        return Err(format!("{action} as the desktop user, without sudo").into());
    }
    Ok(())
}

/// Runs a program and fails unless it exits successfully.
#[cfg(unix)]
fn run(program: &str, args: &[&str]) -> Result<(), String> {
    let status = std::process::Command::new(program)
        .args(args)
        .status()
        .map_err(|error| format!("could not run {program}: {error}"))?;
    if !status.success() {
        return Err(format!("{program} exited with {status}"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{
        desktop::{self, Run},
        installed, keeper, run, sign_in,
        unit_files::{self, Service, Start},
        DirectService, Error,
    };
    use crate::direct;
    use std::{
        ffi::{c_char, CStr, OsStr},
        fs,
        net::SocketAddr,
        os::unix::ffi::OsStrExt,
        path::{Path, PathBuf},
    };

    /// The files that register a service for this user.
    struct Registration {
        service: Service,
        start: Start,
        unit: PathBuf,
        autostart: PathBuf,
        /// The entry in the applications menu, which only the KVM's has.
        menu: Option<PathBuf>,
    }

    impl Registration {
        fn of_user(service: Service, start: Start) -> Result<Self, Box<dyn Error>> {
            let config = dirs::config_dir().ok_or("no user configuration directory")?;
            let menu = match service {
                Service::Kvm => {
                    let data = dirs::data_dir().ok_or("no user data directory")?;
                    Some(data.join("applications").join(unit_files::MENU_FILE))
                }
                Service::Direct => None,
            };
            Ok(Self {
                service,
                start,
                unit: config.join("systemd/user").join(service.unit()),
                autostart: config.join("autostart").join(service.autostart_file()),
                menu,
            })
        }

        fn installed_unit(&self) -> std::io::Result<Option<String>> {
            match fs::read_to_string(&self.unit) {
                Ok(unit) => Ok(Some(unit)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        }
    }

    /// Serves viewers over the network until the process is asked to stop.
    pub fn serve(address: Option<SocketAddr>) -> Result<(), Box<dyn Error>> {
        super::linux::announce_bundled_paths();
        direct::run(address)
    }

    /// Serves viewers until the desktop of this user comes, goes or is another one.
    /// systemd then starts this anew.
    pub fn serve_before_sign_in() -> Result<(), Box<dyn Error>> {
        super::linux::announce_bundled_paths();
        let run = Run::start()?;
        direct::run_stage(run.stage(), || run.is_over())
    }

    /// Registers the service for this user and starts it, or removes the
    /// registration.
    pub fn install(enable: bool) -> Result<(), Box<dyn Error>> {
        let registration = Registration::of_user(Service::Kvm, Start::WithDesktop)?;
        if enable {
            let program = register(&registration)?;
            // A keeper that this process starts has the session's variables.
            if !keeper::systemd() {
                return keeper::start(&program);
            }
            return start(Service::Kvm);
        }
        for entry in [&registration.autostart]
            .into_iter()
            .chain(&registration.menu)
        {
            if entry.exists() {
                fs::remove_file(entry)?;
            }
        }
        if registration.unit.exists() {
            if keeper::systemd() {
                remove_user_unit(&registration)?;
            } else {
                fs::remove_file(&registration.unit)?;
            }
        }
        keeper::stop()
    }

    /// Registers the service that serves viewers over the network, and starts it
    /// if the desktop runs. On a computer without systemd, it is started by hand.
    pub fn install_direct() -> Result<DirectService, Box<dyn Error>> {
        needs_systemd()?;
        let registration = Registration::of_user(Service::Direct, Start::WithDesktop)?;
        if let Some(restored) = restore_desktop(&registration)? {
            return Ok(restored);
        }
        let program = register(&registration)?;
        let active = |unit| run("systemctl", &["--user", "--quiet", "is-active", unit]).is_ok();
        let runs = in_desktop()
            || active("graphical-session.target")
            || active(registration.service.unit());
        start_direct(program, runs)
    }

    /// A running boot service says nothing about who is at the screen now.
    fn restore_desktop(
        registration: &Registration,
    ) -> Result<Option<DirectService>, Box<dyn Error>> {
        let earlier = registration.installed_unit()?;
        if earlier.as_deref().map(Start::of_unit) != Some(Start::BeforeSignIn) {
            return Ok(None);
        }
        let program = register(registration)?;
        let runs = desktop::active(registration.start);
        start_direct(program, runs).map(Some)
    }

    fn start_direct(program: PathBuf, runs: bool) -> Result<DirectService, Box<dyn Error>> {
        if runs {
            start(Service::Direct)?;
            println!("the service was started");
        } else {
            println!(
                "the service starts when you sign in to the desktop; a window manager alone, \
                 such as sway or i3, may need this command in its configuration"
            );
        }
        Ok(DirectService { program, runs })
    }

    /// Registers it to start with the computer. It starts now too, and shows what it
    /// has the right to.
    pub fn install_before_sign_in() -> Result<DirectService, Box<dyn Error>> {
        needs_systemd()?;
        if !sign_in::of_user()?.is_some_and(|record| record.complete) {
            return Err(format!(
                "this account has no right to the sign-in screen yet; run: {}",
                sign_in::install_command()
            )
            .into());
        }
        let registration = Registration::of_user(Service::Direct, Start::BeforeSignIn)?;
        let program = register(&registration)?;
        start(registration.service)?;
        println!("the service was started, and starts with the computer from now on");
        Ok(DirectService {
            program,
            runs: desktop::active(registration.start),
        })
    }

    /// Has the service start with the desktop again, if it starts before the sign-in.
    pub fn start_with_desktop() -> Result<(), Box<dyn Error>> {
        let registration = Registration::of_user(Service::Direct, Start::WithDesktop)?;
        restore_desktop(&registration).map(drop)
    }

    pub fn uninstall_direct() -> Result<(), Box<dyn Error>> {
        needs_systemd()?;
        let registration = Registration::of_user(Service::Direct, Start::WithDesktop)?;
        if registration.autostart.exists() {
            fs::remove_file(&registration.autostart)?;
        }
        if registration.unit.exists() {
            remove_user_unit(&registration)?;
        }
        if sign_in::of_user()?.is_some() {
            sign_in::remove_as_root()?;
        }
        Ok(())
    }

    fn needs_systemd() -> Result<(), &'static str> {
        if keeper::systemd() {
            return Ok(());
        }
        Err("this needs systemd; run `ipkvm-os-services --serve` instead")
    }

    /// Installs the files of an AppImage in the user's folder (see
    /// `installed`), and registers the program there with a unit, an
    /// autostart entry and an entry in the applications menu. A package or a
    /// plain cargo build is no AppImage: the unit starts the program where it
    /// is, and the menu gets no entry. A computer without systemd gets no unit
    /// (see `keeper`). Returns the registered program.
    fn register(registration: &Registration) -> Result<PathBuf, Box<dyn Error>> {
        let folder = installed::install()?;
        let program = match &folder {
            Some(folder) => installed::program(folder),
            None => started_as()?,
        };
        if keeper::systemd() {
            // A standalone window manager may leave this to the installer.
            // Restoration asks systemd for the desktop before starting the unit.
            announce_desktop()?;
            point_unit(registration, &program)?;
        }
        complete(registration, folder.as_deref(), &program)?;
        Ok(program)
    }

    /// The path that started this program. A package manager such as Homebrew
    /// puts each version in a folder of its own and links to the newest, so
    /// the resolved path is gone after the next update.
    fn started_as() -> Result<PathBuf, Box<dyn Error>> {
        let resolved = std::env::current_exe()?;
        // SAFETY: this reads a list that the kernel gave to the program.
        let path = unsafe { libc::getauxval(libc::AT_EXECFN) } as *const c_char;
        if path.is_null() {
            return Ok(resolved);
        }
        // SAFETY: the kernel puts the path there that the program was started
        // by, as a string that stays for as long as the program runs.
        let path = unsafe { CStr::from_ptr(path) };
        let path = Path::new(OsStr::from_bytes(path.to_bytes()));
        let link = path
            .parent()
            .zip(path.file_name())
            .and_then(|(folder, name)| {
                // systemd takes only an absolute path without `..`.
                Some(fs::canonicalize(folder).ok()?.join(name))
            });
        let is_this = |link: &PathBuf| fs::canonicalize(link).is_ok_and(|path| path == resolved);
        Ok(link.filter(is_this).unwrap_or(resolved))
    }

    /// Makes the unit start the program. If systemd does not take the new
    /// unit, the earlier unit file comes back, so the file and systemd
    /// agree about what the unit starts.
    fn point_unit(registration: &Registration, program: &Path) -> Result<(), Box<dyn Error>> {
        let program = program.to_str().ok_or("executable path is not UTF-8")?;
        let unit = &registration.unit;
        let text = unit_files::systemd_unit(registration.service, registration.start, program)?;
        let earlier = registration.installed_unit()?;
        // A boot link must never start the desktop unit, even if installation
        // stops halfway. Disabling also removes links the user made, so leave
        // them alone on a reinstall.
        if earlier
            .as_deref()
            .is_some_and(|old| Start::of_unit(old) != registration.start)
        {
            run(
                "systemctl",
                &["--user", "disable", "--now", registration.service.unit()],
            )?;
        }
        write(unit, &text)?;
        if let Err(error) = run("systemctl", &["--user", "daemon-reload"]) {
            let _ = match earlier {
                Some(earlier) => fs::write(unit, earlier),
                None => fs::remove_file(unit),
            };
            return Err(error.into());
        }
        Ok(())
    }

    /// The parts of the registration around the unit: its start with the
    /// graphical session, the autostart entry, and the menu entry of a
    /// program in the user's folder.
    fn complete(
        registration: &Registration,
        folder: Option<&Path>,
        program: &Path,
    ) -> Result<(), Box<dyn Error>> {
        let program = program.to_str().ok_or("executable path is not UTF-8")?;
        let arguments = if keeper::systemd() {
            let unit = registration.service.unit();
            run("systemctl", &["--user", "enable", unit])?;
            format!("{} {unit}", unit_files::START_FLAG)
        } else {
            "--run".to_owned()
        };
        let autostart = unit_files::autostart_entry(program, &arguments)?;
        write(&registration.autostart, &autostart)?;
        if let (Some(menu), Some(folder)) = (&registration.menu, folder) {
            let icon = installed::icon(folder);
            let icon = icon.to_str().ok_or("icon path is not UTF-8")?;
            write(menu, &unit_files::menu_entry(program, icon)?)?;
        }
        Ok(())
    }

    fn write(file: &Path, text: &str) -> Result<(), Box<dyn Error>> {
        fs::create_dir_all(file.parent().ok_or("a registration file has no folder")?)?;
        Ok(fs::write(file, text)?)
    }

    fn remove_user_unit(registration: &Registration) -> Result<(), Box<dyn Error>> {
        let unit = registration.service.unit();
        run("systemctl", &["--user", "disable", "--now", unit])?;
        fs::remove_file(&registration.unit)?;
        run("systemctl", &["--user", "daemon-reload"]).map_err(Into::into)
    }

    /// A unit that starts an AppImage belongs to an installation that runs
    /// from the image. When that unit started this program, the program
    /// moves to the user's folder: it installs its files there, points the
    /// unit at them, asks systemd to start the unit again, and exits.
    ///
    /// Until the unit starts the program in the folder, a failure leaves
    /// the service running from the image, and it can still update. Once
    /// the unit starts the program in the folder, this process always
    /// exits: nothing starts the image again, so an update of the image
    /// would never run.
    pub fn leave_appimage() {
        let Some(image) = std::env::var_os("APPIMAGE") else {
            return;
        };
        let Ok(registration) = Registration::of_user(Service::Kvm, Start::WithDesktop) else {
            return;
        };
        let started_by_unit = fs::read_to_string(&registration.unit)
            .is_ok_and(|unit| unit_files::unit_starts(&unit, &image.to_string_lossy()));
        if !started_by_unit {
            return;
        }
        let moved = installed::install().and_then(|folder| {
            let folder = folder.ok_or("this program has no AppImage files")?;
            let program = installed::program(&folder);
            point_unit(&registration, &program)?;
            Ok((folder, program))
        });
        let (folder, program) = match moved {
            Ok(moved) => moved,
            Err(error) => {
                eprintln!(
                    "ipkvm-os-services: could not move from the AppImage to the user's \
                     folder: {error}"
                );
                return;
            }
        };
        eprintln!("ipkvm-os-services: moved from the AppImage to the user's folder");
        if let Err(error) = complete(&registration, Some(&folder), &program) {
            eprintln!("ipkvm-os-services: the registration is not complete: {error}");
        }
        let unit = registration.service.unit();
        let restart = run("systemctl", &["--user", "--no-block", "restart", unit]);
        // Without the restart, the unit's Restart=on-failure starts the
        // program in the folder after an unsuccessful exit.
        std::process::exit(i32::from(restart.is_err()));
    }

    /// Whether this program runs in the desktop. SSH can give it a `DISPLAY`
    /// too, which is the one at the other end.
    fn in_desktop() -> bool {
        !named("SSH_CONNECTION") && (named("DISPLAY") || named("WAYLAND_DISPLAY"))
    }

    fn named(variable: &str) -> bool {
        std::env::var_os(variable).is_some()
    }

    /// Restarts the registered service.
    fn start(service: Service) -> Result<(), Box<dyn Error>> {
        run("systemctl", &["--user", "restart", service.unit()]).map_err(Into::into)
    }

    /// Starts the unit unless graphical-session.target has.
    pub fn start_at_sign_in(unit: &str) -> Result<(), Box<dyn Error>> {
        announce_desktop()?;
        run("systemctl", &["--user", "start", unit]).map_err(Into::into)
    }

    /// Gives systemd the variables of the desktop that this program runs in,
    /// if it does, and has it forget those of an earlier one.
    fn announce_desktop() -> Result<(), Box<dyn Error>> {
        if in_desktop() {
            for name in unit_files::SESSION_VARIABLES {
                let has = std::env::var_os(name).is_some();
                let change = if has {
                    "import-environment"
                } else {
                    "unset-environment"
                };
                run("systemctl", &["--user", change, name])?;
            }
        }
        Ok(())
    }

    /// Prints the message, or shows it as a desktop notification when a file
    /// manager started the program. `perform` also prints errors to stderr.
    pub fn tell_user(text: &str, error: bool) {
        use std::io::IsTerminal;
        if std::io::stdout().is_terminal() {
            if !error {
                println!("{text}");
            }
            return;
        }
        let urgency = if error { "critical" } else { "normal" };
        let _ = std::process::Command::new("notify-send")
            .args(["--urgency", urgency, "IP-KVM OS Services", text])
            .status();
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{
        run,
        unit_files::{self, Service},
        DirectService, Error,
    };
    use std::{
        net::SocketAddr,
        path::PathBuf,
        process::Command,
        thread,
        time::{Duration, Instant},
    };

    /// Serves viewers over the network until the process is asked to stop.
    /// AppKit has the main thread meanwhile, as when the service has a KVM.
    pub fn serve(address: Option<SocketAddr>) -> Result<(), Box<dyn Error>> {
        super::limit_log(Service::Direct);
        let served = crate::macos::run_with_event_loop(super::reopened, move || {
            crate::direct::permissions::ask();
            crate::direct::run(address).map_err(|error| error.to_string())
        });
        Ok(served?)
    }

    pub fn install(enable: bool) -> Result<(), Box<dyn Error>> {
        install_agent(Service::Kvm, enable)
    }

    /// Does the same for the service that serves viewers over the network.
    pub fn install_direct() -> Result<DirectService, Box<dyn Error>> {
        install_agent(Service::Direct, true)?;
        let (program, runs) = (std::env::current_exe()?, true);
        Ok(DirectService { program, runs })
    }

    pub fn uninstall_direct() -> Result<(), Box<dyn Error>> {
        // First, as the password may be asked for in a terminal of the service itself.
        super::mac_sign_in::remove_as_root()?;
        install_agent(Service::Direct, false)
    }

    /// Opening the app is for a KVM. But macOS opens it too, after it quit the
    /// service for viewers, which launchd may be starting again by then.
    pub fn open() -> Result<(), Box<dyn Error>> {
        if only_direct() {
            let target = format!("{}/{}", domain(), Service::Direct.launchd_label());
            return run("launchctl", &["kickstart", &target]).map_err(Into::into);
        }
        super::install_service(true)
    }

    /// Whether the service for viewers is installed, and none for a KVM.
    pub fn only_direct() -> bool {
        let has = |service| agent(service).is_ok_and(|plist| plist.exists());
        has(Service::Direct) && !has(Service::Kvm)
    }

    fn agent(service: Service) -> Result<PathBuf, Box<dyn Error>> {
        let home = dirs::home_dir().ok_or("no home directory")?;
        let agents = home.join("Library/LaunchAgents");
        Ok(agents.join(format!("{}.plist", service.launchd_label())))
    }

    fn domain() -> String {
        format!("gui/{}", unsafe { libc::getuid() })
    }

    fn install_agent(service: Service, enable: bool) -> Result<(), Box<dyn Error>> {
        let plist = agent(service)?;
        let domain = domain();
        let target = format!("{domain}/{}", service.launchd_label());
        // The program can be started through a link, as Homebrew makes one.
        let executable = std::env::current_exe()?.canonicalize()?;
        let path = executable.to_string_lossy();
        // An app opened from the DMG, or from a download folder that macOS
        // runs from a random path, is gone after the next restart.
        if enable && (path.starts_with("/Volumes/") || path.contains("/AppTranslocation/")) {
            return Err(
                "move IP-KVM OS Services to the Applications folder, then open it from there"
                    .into(),
            );
        }
        // In a shell that a viewer opened, the service that ends takes the
        // terminal with it, but not this process before the new one starts.
        //
        // SAFETY: this only makes the process ignore the signal.
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
        unload(&target)?;
        if !enable {
            if plist.exists() {
                std::fs::remove_file(plist)?;
            }
            return Ok(());
        }
        let log = super::log_of(service)?;
        std::fs::create_dir_all(log.parent().expect("the log is in a folder"))?;
        std::fs::create_dir_all(plist.parent().expect("the agent is in a folder"))?;
        std::fs::write(
            &plist,
            unit_files::launchd_plist(service, &path, &log.to_string_lossy()),
        )?;
        let plist = plist.to_str().ok_or("invalid agent path")?;
        run("launchctl", &["bootstrap", &domain, plist]).map_err(Into::into)
    }

    pub fn tell_user(text: &str, error: bool) {
        crate::macos::show_message(text, error);
    }

    /// Unloads the agent and waits until launchd has removed it: bootout
    /// returns first, and a new agent cannot load into the domain until the
    /// old one is gone.
    fn unload(target: &str) -> Result<(), Box<dyn Error>> {
        let loaded = || -> std::io::Result<bool> {
            let output = Command::new("launchctl").args(["print", target]).output()?;
            Ok(output.status.success())
        };
        if !loaded()? {
            return Ok(());
        }
        run("launchctl", &["bootout", target])?;
        let deadline = Instant::now() + Duration::from_secs(30);
        while loaded()? {
            if Instant::now() >= deadline {
                return Err("launchd did not finish unloading the service".into());
            }
            thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::{console, unit_files::Service, windows, DirectService, Error};
    use std::{net::SocketAddr, os::windows::process::CommandExt, process::Command};

    /// Keeps PowerShell from opening a console window when the app is
    /// opened from Explorer.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// Serves viewers over the network until the process is asked to stop. The user
    /// started it, and reads in a console what it says.
    pub fn serve(address: Option<SocketAddr>) -> Result<(), Box<dyn Error>> {
        let own_console = console::open_own()?;
        println!("Press Ctrl+C to stop.");
        crate::direct::run(address).inspect_err(|error| {
            // The console closes with the program.
            if own_console {
                tell_user(&format!("IP-KVM OS Services ended: {error}."), true);
            }
        })
    }

    /// Does the same for the task, as the program that keeps the service running
    /// or as the service.
    pub fn run_direct() -> Result<(), Box<dyn Error>> {
        let service = Service::Direct;
        if windows::keeper_needed() {
            windows::keep(service);
            return Ok(());
        }
        super::open_log(service)?;
        super::limit_log(service);
        crate::direct::run(None)
    }

    pub fn install(enable: bool) -> Result<(), Box<dyn Error>> {
        change_task(Service::Kvm, enable)
    }

    /// Does the same for the service that serves viewers over the network.
    pub fn install_direct() -> Result<DirectService, Box<dyn Error>> {
        change_task(Service::Direct, true)?;
        let log = super::log_of(Service::Direct)?;
        println!("the service was started; its log is {}", log.display());
        let (program, runs) = (std::env::current_exe()?, true);
        Ok(DirectService { program, runs })
    }

    pub fn uninstall_direct() -> Result<(), Box<dyn Error>> {
        change_task(Service::Direct, false)?;
        println!("the service was removed");
        Ok(())
    }

    /// Installs or removes the task of a service, through `service.ps1`.
    fn change_task(service: Service, install: bool) -> Result<(), Box<dyn Error>> {
        // The running sender ends its session with the KVM before the
        // script ends its task. The script ends a sender that does not stop.
        if let Err(error) = windows::stop_sender(service) {
            eprintln!("ipkvm-os-services: {error}");
        }
        let output = Command::new("powershell.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                include_str!("../../packaging/windows/service.ps1"),
            ])
            .env("OS_SERVICES_INSTALL", if install { "1" } else { "0" })
            .env("OS_SERVICES_EXECUTABLE", std::env::current_exe()?)
            .env("OS_SERVICES_TASK", service.task())
            .env("OS_SERVICES_ARGUMENTS", service.task_arguments().join(" "))
            .output()?;
        if !output.status.success() {
            // PowerShell's first error line names the command and the cause.
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = stderr
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("no error output");
            return Err(format!("the scheduled task could not be changed: {reason}").into());
        }
        Ok(())
    }

    pub fn tell_user(text: &str, error: bool) {
        use winapi::um::winuser::{
            MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND,
        };
        let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
        let icon = if error {
            MB_ICONERROR
        } else {
            MB_ICONINFORMATION
        };
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                wide(text).as_ptr(),
                wide("IP-KVM OS Services").as_ptr(),
                // While somebody types in another window, it stays behind that one, and
                // its button in the taskbar flashes.
                MB_OK | icon | MB_SETFOREGROUND,
            );
        }
    }
}

/// The size at which the service log starts again. The log before it stays
/// beside it as `service.log.1`, so the two have at most twice this size.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
const LOG_LIMIT: u64 = 8 * 1024 * 1024;

/// Points standard output and error at the log of the service. A scheduled task has
/// no console, and the Unix supervisors collect the same streams.
#[cfg(windows)]
pub fn open_log(service: Service) -> Result<(), Box<dyn Error>> {
    let path = log_of(service)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let log = point_streams_at(&path)?;
    lock_logs().current = Some(log);
    Ok(())
}

/// Appends one line to the log of the service, and holds the log open only for
/// that time. The keeper writes with this: a log that it held open would be
/// in the way when the sender starts the log again (see
/// `start_log_again_if_large`). A line that cannot be written is lost.
#[cfg(windows)]
pub fn append_to_log(service: Service, line: &str) {
    use std::io::Write;
    let Ok(path) = log_of(service) else { return };
    if let Ok(mut log) = std::fs::File::options()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(log, "ipkvm-os-services: {line}");
    }
}

/// The handles of the log that the streams write to and of the log before
/// it, which is `service.log.1`.
#[cfg(windows)]
struct Logs {
    current: Option<std::fs::File>,
    previous: Option<std::fs::File>,
}

#[cfg(windows)]
static LOGS: std::sync::Mutex<Logs> = std::sync::Mutex::new(Logs {
    current: None,
    previous: None,
});

#[cfg(windows)]
fn lock_logs() -> std::sync::MutexGuard<'static, Logs> {
    LOGS.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keeps the log of the service under `LOG_LIMIT` for the life of the process.
/// Under systemd, Linux has no such log: the journal collects the streams
/// and limits itself.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub fn limit_log(service: Service) {
    match log_of(service) {
        Ok(path) => limit_log_at(path),
        Err(error) => eprintln!("ipkvm-os-services: the log has no limit: {error}"),
    }
}

/// Does the same for the log at `path`.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn limit_log_at(path: std::path::PathBuf) {
    const INTERVAL: std::time::Duration = std::time::Duration::from_secs(600);
    std::thread::spawn(move || loop {
        if let Err(error) = start_log_again_if_large(&path) {
            eprintln!("ipkvm-os-services: the log could not start again: {error}");
        }
        std::thread::sleep(INTERVAL);
    });
}

#[cfg(windows)]
fn start_log_again_if_large(path: &std::path::Path) -> Result<(), Box<dyn Error>> {
    let mut logs = lock_logs();
    // A thread that wrote while the log started again could still hold the
    // handle of the log before it, so that handle stayed open. One check
    // later no thread writes to it. It closes here, before the rename, so
    // that the rename replaces a file that nothing holds open.
    logs.previous = None;
    if let Some(log) = start_log_again(path, LOG_LIMIT, || point_streams_at(path))? {
        logs.previous = logs.current.replace(log);
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn start_log_again_if_large(path: &std::path::Path) -> Result<(), Box<dyn Error>> {
    // launchd, or the keeper on Linux, points the streams at the log. A run
    // from a terminal keeps the streams it has.
    if stream_is(libc::STDERR_FILENO, path) {
        let streams = [libc::STDOUT_FILENO, libc::STDERR_FILENO];
        start_log_again(path, LOG_LIMIT, || point_streams_at(path, &streams))?;
    }
    Ok(())
}

/// Moves a log of more than `limit` bytes aside and calls `reopen`, which
/// points the streams at a new log; None when the log is not that large.
/// When `reopen` fails, the streams still write to the old log, so it gets
/// its name back and the next check tries again.
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
fn start_log_again<T>(
    log: &std::path::Path,
    limit: u64,
    reopen: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<Option<T>> {
    if !set_log_aside(log, limit)? {
        return Ok(None);
    }
    match reopen() {
        Ok(opened) => Ok(Some(opened)),
        Err(error) => {
            std::fs::rename(previous_log(log), log)?;
            Err(error)
        }
    }
}

/// The name of the log before the current one.
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
fn previous_log(log: &std::path::Path) -> std::path::PathBuf {
    let mut previous = log.as_os_str().to_owned();
    previous.push(".1");
    previous.into()
}

/// Moves a log of more than `limit` bytes to its `.1` name, in place of the
/// log before it; true when it moved. The streams that write to it can stay
/// open.
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
fn set_log_aside(log: &std::path::Path, limit: u64) -> std::io::Result<bool> {
    match std::fs::metadata(log) {
        Ok(metadata) if metadata.len() > limit => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    std::fs::rename(log, previous_log(log))?;
    Ok(true)
}

/// Opens the log and makes it the standard output and error. The streams
/// use the handle of the file that this returns.
#[cfg(windows)]
fn point_streams_at(log: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::{fs::File, os::windows::io::AsRawHandle};
    use winapi::um::{
        processenv::SetStdHandle,
        winbase::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE},
    };
    let file = File::options().create(true).append(true).open(log)?;
    for stream in [STD_ERROR_HANDLE, STD_OUTPUT_HANDLE] {
        if unsafe { SetStdHandle(stream, file.as_raw_handle() as _) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(file)
}

/// Opens the log and makes it the file behind each of `streams`.
#[cfg(any(target_os = "macos", target_os = "linux", all(unix, test)))]
fn point_streams_at(log: &std::path::Path, streams: &[std::os::fd::RawFd]) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(log)?;
    for &stream in streams {
        if unsafe { libc::dup2(file.as_raw_fd(), stream) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Whether `stream` writes to `file`.
#[cfg(any(target_os = "macos", target_os = "linux", all(unix, test)))]
fn stream_is(stream: std::os::fd::RawFd, file: &std::path::Path) -> bool {
    use std::os::{fd::FromRawFd, unix::fs::MetadataExt};
    // The stream stays open: this only looks at it.
    let stream = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(stream) });
    match (stream.metadata(), std::fs::metadata(file)) {
        (Ok(stream), Ok(file)) => stream.dev() == file.dev() && stream.ino() == file.ino(),
        _ => false,
    }
}

/// The file that a service writes its log to.
fn log_of(service: Service) -> Result<std::path::PathBuf, Box<dyn Error>> {
    let log = log_path()?;
    Ok(match service {
        Service::Kvm => log,
        Service::Direct => log.with_file_name("direct.log"),
    })
}

/// The log of the service for a KVM.
#[cfg(windows)]
fn log_path() -> Result<std::path::PathBuf, Box<dyn Error>> {
    Ok(dirs::data_local_dir()
        .ok_or("no local data directory")?
        .join(r"IP-KVM OS Services\logs\service.log"))
}

#[cfg(target_os = "macos")]
fn log_path() -> Result<std::path::PathBuf, Box<dyn Error>> {
    Ok(dirs::home_dir()
        .ok_or("no home directory")?
        .join("Library/Logs/IP-KVM OS Services/service.log"))
}

/// The log on a computer without systemd.
#[cfg(target_os = "linux")]
fn log_path() -> Result<std::path::PathBuf, Box<dyn Error>> {
    keeper::log_path()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_log_moves_aside_while_a_stream_writes_to_it() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("log-aside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (log, previous) = (dir.join("service.log"), dir.join("service.log.1"));
        assert!(!set_log_aside(&log, 5).unwrap());
        std::fs::write(&previous, "the log before").unwrap();
        let mut stream = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        stream.write_all(b"before").unwrap();
        assert!(!set_log_aside(&log, 6).unwrap());
        assert!(set_log_aside(&log, 5).unwrap());
        assert!(!log.exists());
        assert_eq!(std::fs::read(&previous).unwrap(), b"before");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_log_whose_new_file_does_not_open_keeps_its_name() {
        let dir = std::env::temp_dir().join(format!("log-again-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (log, previous) = (dir.join("service.log"), dir.join("service.log.1"));
        std::fs::write(&log, "before").unwrap();
        let no_handle = || Err::<(), _>(std::io::Error::other("no file handle is free"));
        assert!(start_log_again(&log, 5, no_handle).is_err());
        assert_eq!(std::fs::read(&log).unwrap(), b"before");
        assert!(!previous.exists());
        // The next check finds the large log under its name and tries again.
        assert_eq!(start_log_again(&log, 5, || Ok(1)).unwrap(), Some(1));
        assert_eq!(std::fs::read(&previous).unwrap(), b"before");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_streams_follow_the_log_that_starts_again() {
        use std::{io::Write, os::fd::AsRawFd};
        let dir = std::env::temp_dir().join(format!("log-streams-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (log, previous) = (dir.join("service.log"), dir.join("service.log.1"));
        let mut stream = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        stream.write_all(b"before").unwrap();
        assert!(stream_is(stream.as_raw_fd(), &log));
        assert!(set_log_aside(&log, 5).unwrap());
        assert!(stream_is(stream.as_raw_fd(), &previous));
        point_streams_at(&log, &[stream.as_raw_fd()]).unwrap();
        stream.write_all(b"after").unwrap();
        assert!(stream_is(stream.as_raw_fd(), &log));
        assert_eq!(std::fs::read(&previous).unwrap(), b"before");
        assert_eq!(std::fs::read(&log).unwrap(), b"after");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn action(args: &[&str]) -> Result<Action, String> {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        Action::from_args(&args)
    }

    #[test]
    fn a_flag_is_the_only_argument() {
        assert_eq!(action(&[]), Ok(Action::Open));
        assert_eq!(action(&["--run"]), Ok(Action::Run));
        #[cfg(windows)]
        assert_eq!(action(&["--stop"]), Ok(Action::Stop(Service::Kvm)));
        #[cfg(not(windows))]
        assert_eq!(action(&["--stop"]), Err(USAGE.into()));
        assert_eq!(action(&["--install-service"]), Ok(Action::InstallService));
        assert_eq!(
            action(&["--uninstall-service"]),
            Ok(Action::UninstallService)
        );
        assert_eq!(action(&["--install-service", "extra"]), Err(USAGE.into()));
        assert_eq!(action(&["--invalid"]), Err(USAGE.into()));
    }

    #[test]
    fn viewers_are_served_and_managed_with_flags_of_their_own() {
        let address = "127.0.0.1:8080";
        let parsed = address.parse().unwrap();
        let serve = |address| Ok(Action::Serve { address });
        assert_eq!(action(&["--serve"]), serve(None));
        assert_eq!(action(&["--serve", address]), serve(Some(parsed)));
        assert!(action(&["--serve", "127.0.0.1"]).is_err());
        assert_eq!(action(&["--serve", address, "extra"]), Err(USAGE.into()));
        for (args, expected) in [
            (
                &["--install-service", "--serve"][..],
                Action::InstallDirectService,
            ),
            (
                &["--uninstall-service", "--serve"],
                Action::UninstallDirectService,
            ),
            (&["--pair"], Action::Pair),
            (&["--print-key"], Action::PrintKey),
            (&["--list-viewers"], Action::ListViewers),
            (
                &["--forget-viewer", "my laptop"],
                Action::ForgetViewer("my laptop".into()),
            ),
            (&["--set-password"], Action::SetPassword),
            (&["--remove-password"], Action::RemovePassword),
        ] {
            assert_eq!(action(args), Ok(expected));
        }
        assert_eq!(action(&["--forget-viewer"]), Err(USAGE.into()));
        // Others can see the arguments of a program.
        assert_eq!(action(&["--set-password", "secret"]), Err(USAGE.into()));
        // The settings of the user say whether there is a terminal.
        for flags in [&["--serve"][..], &["--install-service", "--serve"]] {
            let action = action(&[flags, &["--terminal"]].concat());
            assert_eq!(action, Err(USAGE.into()));
        }
    }

    #[test]
    fn a_command_that_the_user_is_told_can_be_typed() {
        let program = Path::new("/home/a b/app/AppRun");
        let told = |typed: &str| command(Some(typed.into()), program, "--pair");
        assert_eq!(told("ipkvm-os-services"), "ipkvm-os-services --pair");
        let call = if cfg!(windows) { "& " } else { "" };
        for typed in ["./os-services.AppImage", "/home/a b/app/AppRun"] {
            assert_eq!(
                told(typed),
                format!("{call}\"/home/a b/app/AppRun\" --pair")
            );
        }
    }

    #[test]
    fn kvm_flags_take_a_fingerprint() {
        let kvm = "34:75:0F:98:BD:59:FC:FC";
        let fingerprint = Fingerprint::parse(kvm).unwrap();
        assert_eq!(
            action(&["--approve-kvm", kvm]),
            Ok(Action::ApproveKvm(fingerprint))
        );
        assert_eq!(
            action(&["--forget-kvm", kvm]),
            Ok(Action::ForgetKvm(fingerprint))
        );
        assert!(action(&["--approve-kvm", "34:75"]).is_err());
        assert_eq!(action(&["--approve-kvm"]), Err(USAGE.into()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_access_flags_select_their_installers() {
        assert_eq!(
            action(&[linux::USB_ACCESS_FLAG]),
            Ok(Action::InstallUsbAccess)
        );
        assert_eq!(
            action(&[linux::CAPTURE_ACCESS_FLAG]),
            Ok(Action::InstallCaptureAccess)
        );
        assert_eq!(action(&[linux::ACCESS_FLAG]), Ok(Action::InstallAccess));
        assert_eq!(
            action(&[linux::INPUT_ACCESS_FLAG]),
            Ok(Action::InstallInputAccess)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_autostart_entry_names_the_unit_to_start() {
        let unit = "ipkvm-os-services-direct.service";
        assert_eq!(
            action(&[unit_files::START_FLAG, unit]),
            Ok(Action::StartService(unit.into()))
        );
        assert_eq!(action(&[unit_files::START_FLAG]), Err(USAGE.into()));
    }

    /// The right to the sign-in screen is for an account that the administrator
    /// names.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_sign_in_screen_has_flags_of_its_own() {
        for (args, expected) in [
            (
                &["--serve", "--before-sign-in"][..],
                Action::ServeBeforeSignIn,
            ),
            (
                &["--install-service", "--serve", "--before-sign-in"],
                Action::InstallBeforeSignIn,
            ),
            (
                &[sign_in::INSTALL_FLAG, "anna"],
                Action::InstallSignInAccess("anna".into()),
            ),
            (&[sign_in::REMOVE_FLAG], Action::RemoveSignInAccess),
            (&[sign_in::WITH_DESKTOP_FLAG], Action::StartWithDesktop),
        ] {
            assert_eq!(action(args), Ok(expected));
        }
        for args in [
            &[sign_in::INSTALL_FLAG][..],
            &["--before-sign-in"],
            &["--install-service", "--before-sign-in"],
            &["--uninstall-service", "--serve", "--before-sign-in"],
        ] {
            assert_eq!(action(args), Err(USAGE.into()));
        }
    }
}
