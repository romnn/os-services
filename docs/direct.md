# Connect directly

A viewer can show and control another computer straight over [Tailscale](https://tailscale.com), without a device in between. The viewer is [jetkvm-desktop](https://github.com/romnn/jetkvm-desktop-rs).

This guide goes from nothing to the first picture. **The other computer** is the one that you want to see, and **your computer** is the one that you sit at.

- **The other computer** runs [Linux](#on-linux), [Windows 11](#on-windows), or [macOS 12.3 or later](#on-a-mac).
- **It has a display,** or [something that stands in for one](direct-details.md#without-a-monitor).
- **Someone has signed in there.** Nobody can connect before that, so not right after a restart either.
- **It is awake.** A computer that sleeps cannot be reached.

[The details](direct-details.md) say what works on each system, from the keyboard to the microphone.

## Before you start

1. On both computers, install [Tailscale](https://tailscale.com/download), and sign in to the same network. On Linux, this command signs you in:

   ```sh
   sudo tailscale up
   ```

2. On your computer, install the viewer, with Homebrew or [without it](https://github.com/romnn/jetkvm-desktop-rs#install):

   ```sh
   brew install romnn/tap/jetkvm-desktop
   ```

3. Decide who can connect, as the next section says. The service asks for no password.

## Who can connect

> [!WARNING]
> As soon as the service runs, every computer in your Tailscale network can see and control the other computer.

Such a computer also reads and replaces the clipboard, sends files, hears the sound and, on Linux, talks to programs. With [`--terminal`](direct-details.md#terminal), it can open a shell as you, also while the screen is locked.

Tailscale encrypts the connection, and its [access controls](https://tailscale.com/kb/1018/acls) decide who reaches the service. This rule allows only your own devices:

```json
{
  "grants": [
    { "src": ["autogroup:member"], "dst": ["autogroup:self"], "ip": ["8080"] }
  ]
}
```

Rules only add to each other, so it has no effect until you remove the default one, which allows everything. In the same edit, add rules for the other connections that you need, such as SSH and a JetKVM, or you lock yourself out.

The service cannot tell apart who uses an address of the network. So once a computer may connect, all of these can:

- every program and every user on it
- every container on it, which Docker by default lets out under the address of the computer
- every device in a network whose router passes connections on under its own address

A device with a [tag](https://tailscale.com/kb/1068/tags) belongs to no user, so the rule above leaves it out. Give a tag to a server whose programs or containers must not reach your desktop.

Nothing on the screen of the other computer tells that a viewer is connected. The [log](troubleshooting.md#logs) names each one. A JetKVM at that computer is another way in: whoever connects to that sees and controls the computer at the same time.

## On Linux

This needs a desktop with systemd. [A computer with an ARM processor](install.md#computers-with-an-arm-processor) works too, but nobody has tried a real one yet.

Some steps depend on the computer:

- **Wayland or X11?** In a terminal of the desktop, `echo "$XDG_SESSION_TYPE"` says which one it is.
- **With NVIDIA's own driver and X11,** leave out steps 2 to 4. The service needs no rights and no restart there, only the encoder of the driver, NVENC. A display at [another graphics card](install.md#nvidia) of the computer still needs steps 2 and 4.
- **Over SSH,** do the steps as the user of the desktop. This user also has to be signed in at the computer, again after the restart in step 4, unless [the desktop does that by itself](direct-details.md#without-a-monitor). In GNOME and KDE, `systemctl --user is-active graphical-session.target` then says `active`, and the service starts at once. Otherwise it starts at the next sign-in there.

### With Homebrew

1. Install the service with [Homebrew](https://docs.brew.sh/Homebrew-on-Linux), or [without it](#without-homebrew):

   ```sh
   brew install romnn/tap/os-services
   ```

   If `ipkvm-os-services --version` says that a library is missing, [install the graphics libraries](install.md#linux) of your system.

2. Let it see the screen. **Every program that you run can then read the screen too,** at any time.

   ```sh
   sudo "$(command -v ipkvm-os-services)" --install-linux-capture-access
   sudo usermod -aG ipkvm-capture "$USER"
   ```

3. On a Wayland desktop, let it use the keyboard and the mouse. **Every program that you run can then type and click everywhere on this computer:** in every window, in a password prompt and at the sign-in screen, whoever is signed in.

   ```sh
   sudo "$(command -v ipkvm-os-services)" --install-linux-input-access
   ```

   An X11 desktop allows that to every program anyway.

4. Restart the computer, so that both count. Signing out for a moment is not enough, because some of your programs go on running then.

5. Start the service, now and each time you sign in:

   ```sh
   ipkvm-os-services --install-service --serve
   ```

6. On your computer, start the viewer with the address that `tailscale ip -4` prints on the other one, and port 8080:

   ```sh
   jetkvm-desktop 100.64.0.7:8080
   ```

   Without an address, it lists what it finds in your networks. Choose the other computer under **Found**.

You now see the desktop, and can type and click there. If not, [Troubleshooting](troubleshooting.md) goes on from what you see.

### Without Homebrew

Download the file that ends in `linux_amd64.AppImage`, or in `linux_arm64.AppImage` for ARM, from the [latest release](https://github.com/romnn/os-services/releases/latest). In the folder with the file, these commands take the place of steps 1 to 3 and 5 above, which say what they allow. The first two start the service if the desktop runs, so decide [who can connect](#who-can-connect) before. **With NVIDIA's own driver and X11,** stop after those two, and go on with step 6.

```sh
# Installs it for you, and starts it now and each time you sign in
chmod +x os-services_*.AppImage
./os-services_*.AppImage --install-service --serve

# Lets it see the screen
sudo ~/.local/share/ipkvm-os-services/app/AppRun --install-linux-capture-access
sudo usermod -aG ipkvm-capture "$USER"

# Only for a Wayland desktop: lets it use the keyboard and the mouse
sudo ~/.local/share/ipkvm-os-services/app/AppRun --install-linux-input-access
```

Then restart the computer, sign in there, and go on with step 6.

The program is now `~/.local/share/ipkvm-os-services/app/AppRun`. Use that where this guide says `ipkvm-os-services`. You can delete the AppImage. If it did not start, see [what it needs](install.md#linux).

### Without a desktop environment, or without systemd

- **A window manager alone,** such as sway or i3, may not start the service. Then put the command of step 5 into its configuration, with the [full path](install.md#where-the-program-is) of the program.
- **Without systemd,** the service cannot start by itself. Start it by hand with `ipkvm-os-services --serve`, in a terminal of the desktop.

### What to know on Linux

When the screen sleeps on Linux, as after a time without input or when you lock it, the viewer stays connected and says that there is no picture. A key or a mouse move wakes the screen, as at the computer itself.

On Linux, a viewer sees and controls only your own desktop. While another user has the screen, as after **Switch User**, the viewer has no picture and says so, and the picture comes back with your desktop. The service then tells the viewer that neither the keyboard nor the mouse works, and one that also reaches a KVM can switch to it. If the viewer keeps the direct connection, your clipboard, files, your sound and a shell go on. It still sees the sign-in screen, because some desktops lock the screen with that. This needs systemd-logind: without it, a viewer sees and controls whatever the screen shows. On a computer that several people use at the same time, each at a seat of their own, the service looks only at who has the first seat.

## On Windows

1. Download the file that ends in `windows_amd64_setup.exe`, or in `windows_arm64_setup.exe` for ARM, from the [latest release](https://github.com/romnn/os-services/releases/latest), and run it. It needs no administrator. It is not signed, so Windows may warn you.

   The setup also starts the service for a JetKVM, which does nothing without one.

2. Open **PowerShell**, but not as an administrator: the limits below hold only for a service without those rights. Start the service, now and each time you sign in:

   ```powershell
   & "$env:LOCALAPPDATA\IP-KVM OS Services\ipkvm-os-services.exe" --install-service --serve
   ```

   Windows asks for no permission. If its firewall asks about the program, allow it.

3. On your computer, start the viewer with the address that `tailscale ip -4` prints on the other one, and port 8080:

   ```sh
   jetkvm-desktop 100.64.0.7:8080
   ```

   Without an address, it lists what it finds in your networks. Choose the other computer under **Found**.

You now see the desktop, and can type and click there. If not, [Troubleshooting](troubleshooting.md) goes on from what you see.

### What to know on Windows

These do not work, because Windows allows them only to programs that Microsoft or an administrator trusts. Someone at the computer can do them, and so can a JetKVM:

- **The lock screen and the sign-in screen.** The viewer says that the computer is locked, and has no picture until someone unlocks it. So do not lock it from the viewer. Windows also locks it on its own, unless **Settings > Accounts > Sign-in options > If you've been away, when should Windows require you to sign in again?** is **Never**. **Anyone who can touch the computer can then use it as you,** so choose that only where nobody else gets to it.
- **The question whether an app may make changes**, for which the screen turns dark while Windows shows it on its secure desktop, as it does by default. The viewer says so, and the picture returns once someone has answered. Where Windows is set to ask on the normal desktop instead, the viewer sees the question, but cannot answer it.
- **Typing and clicking in a program that runs as an administrator**, such as Task Manager or an installer. You see its window, but it takes nothing. While it is in front, the other windows take nothing from the viewer either, not even a click, the pointer stays where it is, and a display that is off does not turn on. Someone at the computer has to bring another window to the front or close it, or use a JetKVM.
- **Ctrl+Alt+Delete.**

While Windows is locked, asks for permission on its secure desktop, or shows the desktop of another user, the service tells the viewer that neither the keyboard nor the mouse works. A viewer that also reaches a KVM can switch to it. If the viewer keeps the direct connection, clipboard, files and, with `--terminal`, shells go on. The sound stops only while another user has the screen.

Nobody has tried this on a real Windows computer yet, with a graphics card that encodes the picture, or with several displays. It works in virtual machines with one display, where the processor encodes.

## On a Mac

1. If the Mac already has **IP-KVM OS Services** from JetKVM, [remove it](install.md#remove) first, because Homebrew does not replace it.

   Install the service with [Homebrew](https://brew.sh):

   ```sh
   brew install romnn/tap/os-services
   ```

   This also puts **IP-KVM OS Services** into **Applications**, since macOS gives permissions only to an app. Do not open it: that starts the service for a JetKVM.

2. Start the service, now and each time you sign in:

   ```sh
   ipkvm-os-services --install-service --serve
   ```

   macOS may say that the app added items that run in the background.

3. macOS asks for two permissions. Turn on **IP-KVM OS Services** for both in **System Settings > Privacy & Security**:

   | For the viewer to | Turn it on in |
   | --- | --- |
   | see the screen and, from macOS 13 on, hear the sound | **Screen & System Audio Recording**, or up to macOS 13 **Screen Recording** |
   | use the keyboard and the mouse | **Accessibility** |

   macOS 27.0 to 27.2 calls the second one **Device Control and Data Access**. From 27.3 on it is **System & App Protection Override**. If the app is not in that list, add it. Then click **Bypass System Protections**, so that the viewer can control the whole desktop.

4. Run the command of step 2 again. The permissions count from then on.

5. Read the log, `~/Library/Logs/IP-KVM OS Services/direct.log`. It says which permission is still missing, and at which address the service waits:

   ```text
   direct: waiting for a viewer at 100.64.0.7:8080
   ```

6. On your computer, start the viewer with that address:

   ```sh
   jetkvm-desktop 100.64.0.7:8080
   ```

   Without an address, it lists what it finds in your networks. Choose the other computer under **Found**.

You now see the desktop, and can type and click there. If not, [Troubleshooting](troubleshooting.md) goes on from what you see.

### What to know on a Mac

- **Without the first permission,** a viewer gets neither picture nor sound. Without the second one, it cannot type or click, but it still sees the screen, exchanges clipboard text and sends files.
- **From macOS 15 on,** macOS asks again from time to time whether the app may go on recording the screen. Until someone allows that at the Mac, a viewer may get no picture.
- **If the service does not start after you sign in,** turn the app on in **System Settings > General > Login Items & Extensions**.
- **To keep the Mac awake,** look for **Prevent automatic sleeping** in its energy or battery settings.
- **A Mac without a display** has neither picture nor sound. An HDMI plug that stands in for a display helps.
- **A Mac with an Intel processor** has not been tried yet. Homebrew warns that it no longer supports such a Mac, but installs the service.

## Update

A running service keeps the old version until you start it again. If you use [the terminal](direct-details.md#terminal), add `--terminal` to the last command.

- **With Homebrew,** on Linux and a Mac:

  ```sh
  brew upgrade os-services
  ipkvm-os-services --install-service --serve
  ```

- **With the AppImage** of the new release, on Linux, after you deleted the old one:

  ```sh
  chmod +x os-services_*.AppImage
  ./os-services_*.AppImage --install-service --serve
  ```

- **On Windows,** run the new setup. It starts the service again, with `--terminal` if it had that.

On Linux, the log can then say that the installed capture helper is older than the service. Run the command that it names, and connect again.

On a Mac, the permissions stay, because every release is signed with the same certificate. A build of your own is not: remove it from both lists in the settings, and allow it again.

The service and the viewer need the [same major version](https://github.com/romnn/jetkvm-desktop-rs/blob/main/docs/connect.md#versions), the first of the three numbers. Otherwise the viewer says which of the two to update.

## Remove

[Remove](install.md#remove) has the steps for each system. The service for a JetKVM is another one, so you can remove only one of them.
