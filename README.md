<h1 align="center">IP-KVM OS Services</h1>

<p align="center">Remote desktop server for Linux, Windows and macOS.</p>

<p align="center">
    <a href="#connect-directly">Connect directly</a> ·
    <a href="#behind-a-jetkvm">Behind a JetKVM</a> ·
    <a href="#documentation">Documentation</a>
</p>

<p align="center">
    <a href="https://github.com/romnn/os-services/actions/workflows/build.yml"
        ><img
            alt="build status"
            src="https://img.shields.io/github/actions/workflow/status/romnn/os-services/build.yml?branch=main&label=build"
    /></a>
</p>

IP-KVM OS Services is a small program for a computer with Linux, macOS or Windows 11. It sends the screen to another computer, and takes the keyboard and the mouse from there.

There are two ways to use it, and you need only one:

- **Directly, over [Tailscale](https://tailscale.com).** You need no other device: [jetkvm-desktop](https://github.com/romnn/jetkvm-desktop-rs) on your computer shows the other one. At home, it also [works without Tailscale](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/local-network/). This is what this fork adds to [the original](https://github.com/jetkvm/os-services).
- **Behind a [JetKVM](https://jetkvm.com),** a small device that is plugged into the computer. The program gives it what its hardware cannot: the picture in up to 3840x2160, a shared clipboard, files, a terminal, and the windows and controls on the screen as text.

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

- **Working on another computer of your own,** with its sound, a shared clipboard, files and a shell.
- **A virtual machine,** also one without a graphics card. The processor then encodes the picture.
- **Both ways at once:** the viewer shows the computer directly, and [changes to the JetKVM](https://romnn.github.io/jetkvm-desktop-rs/docs/jetkvm/both/) by itself when that fails.

Not for:

- **A computer that nobody has signed in to,** without a JetKVM. The program starts when you sign in, so it shows no BIOS, and nothing right after a restart. It can show the sign-in screen too, [on Linux](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/sign-in-screen/) and [on a Mac](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/mac/#before-you-sign-in).
- **Administering Windows without a JetKVM.** [Some things](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/windows/#what-does-not-work) do not work: the lock screen, questions whether an app may make changes, and input to programs that run as an administrator.
- **Several viewers at once.** Each of the two ways has one. A new one asks before it takes over, except on a JetKVM.
- **A JetKVM that keeps OS Services up to date.** It does that for [the original](https://github.com/jetkvm/os-services), but not for this fork.

## Connect directly

OS Services lets in only the viewers that you paired with it, each of them once, with a code. Whoever is in can do nearly all that you can do at that computer, so pair only devices of people whom you would let sit at it. [Who can connect](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/who-can-connect/) has the details.

1. Install [Tailscale](https://tailscale.com/download) on both computers, and sign in to the same network. On your computer, install the viewer, with `brew install romnn/tap/jetkvm-desktop` or [without Homebrew](https://romnn.github.io/jetkvm-desktop-rs/docs/getting-started/install/).

2. On the other computer, install OS Services and start it.

   **On Linux,** with [Homebrew](https://brew.sh), or [without it](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/linux/#without-homebrew):

   ```sh
   brew install romnn/tap/os-services
   ```

   Let it see the screen and, on a Wayland desktop, type and click. **Every program that you run can then do that too.** Over SSH, or with NVIDIA graphics, [some steps differ](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/linux/).

   ```sh
   sudo "$(command -v ipkvm-os-services)" --install-linux-capture-access
   sudo usermod -aG ipkvm-capture "$USER"

   # Only for Wayland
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

   macOS asks for [two permissions](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/mac/#set-it-up). Allow both, and run the second command again.

   **On Windows,** download the file that ends in `windows_amd64_setup.exe`, or in `windows_arm64_setup.exe` for ARM, from the [latest release](https://github.com/romnn/os-services/releases/latest), and run it. Then open **PowerShell**, but not as an administrator:

   ```powershell
   & "$env:LOCALAPPDATA\IP-KVM OS Services\ipkvm-os-services.exe" --install-service --serve
   ```

   The last command shows a code of eight digits, which is valid for two minutes, and the command for another one.

3. On your computer, start the viewer with the name of the other computer in Tailscale:

   ```sh
   jetkvm-desktop office
   ```

   The viewer asks for the code, and from then on the two computers know each other.

   Tailscale's app shows the name, and `tailscale status` lists it. Without a name, the viewer lists what it finds in your networks: choose the other computer under **Found**.

[See and remove viewers](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/who-can-connect/#see-and-remove-viewers) shows who may connect, and how to take that back.

[Connect directly](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/) has the details, and [Troubleshooting](https://romnn.github.io/jetkvm-desktop-rs/docs/help/troubleshooting/) what to do if there is no picture.

## Behind a JetKVM

This works with a [JetKVM](https://github.com/jetkvm/kvm) from firmware 0.5.11 on, and with a [JetKVM Mini](https://github.com/jetkvm/mini).

1. On the JetKVM's web page, turn on **Settings > OS Services > Enable OS Services**.

2. Install OS Services on the computer that the JetKVM is plugged into:

   - **On Windows,** run only the setup of step 2 above, not the command after it.
   - **On a Mac,** run `brew install romnn/tap/os-services`, open **IP-KVM OS Services** in **Applications**, and allow it to record the screen.
   - **On Linux,** download the file that ends in `linux_amd64.AppImage`, or in `linux_arm64.AppImage` for ARM, from the [latest release](https://github.com/romnn/os-services/releases/latest), and open it:

     ```sh
     chmod +x os-services_*.AppImage
     ./os-services_*.AppImage
     ```

     At **Allow USB access?**, click **Allow USB Access**. Restart the computer after step 3.

3. At **Allow this KVM?**, allow it only if the fingerprint is the one in the JetKVM's settings, which then say **Connected**.

## What it runs on

| System | Processor | Video encoder |
| --- | --- | --- |
| Linux | x64 or ARM | Intel, AMD or NVIDIA graphics, or else the processor |
| macOS 12.3 or later | Apple silicon or Intel | The Mac's own, or else the processor |
| Windows 11 | x64 or ARM | Intel, AMD or NVIDIA graphics, or else the processor |

Nobody has tried these on the real thing yet:

- **A real Windows computer, shown directly.** It works in virtual machines, where the processor encodes the picture.
- **A Mac with an Intel processor.** The tests pass on GitHub's.
- **An ARM computer with Linux or Windows.** The tests pass on GitHub's.

## Documentation

The [documentation](https://romnn.github.io/jetkvm-desktop-rs/) covers this program and `jetkvm-desktop` together:

- **[Connect directly](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/):** each system from nothing to the first picture, and who can connect
- **[OS Services behind a JetKVM](https://romnn.github.io/jetkvm-desktop-rs/docs/behind-jetkvm/):** how to install it, also if you use only the browser
- **[Keep it running](https://romnn.github.io/jetkvm-desktop-rs/docs/run/):** updating, restarting, the logs and removing
- **[Troubleshooting](https://romnn.github.io/jetkvm-desktop-rs/docs/help/troubleshooting/):** what to do about what you see, and what the messages in the logs mean

In this repository:

- **[Security](SECURITY.md):** what the program can do, and how to report a vulnerability
- **[Protocol](PROTOCOL.md):** between the program and any KVM that wants to use it
- **[Development](docs/development.md):** building, testing and releasing

## License

MIT
