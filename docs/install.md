# Install IP-KVM OS Services

This page is for a computer that a JetKVM is plugged into. To show a computer without one, follow [Connect directly](direct.md). [Where the program is](#where-the-program-is), [Update](#update) and [Remove](#remove) are for both.

The service runs in the desktop session of the user who is signed in on the computer that the KVM is connected to. The operating system starts the service when that user signs in. If the service fails, it starts again after a few seconds. You change all settings in the KVM's web UI. The service has no settings of its own. When the service sends no video, the KVM shows the video from its HDMI capture, and the clipboard, the terminal and file transfer still work.

## Get the installer

First turn on **Settings > OS Services > Enable OS Services** on the JetKVM's web page. Without that, the service finds no KVM.

| OS | Installer |
|---|---|
| Windows | The file of the [latest release](https://github.com/romnn/os-services/releases/latest) that ends in `windows_amd64_setup.exe`, or in `windows_arm64_setup.exe` for ARM |
| macOS | [Homebrew](https://brew.sh), with `brew install romnn/tap/os-services` |
| Linux | The file of the [latest release](https://github.com/romnn/os-services/releases/latest) that ends in `linux_amd64.AppImage`, or in `linux_arm64.AppImage` for ARM |

After you install the service, allow the KVM. See [Allow the KVM](#allow-the-kvm).

For video, the computer needs a display: the KVM's display over HDMI, or a display of the computer itself, such as a laptop panel or a monitor.

## Windows

Run the installer. It installs the service for the current user, in `%LOCALAPPDATA%\IP-KVM OS Services`, and starts it. The service then starts each time you sign in. The installer is not signed, so Windows may warn you.

The graphics card encodes the video, with Quick Sync (Intel), NVENC (NVIDIA) or AMF (AMD). If none of them opens, as in most virtual machines, the CPU encodes the video, up to 3840x2160. While the screen moves, that takes about one core at 1920x1080.

On a computer with an ARM processor, the CPU always encodes the video. A session with a simulated KVM works on one of GitHub's computers, but nobody has tried it on a real one yet.

## macOS

1. If the Mac already has **IP-KVM OS Services** from JetKVM, [remove it](#remove) first, because Homebrew does not replace it. Then run `brew install romnn/tap/os-services`, which puts the app into **Applications**.
2. Open **IP-KVM OS Services** from **Applications**. The app starts the service and shows a confirmation. The service then starts each time you sign in.
3. Give the service the Screen Recording permission. macOS asks for it the first time that the service connects to the KVM. If you do not see the request, open **System Settings > Privacy & Security > Screen & System Audio Recording** and turn on **IP-KVM OS Services**.

Without the permission, the KVM shows its HDMI capture.

The [screen elements](#screen-elements) need one more permission.

Homebrew also has the app for a Mac with an Intel processor. Nobody has tried that one with a KVM yet.

## Linux

1. Make the AppImage executable, and open it:

   ```sh
   chmod +x os-services_*.AppImage
   ./os-services_*.AppImage
   ```

   The service copies its files to `~/.local/share/ipkvm-os-services` and starts from there. The applications menu gets the entry **IP-KVM OS Services**. You can then delete the AppImage.
2. At **Allow USB access?**, click **Allow USB Access** and enter an administrator password. The service installs the USB access rule and the capture helper, adds you to the `ipkvm-capture` group, and connects to the KVM.
3. Restart the computer. Capture needs the new group membership. Signing out for a moment is not enough, because some of your programs go on running then.

To install the parts one at a time, for example for other users, run these commands:

```sh
sudo ~/.local/share/ipkvm-os-services/app/AppRun --install-linux-usb-access
sudo ~/.local/share/ipkvm-os-services/app/AppRun --install-linux-capture-access
sudo usermod -aG ipkvm-capture "$USER"
```

**Every program that a member of the group `ipkvm-capture` runs can read the screen at any time**, whoever is signed in, and also at the sign-in screen. Otherwise, a program on a Wayland desktop has to ask you first.

If the AppImage does not start or shows an error, check that the computer has what it needs:

- glibc 2.35 or newer, for example Debian 12, Ubuntu 22.04 or Fedora 36 and newer. On an older system, the AppImage does not start.
- The VAAPI, EGL and GLES libraries of the computer. These libraries must match the graphics drivers, so the AppImage does not include them. A desktop installation has them. On a minimal installation, install them first. For example, on Ubuntu:

  ```sh
  sudo apt install libva2 libva-drm2 libegl1 libgles2
  ```

- For the video, Linux 5.7 or newer, or an older kernel to which its maker added `DRM_IOCTL_MODE_GETFB2`. An X11 session on the NVIDIA proprietary driver does not need this.
- FUSE, only to open the AppImage. If the AppImage reports a FUSE error, run it with `--appimage-extract-and-run` as the first option, or install the `fusermount3` program (the `fuse3` package on Debian and Ubuntu). The installed service does not use FUSE.
- `zenity` for the dialogs, which only a KVM needs. Without `zenity`, run `sudo ~/.local/share/ipkvm-os-services/app/AppRun --install-linux-access` in place of step 2, and [allow the KVM](#allow-the-kvm) from a terminal.

### Window managers and computers without systemd

The service starts at sign-in through the systemd user unit and the autostart entry of the desktop. Two kinds of computer need more:

- **A window manager without a desktop environment, such as sway or i3.** Some of them run no autostart entries. If the service does not start when you sign in, start it from the configuration of the window manager. For sway and i3, add this line to the configuration file:

  ```
  exec ~/.local/share/ipkvm-os-services/app/AppRun --install-service
  ```

  To [connect directly](direct.md), add `--serve` to it.

- **A computer without systemd,** behind a KVM. The install needs no extra step. The autostart entry starts the program, and the program keeps the service running: it starts the service again after a failure and after an update. The log is the file `~/.local/state/ipkvm-os-services/service.log`.

### Video encoders on Linux

On Linux, the GPU encodes the video with VAAPI (Intel and AMD) or NVENC (NVIDIA). If the GPU has no H.264 encoder, the CPU encodes the video, which takes about one core while the screen moves. Only [NVIDIA's own driver with X11](#nvidia) needs the encoder of the card. On Fedora, the `openh264` package lets the GPU do a part of the work, and with AMD graphics, `mesa-va-drivers-freeworld` from RPM Fusion all of it.

### Computers with an ARM processor

The service also runs on 64-bit ARM, such as servers and single-board computers. Its tests pass there on one of GitHub's computers, but nobody has tried it on a real board yet.

An AMD card encodes with VAAPI, and an NVIDIA card with NVENC, as on x86-64. The service does not use the encoders of boards, such as that of a Jetson. There the CPU encodes, if it can read the picture of the display. Drivers such as those for Raspberry Pi, Rockchip and Apple computers may keep the picture in a layout that only the GPU can turn into pixels, and nobody knows yet where that works.

### NVIDIA

On the NVIDIA proprietary driver, the service sends video in Wayland and X11 sessions. In an X11 session, it copies the picture from the X server and does not use the capture helper. Only NVENC can encode this copy, so without NVENC there is no video. A display that another GPU of the computer drives, such as a laptop panel at an Intel one, still needs the helper.

The GPU that shows the display also encodes the video. If `CUDA_VISIBLE_DEVICES` is set and leaves out that GPU, start the service without the variable.

## Screen elements

The KVM can read the windows on the display and the controls of the focused window as text. A program that operates the computer through the KVM, such as an AI agent, uses this text together with a screenshot. The KVM has a setting that turns this function on. The service only reads: the clicks and the keys come from the mouse and the keyboard of the KVM.

| OS | What the service needs |
|---|---|
| Windows | Nothing more. |
| macOS | The Accessibility permission. macOS asks for it when the KVM turns the function on. If you do not see the request, open **System Settings > Privacy & Security > Accessibility** and turn on **IP-KVM OS Services**. |
| Linux | An X11 session, and applications that have AT-SPI, the accessibility interface of the Linux desktop. GTK, Qt and Chromium applications have it. On a Wayland session, the service does not offer the function, because AT-SPI gives no positions on the screen there. |

On Linux, the service turns on the accessibility support of the desktop session when the KVM turns the function on, as a screen reader does. Some applications make their controls available only then.

## Allow the KVM

When a KVM connects for the first time, the service shows the **Allow this KVM?** dialog with the KVM's fingerprint. The KVM's web UI shows its fingerprint in the OS Services settings.

1. Compare the two fingerprints.
2. If they are the same, click **Allow** (**Yes** on Windows). The settings then say **Connected**. If they are different, click **Don't Allow** (**No** on Windows).

Each user of the computer allows the KVM one time.

To allow or remove a KVM from a terminal, run one of these commands as the desktop user:

```sh
ipkvm-os-services --approve-kvm <fingerprint>
ipkvm-os-services --forget-kvm <fingerprint>
```

If you remove a KVM that is connected, the service ends its session in approximately one second. The **Allow this KVM?** dialog then shows again.

## Where the program is

Some steps in this document and in [Troubleshooting](troubleshooting.md) run the program from a terminal. Only Homebrew adds the program to the `PATH`. Otherwise, use the full path:

| OS | Program |
|---|---|
| Windows | `& "$env:LOCALAPPDATA\IP-KVM OS Services\ipkvm-os-services.exe"` in PowerShell |
| macOS | `"/Applications/IP-KVM OS Services.app/Contents/MacOS/ipkvm-os-services"` |
| Linux | `~/.local/share/ipkvm-os-services/app/AppRun` |

On Linux, `~/.local/share`, `~/.config` and `~/.local/state` are elsewhere if you set `XDG_DATA_HOME`, `XDG_CONFIG_HOME` or `XDG_STATE_HOME`.

## Update

A JetKVM does not update this fork: it has the packages of [the original](https://github.com/jetkvm/os-services), which cannot [connect directly](direct.md). So install each new [release](https://github.com/romnn/os-services/releases/latest) yourself. A service that runs keeps the old version until it starts again, which these steps do.

- **Windows:** Run the new installer over the old version. It starts the service again, and also the one for a direct connection if you use that.
- **macOS:** Run `brew upgrade os-services`. Then open the app, or run [the command for a direct connection](direct.md#update).
- **Linux:** Open the AppImage of the new release. For a direct connection, [start it with two options](direct.md#update). With both services, do both.

If the new version carries a newer capture helper, only an administrator can install that on Linux. Behind a JetKVM, the service shows the dialog **Update the screen capture helper**: click **Update Helper** and enter an administrator password. Until then, the KVM shows its HDMI capture, and the other services work. See [Troubleshooting](troubleshooting.md#linux) if the dialog is closed.

## Remove

There are two services, the one for a JetKVM and the one for a [direct connection](direct.md). `--uninstall-service` removes the first, and `--uninstall-service --serve` the second. To keep one of them, run only the command for the other, and stop there.

### Remove on Windows

1. Remove **IP-KVM OS Services** in **Settings > Apps**. The uninstaller removes both services. It keeps the logs and the list of allowed KVMs.
2. Optional: Delete the logs and the list of allowed KVMs. In PowerShell:

   ```powershell
   Remove-Item -Recurse "$env:LOCALAPPDATA\IP-KVM OS Services"
   Remove-Item -Recurse "$env:LOCALAPPDATA\ipkvm-os-services"
   ```

To remove only one service, run one of these in PowerShell instead:

```powershell
# The one for a direct connection
& "$env:LOCALAPPDATA\IP-KVM OS Services\ipkvm-os-services.exe" --uninstall-service --serve

# The one for a JetKVM
& "$env:LOCALAPPDATA\IP-KVM OS Services\ipkvm-os-services.exe" --uninstall-service
```

### Remove on macOS

1. Remove the services. This works for the app from JetKVM too:

   ```sh
   service="/Applications/IP-KVM OS Services.app/Contents/MacOS/ipkvm-os-services"

   # The one for a direct connection, which the app from JetKVM does not have
   "$service" --uninstall-service --serve

   # The one for a JetKVM
   "$service" --uninstall-service
   ```

2. Remove the app with `brew uninstall os-services`, or move the one from JetKVM from **Applications** to the Trash.
3. Open **System Settings > Privacy & Security**. In each list that has **IP-KVM OS Services**, select it, and click the remove button (**−**):
   - **Screen & System Audio Recording**
   - **Accessibility**, which macOS 27 calls **Device Control and Data Access**, and from 27.3 on **System & App Protection Override**
4. Optional: Delete the logs and the list of allowed KVMs:

   ```sh
   rm -rf ~/Library/Logs/IP-KVM\ OS\ Services
   rm -rf ~/Library/Application\ Support/ipkvm-os-services
   ```

If you deleted the app before step 1, macOS tries to start the services each time you sign in. Remove them by hand:

```sh
launchctl bootout gui/$(id -u)/com.jetkvm.os-services.direct
launchctl bootout gui/$(id -u)/com.jetkvm.os-services
rm -f ~/Library/LaunchAgents/com.jetkvm.os-services.direct.plist
rm -f ~/Library/LaunchAgents/com.jetkvm.os-services.plist
```

### Remove on Linux

1. Remove the services:

   ```sh
   # The one for a direct connection
   ~/.local/share/ipkvm-os-services/app/AppRun --uninstall-service --serve

   # The one for a JetKVM
   ~/.local/share/ipkvm-os-services/app/AppRun --uninstall-service
   ```

   With Homebrew, the program is `ipkvm-os-services`.

2. Delete the program:

   ```sh
   # From an AppImage
   rm -r ~/.local/share/ipkvm-os-services

   # With Homebrew
   brew uninstall os-services
   ```

3. All users of the computer share the access to the screen, to the keyboard and the mouse, and to the KVM's USB device. If no other user needs these, delete them, and restart the computer:

   ```sh
   sudo rm -f /usr/local/libexec/drmtap-helper /usr/local/libexec/drmtap-helper.version
   sudo rm -f /etc/udev/rules.d/70-ipkvm-os-services.rules
   sudo rm -f /etc/udev/rules.d/71-ipkvm-direct-input.rules
   sudo groupdel ipkvm-capture
   sudo groupdel ipkvm-input
   ```

   A group that was never made gives an error, which means nothing.

4. Optional: Delete the list of allowed KVMs and, on a computer without systemd, the log:

   ```sh
   rm -rf ~/.config/ipkvm-os-services ~/.local/state/ipkvm-os-services
   ```

If you deleted the program before step 1, the desktop tries to start the services each time you sign in. Remove them by hand:

```sh
systemctl --user disable --now ipkvm-os-services-direct.service ipkvm-os-services.service
rm -f ~/.config/systemd/user/ipkvm-os-services{-direct,}.service
rm -f ~/.config/autostart/ipkvm-os-services{-direct,}.desktop
rm -f ~/.local/share/applications/ipkvm-os-services.desktop
systemctl --user daemon-reload
```

On a computer without systemd, run only the last two `rm` commands.
