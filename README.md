<h1 align="center">IP-KVM OS Services</h1>

<p align="center">Lets another computer show and control this one.</p>

<p align="center">
    <a href="#connect-directly">Connect directly</a> ·
    <a href="#behind-a-kvm">Behind a KVM</a> ·
    <a href="#documentation">Documentation</a>
</p>

<p align="center">
    <a href="https://github.com/romnn/os-services/actions/workflows/build.yml"
        ><img
            alt="build status"
            src="https://img.shields.io/github/actions/workflow/status/romnn/os-services/build.yml?branch=main&label=build"
    /></a>
</p>

IP-KVM OS Services is a small program for a computer with Linux, macOS or Windows 11. It sends the screen to another computer, and takes the keyboard and the mouse from there. It also shares the clipboard, receives files and can open a shell.

There are two ways to use it, and you need only one:

- **Directly, over [Tailscale](https://tailscale.com).** You need no KVM: [jetkvm-desktop](https://github.com/romnn/jetkvm-desktop-rs) on your computer shows the other one, with its sound. This is what this fork adds to [the original](https://github.com/jetkvm/os-services).
- **Behind a KVM,** such as a [JetKVM](https://jetkvm.com), which is plugged into the computer. The program gives the KVM what its hardware cannot: the picture in up to 3840x2160, a shared clipboard, files, a terminal, and the windows and controls on the screen as text.

<p align="center">
    <br />
    <picture>
        <source
            media="(prefers-color-scheme: light)"
            srcset="https://raw.githubusercontent.com/romnn/jetkvm-desktop-rs/main/docs/screenshots/hero-light.png"
        />
        <img
            width="90%"
            alt="Another computer's desktop in the viewer jetkvm-desktop, and beside it a window with the latency"
            src="https://raw.githubusercontent.com/romnn/jetkvm-desktop-rs/main/docs/screenshots/hero.png"
        />
    </picture>
    <br />
    A computer that runs OS Services, as jetkvm-desktop shows it.
    <br /><br />
</p>

Good for:

- **Working on another computer of your own,** with its picture, sound, keyboard, mouse and clipboard.
- **A virtual machine,** also one without a graphics card. The processor then encodes the picture.
- **Both ways at once:** the viewer shows the computer directly, and [changes to the JetKVM](https://github.com/romnn/jetkvm-desktop-rs#use-both) by itself when that fails.

Not for:

- **A computer that nobody has signed in to,** without a KVM. The program starts when you sign in, so it shows no BIOS, and nothing right after a restart.
- **Administering Windows without a KVM.** Windows keeps [some things](docs/direct.md#what-to-know-on-windows) from it: the lock screen, questions whether an app may make changes, and programs that run as an administrator.
- **Several viewers at once.** The last one to connect takes the place of the one before.
- **A KVM that keeps OS Services up to date.** It does that for [the original](https://github.com/jetkvm/os-services), but not for this fork.

## Connect directly

1. Install [Tailscale](https://tailscale.com/download) on both computers, and sign in to the same network. On your computer, install the viewer too, with `brew install romnn/tap/jetkvm-desktop` or [without Homebrew](https://github.com/romnn/jetkvm-desktop-rs#install).

> [!WARNING]
> After the next step, every computer in your Tailscale network can see and control the other computer, without a password. To allow only your own devices, see [Who can connect](docs/direct.md#who-can-connect).

2. On the other computer, install OS Services and start it.

   **On Linux,** with [Homebrew](https://brew.sh), or [without it](docs/direct.md#without-homebrew):

   ```sh
   brew install romnn/tap/os-services

   # Lets it see the screen, and every program that you run too
   sudo "$(command -v ipkvm-os-services)" --install-linux-capture-access
   sudo usermod -aG ipkvm-capture "$USER"

   # Only for a Wayland desktop: lets them type and click too
   sudo "$(command -v ipkvm-os-services)" --install-linux-input-access
   ```

   Restart the computer. Then start the service, now and each time you sign in:

   ```sh
   ipkvm-os-services --install-service --serve
   ```

   **On a Mac:**

   ```sh
   brew install romnn/tap/os-services
   ipkvm-os-services --install-service --serve
   ```

   macOS asks for [two permissions](docs/direct.md#on-a-mac). Allow both, and run the second command again.

   **On Windows,** download the file that ends in `windows_amd64_setup.exe`, or in `windows_arm64_setup.exe` for ARM, from the [latest release](https://github.com/romnn/os-services/releases/latest), and run it. Then open **Terminal**, but not as an administrator:

   ```powershell
   & "$env:LOCALAPPDATA\IP-KVM OS Services\ipkvm-os-services.exe" --install-service --serve
   ```

3. On your computer, start the viewer with the address that `tailscale ip -4` prints on the other one:

   ```sh
   jetkvm-desktop 100.64.0.7:8080
   ```

[Connect directly](docs/direct.md) has each step in detail, and [what to do if there is no picture](docs/troubleshooting.md#a-direct-connection-does-not-work).

## Behind a KVM

This works with a [JetKVM](https://github.com/jetkvm/kvm) from firmware 0.5.11 on, and with a [JetKVM Mini](https://github.com/jetkvm/mini). Install OS Services on the computer that the KVM is plugged into:

- **On Windows,** run the setup from step 2 above.
- **On a Mac,** run `brew install romnn/tap/os-services`, and open **IP-KVM OS Services** in **Applications**. Then allow it to record the screen, as macOS asks.
- **On Linux,** download the file that ends in `linux_amd64.AppImage`, or in `linux_arm64.AppImage` for ARM, from the [latest release](https://github.com/romnn/os-services/releases/latest), and open it:

  ```sh
  chmod +x os-services_*.AppImage
  ./os-services_*.AppImage
  ```

  At **Allow USB access?**, click **Allow USB Access** and enter an administrator password. Restart the computer afterwards, so that the KVM can show the screen.

It then asks **Allow this KVM?** Allow it only if the fingerprint is the same as the one in the KVM's OS Services settings.

[Install](docs/install.md) has more on each system.

## What it runs on

| System | Processor | Video encoder |
| --- | --- | --- |
| Linux | x64 or ARM | Intel, AMD or NVIDIA graphics, or else the processor |
| macOS 12.3 or later | Apple silicon or Intel | The Mac's own |
| Windows 11 | x64 or ARM | Intel, AMD or NVIDIA graphics, or else the processor |

Linux with NVIDIA's own driver and an X11 desktop always needs the encoder of the card.

Nobody has tried these on the real thing yet:

- **A real Windows computer, shown directly.** It works in virtual machines, where the processor encodes the picture.
- **A Mac with an Intel processor.** The tests pass on GitHub's.
- **An ARM computer with Linux or Windows.** The tests pass on GitHub's.

## Documentation

- **[Connect directly](docs/direct.md):** each system from nothing to the first picture, and who can connect
- **[Details of a direct connection](docs/direct-details.md):** the picture, the keyboard, the sound, the microphone, the clipboard, files and the terminal
- **[Install](docs/install.md):** behind a KVM, what each system needs, updating and removing
- **[Troubleshooting](docs/troubleshooting.md):** the logs, and what their messages mean
- **[Security](SECURITY.md):** what the program can do, and how to report a vulnerability
- **[Protocol](PROTOCOL.md):** between the program and any KVM that wants to use it
- **[Development](docs/development.md):** building, testing and releasing

## License

MIT
