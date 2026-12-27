# Install IP-KVM OS Services

The service runs in the desktop session of the user who is signed in on the computer that the KVM is connected to. The operating system starts the service when that user signs in. If the service fails, it starts again after a few seconds. You change all settings in the KVM's web UI. The service has no settings of its own. When the service sends no video, the KVM shows the video from its HDMI capture, and the clipboard, the terminal and file transfer still work.

## Get the installer

Each [release](https://github.com/jetkvm/os-services/releases/latest) has the installer for each operating system:

| OS | Installer |
|---|---|
| Windows | The `windows-x86_64-setup.exe` file |
| macOS | The `macos-aarch64.dmg` file, for Apple silicon |
| Linux | The `linux-x86_64.tar.gz` file, which contains the AppImage |

After you install the service, allow the KVM. See [Allow the KVM](#allow-the-kvm).

## Windows

Run the installer. It installs the service for the current user, in `%LOCALAPPDATA%\IP-KVM OS Services`, and starts it. The service then starts each time you sign in. To connect [without a KVM](direct.md#on-windows), register one more service.

The graphics card encodes the video, with Quick Sync (Intel), NVENC (NVIDIA) or AMF (AMD). If none of them opens, as in most virtual machines, the CPU encodes the video, up to 3840x2160. While the screen moves, that takes about one core at 1920x1080.

On a computer with an ARM processor, the CPU always encodes the video. Only the [releases of this fork](https://github.com/romnn/os-services/releases) have the installer for it. A session with a simulated KVM works on one of GitHub's computers, but nobody has tried it on a real one yet.

## macOS

1. Open the DMG and drag **IP-KVM OS Services** to **Applications**.
2. Open **IP-KVM OS Services** from **Applications**. The app starts the service and shows a confirmation. The service then starts each time you sign in.
3. Give the service the Screen Recording permission. macOS asks for it the first time that the service connects to the KVM. If you do not see the request, open **System Settings > Privacy & Security > Screen & System Audio Recording** and turn on **IP-KVM OS Services**.

Without the permission, the KVM shows its HDMI capture.

The [screen elements](#screen-elements) need one more permission.

The [releases of this fork](https://github.com/romnn/os-services/releases) also have the app for a Mac with an Intel processor, and `brew install romnn/tap/os-services` puts it into **Applications**. Nobody has tried that one with a KVM yet.

## Linux

1. Extract the `.tar.gz` file.
2. Open the AppImage from a file manager, or run `./<file>.AppImage`. The service copies its files to `~/.local/share/ipkvm-os-services` and starts from there. The applications menu gets the entry **IP-KVM OS Services**. You can then delete the AppImage.
3. At **Allow USB access?**, click **Allow USB Access** and enter an administrator password. The service installs the USB access rule and the capture helper, adds you to the `ipkvm-capture` group, and connects to the KVM.
4. Sign out and sign in again. Capture needs the new group membership.

To install the parts one at a time, for example for other users, run these commands:

```sh
sudo ~/.local/share/ipkvm-os-services/app/AppRun --install-linux-usb-access
sudo ~/.local/share/ipkvm-os-services/app/AppRun --install-linux-capture-access
sudo usermod -aG ipkvm-capture <user>
```

**Every program that a member of the group `ipkvm-capture` runs can read the screen at any time**, whoever is signed in, and also at the sign-in screen. Otherwise, a program on a Wayland desktop has to ask you first.

If the AppImage does not start or shows an error, check that the computer has what it needs:

- glibc 2.35 or newer, for example Debian 12, Ubuntu 22.04 or Fedora 36 and newer. On an older system, the AppImage does not start.
- The VAAPI, EGL and GLES libraries of the computer. These libraries must match the graphics drivers, so the AppImage does not include them. A desktop installation has them. On a minimal installation, install them first. For example, on Ubuntu:

  ```sh
  sudo apt install libva2 libva-drm2 libegl1 libgles2
  ```

- For the video, Linux 5.7 or newer, or an older kernel to which its maker added `DRM_IOCTL_MODE_GETFB2`. An X11 session on the NVIDIA proprietary driver does not need this.
- FUSE, only to open the AppImage. If the AppImage reports a FUSE error, run `./<file>.AppImage --appimage-extract-and-run`, or install the `fusermount3` program (the `fuse3` package on Debian and Ubuntu). The installed service does not use FUSE.
- `zenity` for the dialogs. Without `zenity`, use the commands in [Allow the KVM](#allow-the-kvm) and in step 3.

### Window managers and computers without systemd

The service starts at sign-in through the systemd user unit and the autostart entry of the desktop. Two kinds of computer need more:

- **A window manager without a desktop environment, such as sway or i3.** Some of them run no autostart entries. If the service does not start when you sign in, start it from the configuration of the window manager. For sway and i3, add this line to the configuration file:

  ```
  exec ~/.local/share/ipkvm-os-services/app/AppRun --install-service
  ```

- **A computer without systemd.** The install needs no extra step. The autostart entry starts the program, and the program keeps the service running: it starts the service again after a failure and after an update. The log is the file `~/.local/state/ipkvm-os-services/service.log`.

### Video encoders on Linux

On Linux, the GPU encodes the video with VAAPI (Intel and AMD) or NVENC (NVIDIA). If the GPU has no H.264 encoder, the CPU encodes the video, which takes about one core while the screen moves. On Fedora, the `openh264` package lets the GPU do a part of the work, and with AMD graphics, `mesa-va-drivers-freeworld` from RPM Fusion all of it.

### Computers with an ARM processor

The service also runs on 64-bit ARM, such as servers and single-board computers. Its tests pass there on one of GitHub's computers, but nobody has tried it on a real board yet. Only the [releases of this fork](https://github.com/romnn/os-services/releases) have the AppImage for it.

An AMD card encodes with VAAPI, and an NVIDIA card with NVENC, as on x86-64. The service does not use the encoders of boards, such as that of a Jetson. There the CPU encodes, if it can read the picture of the display. Drivers such as those for Raspberry Pi, Rockchip and Apple computers may keep the picture in a layout that only the GPU can turn into pixels, and nobody knows yet where that works.

### NVIDIA

On the NVIDIA proprietary driver, the service sends video in Wayland and X11 sessions. In an X11 session, it copies the picture from the X server and does not use the capture helper. Only NVENC can encode this copy, so without NVENC there is no video.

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
2. If they are the same, click **Allow** (**Yes** on Windows). If they are different, click **Don't Allow** (**No** on Windows).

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
| Windows | `"$env:LOCALAPPDATA\IP-KVM OS Services\ipkvm-os-services.exe"` (PowerShell) |
| macOS | `"/Applications/IP-KVM OS Services.app/Contents/MacOS/ipkvm-os-services"` |
| Linux | `~/.local/share/ipkvm-os-services/app/AppRun` |

## Update

This fork takes no update from a KVM: a KVM has JetKVM's packages, which would replace the program with one that cannot connect [without a KVM](direct.md). Install each new [release](https://github.com/romnn/os-services/releases) by hand, as the end of this section describes. The rest is about JetKVM's own program.

A KVM that implements the update service of the [protocol](../PROTOCOL.md#update-service) keeps the service up to date. The KVM sends each release over USB, so the computer needs no network access. The KVM selects the release and verifies its signature. The service checks the size and the hash of the package, installs it and starts again. The KVM decides when to update, so see the KVM's documentation for its update settings.

On macOS, the service also checks the code signature of the new app. A service from a release installs only an app that the same Developer ID team signed. The check needs no network access. If the check fails, the service keeps the installed version and reports the failure to the KVM.

The update starts the service again, so the video from the service stops for a few seconds.

The KVM can update a service that you installed with the Windows installer, the macOS app or the AppImage. On Linux, the update replaces the files in `~/.local/share/ipkvm-os-services`. A service that still runs from an AppImage, as releases up to 0.4.5 do, moves to this folder when the KVM updates it; you can then delete the AppImage.

The update cannot replace the capture helper in `/usr/local/libexec`, because only an administrator can. If the new version carries a newer helper, the service shows the dialog **Update the screen capture helper**. Click **Update Helper** and enter an administrator password. Until then, the KVM shows its HDMI capture, and the other services work. See [Troubleshooting](troubleshooting.md) if the dialog is closed.

On Linux, a release also checks who made the package. It installs the package only if the package carries a signature from the release key of the installed release. If the check fails, the service keeps the installed version and tells the KVM the reason. For this reason, a release does not install a development release, which has no signature.

On Windows, a service that has an Authenticode signature runs only an installer that the publisher of the service signed. It deletes any other installer and tells the KVM why. The Windows release has no Authenticode signature, so it does not do this check.

If the service cannot replace itself, for example because you do not have write access to its folder, update it manually with the installer from a [release](https://github.com/jetkvm/os-services/releases/latest):

- **Windows:** Install the new release over the old one. The installer starts the service again.
- **macOS:** Replace the app in **Applications**. Then open the app to start the service again. The service [without a KVM](direct.md#update-or-remove-on-a-mac) needs another command.
- **Linux:** Open the AppImage of the new release. It replaces the installed files and starts the service again.

## Remove

- **Windows:**
  1. Remove **IP-KVM OS Services** in **Settings > Apps**. The uninstaller removes the service. It keeps the log and the list of allowed KVMs.
  2. Optional: Delete the log and the list of allowed KVMs. In PowerShell:

     ```powershell
     Remove-Item -Recurse "$env:LOCALAPPDATA\IP-KVM OS Services"
     Remove-Item -Recurse "$env:LOCALAPPDATA\ipkvm-os-services"
     ```

- **macOS:**
  1. Remove the registration:

     ```sh
     "/Applications/IP-KVM OS Services.app/Contents/MacOS/ipkvm-os-services" --uninstall-service
     ```

     If you registered the service [without a KVM](direct.md#update-or-remove-on-a-mac), remove that too:

     ```sh
     "/Applications/IP-KVM OS Services.app/Contents/MacOS/ipkvm-os-services" --uninstall-service --serve
     ```

  2. Delete the app from **Applications**.
  3. Open **System Settings > Privacy & Security > Screen & System Audio Recording**. Select **IP-KVM OS Services**, and then click the remove button (**−**).
  4. Optional: Delete the list of allowed KVMs and the log:

     ```sh
     rm -r ~/Library/Application\ Support/ipkvm-os-services
     rm -r ~/Library/Logs/IP-KVM\ OS\ Services
     ```

  If you deleted the app before step 1, the registration stays, and macOS tries to start the service each time you sign in. Remove the registration by hand:

  ```sh
  launchctl bootout gui/$(id -u)/com.jetkvm.os-services
  rm ~/Library/LaunchAgents/com.jetkvm.os-services.plist
  ```

- **Linux:**
  1. Remove the registration:

     ```sh
     ~/.local/share/ipkvm-os-services/app/AppRun --uninstall-service
     ```

  2. Delete the files of the service:

     ```sh
     rm -r ~/.local/share/ipkvm-os-services
     ```

  3. Optional: Delete the list of allowed KVMs. On a computer without systemd, also delete the log:

     ```sh
     rm -r ~/.config/ipkvm-os-services
     rm -r ~/.local/state/ipkvm-os-services
     ```

  4. All users of the computer share the USB access rule, the capture helper and the `ipkvm-capture` group. If no other user uses the service, delete them and reload the udev rules:

     ```sh
     sudo rm /etc/udev/rules.d/70-ipkvm-os-services.rules
     sudo rm /usr/local/libexec/drmtap-helper
     sudo groupdel ipkvm-capture
     sudo udevadm control --reload
     ```

     If you [allowed input on Wayland](direct.md#allow-input-on-wayland), delete that rule and its group too:

     ```sh
     sudo rm /etc/udev/rules.d/71-ipkvm-direct-input.rules
     sudo udevadm control --reload
     sudo chown root:root /dev/uinput
     sudo groupdel ipkvm-input
     ```

  If you deleted the files before step 1, the registration stays, and the desktop tries to start the service each time you sign in. Remove the registration by hand:

  ```sh
  systemctl --user disable --now ipkvm-os-services.service
  rm ~/.config/systemd/user/ipkvm-os-services.service
  rm ~/.config/autostart/ipkvm-os-services.desktop
  rm ~/.local/share/applications/ipkvm-os-services.desktop
  systemctl --user daemon-reload
  ```

  On a computer without systemd, run only the two `rm` commands for the `.desktop` files.
