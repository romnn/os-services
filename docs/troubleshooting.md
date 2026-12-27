# Troubleshooting

Start with what the viewer jetkvm-desktop shows. **Settings** is in its side window.

| What you see | Where to go on |
|---|---|
| **No machine found**, or the computer is not in the list | Give the address that [the log](#logs) names, with its port, such as `100.64.0.7:8080`. |
| **Connecting** or **Reconnecting** | [The viewer does not get through](#the-viewer-does-not-get-through) |
| **Connected**, but only "Waiting for a picture" | [What the log says](#what-the-log-says) |
| **No picture** | The reason is below it, and [what the log says](#what-the-log-says) has the fix. |
| **No signal** | The JetKVM gets no picture over HDMI. Wake the display, and check the cable. |
| A picture, but no keyboard or mouse | **Settings** says why. On Windows, look for a program that [runs as an administrator](direct.md#what-to-know-on-windows). |
| A picture from the JetKVM, but no clipboard or files | If **OS Services** in **Settings** says **Connected**, see whether the JetKVM allows the clipboard and files. Otherwise [the service does not connect to the KVM](#the-service-does-not-connect-to-the-kvm). |

For an error in a log, search this page for it, and open it to see the fix.

## Logs

There are two services, the one for a [direct connection](direct.md) and the one for a JetKVM. Each has a log of its own:

- **On Linux:**

  ```sh
  # For a direct connection
  journalctl --user -u ipkvm-os-services-direct

  # For a JetKVM
  journalctl --user -u ipkvm-os-services
  ```

  Without systemd, the one for a JetKVM is the file `~/.local/state/ipkvm-os-services/service.log`.

- **On macOS,** in the folder `~/Library/Logs/IP-KVM OS Services`: `direct.log` for a direct connection, and `service.log` for a JetKVM.
- **On Windows,** in the folder `%LOCALAPPDATA%\IP-KVM OS Services\logs`, with the same names.

A service that you started in a terminal writes there.

The service writes a line to its log when a session opens or closes, when video starts or stops, and when an error occurs. Behind a JetKVM, it also writes a line with frame counts and timings every 5 seconds during video.

### Restart a service

- **On Linux:**

  ```sh
  # For a direct connection
  systemctl --user restart ipkvm-os-services-direct

  # For a JetKVM
  systemctl --user restart ipkvm-os-services
  ```

- **On macOS and Windows:**

  ```sh
  # For a direct connection, with --terminal if you use that
  ipkvm-os-services --install-service --serve

  # For a JetKVM
  ipkvm-os-services --install-service
  ```

- **On Linux without systemd,** the last command does it for a JetKVM. A service that you started in a terminal ends with Ctrl+C there.

In this and other commands on this page, `ipkvm-os-services` is the full path of the program on the computer. For the path on each operating system, see [Where the program is](install.md#where-the-program-is).

### Collect diagnostics on Linux

On Linux, the service is a systemd user unit with the name `ipkvm-os-services`, or `ipkvm-os-services-direct` for a direct connection: write that name in the first command then. A computer without systemd has no unit, and the program writes the log to a file. To find the cause of a problem, run these commands and keep their output:

| Command | What it shows |
|---|---|
| `journalctl --user -u ipkvm-os-services -b --no-pager \| tail -n 300` | With systemd: the last 300 lines of the log since the computer started. |
| `tail -n 300 ~/.local/state/ipkvm-os-services/service.log` | Without systemd: the last 300 lines of the log. |
| `echo $XDG_SESSION_TYPE; id; ls -l /dev/dri` | The session type (Wayland or X11, but `tty` over SSH), the groups of your account, and the access rights of the GPU device files. |
| `vainfo 2>&1 \| grep -iE 'driver\|h264\|VideoProc\|error\|not found'` | The VAAPI driver that loads, and if it has H.264 and video processing functions. Also each error of `vainfo`, and a line with `not found` if `vainfo` is not installed. |
| `systemctl --user show-environment \| grep -E 'DISPLAY\|WAYLAND\|SESSION_TYPE'` | With systemd: the variables of the desktop that the service gets from the user session, also over SSH. |

To install `vainfo`, install the package `vainfo` on Debian and Ubuntu, or `libva-utils` on Fedora and Arch Linux.

## A direct connection does not work

[The log](#logs) of the other computer says how far the last viewer came:

```text
direct: waiting for a viewer at 100.64.0.7:8080
direct: 100.64.0.9 connected
direct: capturing card0-DP-1 at 2560x1440 with h264_vaapi
```

- **`waiting for a viewer`** has the address for the viewer. Without this line, the log says what the service waits for.
- **`connected`** means that the viewer reached the service. Without this line, [it does not get through](#the-viewer-does-not-get-through).
- **`capturing`** with a display and its size means that the service opened that display and the encoder. The line `capturing the sound of` is only about the sound. Without the first one, the log has the reason. It is one of those below, or on Linux one of those [behind a KVM](#linux), without the words `video not available`.

If there is no log, the service does not run, or you started it in a terminal, which then has these lines. The service for a JetKVM takes no direct connections.

### The viewer does not get through

- **The address:** use the one in the first line, with its port, and not one of the local network.
- **The access controls of Tailscale** have to allow the port 8080, for TCP and for UDP. A computer that shows up under **Found** in the viewer proves only TCP. [Who can connect](direct.md#who-can-connect) has a rule that does.
- **The firewall of the other computer** has to let the port through on Tailscale's interface, also for both. The one of macOS asks whether the app may accept connections, if you turned it on.
- **On Windows,** Tailscale lets viewers through the firewall. A rule may still block the program: Windows makes one when it asks whether the app may communicate and the answer is no, or comes from a user who is no administrator. An administrator can delete the rules named `ipkvm-os-services` under **Windows Defender Firewall with Advanced Security > Inbound Rules**.

### What the log says

<details>
<summary><code>direct: waiting for Tailscale</code></summary>

**Cause:** Tailscale does not run or is not signed in, or it runs without a network interface, as in a container.

**Fix:** Run `tailscale status`, and sign in. The service goes on by itself.

</details>

<details>
<summary><code>direct: cannot listen at …: Address already in use</code></summary>

**Cause:** Another program has the port, such as a second copy of the service that you started by hand.

**Fix:** Stop the other one. The service then goes on by itself. To use [another port](direct-details.md#the-service), start the service by hand.

</details>

<details>
<summary><code>… disconnected: it did not connect in time</code></summary>

**Cause:** The connection was not ready within 10 seconds. Mostly, UDP does not get through, which carries the picture.

**Fix:** Allow it beside TCP, as [above](#the-viewer-does-not-get-through).

</details>

<details>
<summary><code>direct: the viewer cannot control the desktop: cannot use /dev/uinput: Permission denied</code></summary>

**Cause:** A Wayland desktop, whose keyboard and mouse the service may not use yet.

**Fix:** Do steps 3 and 4 of [the guide](direct.md#on-linux). If you did, restart the computer: signing out for a moment is not enough.

</details>

<details>
<summary><code>… drmtap-helper is not installed, or this account may not run it</code></summary>

**Cause:** Linux: the service may not see the screen yet.

**Fix:** Do steps 2 and 4 of [the guide](direct.md#on-linux). If you did, restart the computer: signing out for a moment is not enough. Do not use the commands in the line that starts with `[KMS] drmtap grab failed`.

</details>

<details>
<summary><code>… the installed capture helper is older than this service; to update it, run: …</code></summary>

**Cause:** Linux: you updated the service, and only an administrator can update this part of it.

**Fix:** Run the command that the line names, and connect again.

</details>

<details>
<summary><code>direct: no display is connected, or it sleeps; a key or a mouse move may wake it</code></summary>

**Cause:** The display is off, or there is none.

**Fix:** Press a key in the viewer. A computer [without a monitor](direct-details.md#without-a-monitor) needs something that stands in for one.

</details>

<details>
<summary><code>… no DRM device to capture from</code></summary>

**Cause:** Linux has no driver for the display, as in a virtual machine without a display.

**Fix:** Give [the virtual machine](direct-details.md#virtual-machines) a display that the service can read.

</details>

<details>
<summary><code>… the GPU's hardware encoder would not open</code></summary>

**Cause:** Linux: NVIDIA's own driver runs an X11 desktop, and its encoder NVENC is missing or does not work.

**Fix:** Restart the computer if the driver was updated. If that does not help, install the encoder library of the driver: `libnvidia-encode1` on Debian, and on Ubuntu `libnvidia-encode-` with the version of your driver, such as `libnvidia-encode-580`.

</details>

<details>
<summary><code>Failed to initialise VAAPI connection</code></summary>

**Cause:** Linux: the graphics card has no driver for its encoder. In most virtual machines, this is how it must be.

**Fix:** Look for a line after it that starts with `direct: capturing` and ends with `openh264`. The processor then encodes the video, and nothing is wrong. To use the encoder of the card, install [its driver](#linux).

</details>

<details>
<summary><code>direct: Windows takes no input now, as while it asks for permission or a program that runs as an administrator is in front</code></summary>

**Cause:** Windows takes no input from the service there. You still see such a program. The question for permission is hidden where Windows asks it on its secure desktop, as it does by default.

**Fix:** Someone at the computer has to answer, or bring another window to the front. A JetKVM can do both.

</details>

<details>
<summary><code>direct: macOS does not let this program … yet</code></summary>

**Cause:** One of the two permissions is missing.

**Fix:** Do steps 3 and 4 of [the guide](direct.md#on-a-mac). If the app is already in the list, remove it and add it again.

</details>

## The service does not connect to the KVM

<details>
<summary><code>no OS Services USB interface found</code></summary>

**Cause:** The KVM does not offer OS Services on this USB connection.

**Fix:** Turn on **Settings > OS Services > Enable OS Services** on the KVM's web page. If it is on, make sure that the KVM's firmware supports OS Services, and that the KVM's USB cable connects to this computer.

</details>

<details>
<summary><code>the KVM … is not approved</code></summary>

**Cause:** You did not allow this KVM on this computer.

**Fix:** Compare the fingerprint in the log with the fingerprint in the KVM's OS Services settings. If they are the same, click **Allow** (**Yes** on Windows) in the dialog, or run the `--approve-kvm` command that the log shows.

</details>

<details>
<summary><code>the approved list … is damaged</code></summary>

**Cause:** The file that holds the KVMs you allowed cannot be read as a list of fingerprints. The service opens no session until the list is valid.

**Fix:** Run `ipkvm-os-services --approve-kvm <fingerprint>` with the fingerprint in the KVM's OS Services settings. The command replaces the damaged list with a list that holds only this KVM. Allow each other KVM again.

</details>

<details>
<summary><code>no dialog program found to ask for approval</code></summary>

**Cause:** Linux: `zenity` is not installed.

**Fix:** Install `zenity`, or run `ipkvm-os-services --approve-kvm <fingerprint>`.

</details>

<details>
<summary><code>permission denied opening the KVM</code></summary>

**Cause:** Linux: the USB access rule is missing or out of date.

**Fix:** Click **Allow USB Access** in the dialog, or run the command that the log shows. See [Linux installation](install.md#linux).

</details>

<details>
<summary><code>the KVM session is already in use</code></summary>

**Cause:** Another copy of the service uses the session.

**Fix:** Stop the other copy, or sign out and sign in again.

</details>

<details>
<summary><code>the KVM could not cancel its USB requests</code></summary>

**Cause:** The USB function of the KVM does not respond.

**Fix:** Restart the KVM.

</details>

## The KVM shows its HDMI capture

When the service sends no video, the KVM shows its HDMI capture. The clipboard, the terminal and file transfer continue. After a capture or encoding failure, the service tries video again after 10 seconds.

<details>
<summary><code>the KVM has video off; waiting for it to turn video on</code></summary>

**Cause:** Video is off in the KVM's settings, or the KVM stopped after too many video failures.

**Fix:** Turn on **Video** in the KVM's OS Services settings. If the KVM's web UI says that video switched too often, turn **Video** off and on again.

</details>

<details>
<summary><code>video paused: display … is inactive; waiting for wake</code></summary>

**Cause:** The display is asleep.

**Fix:** Wake the display. Video starts again when the display wakes.

</details>

<details>
<summary><code>video not available: this build has no Screen Recording grant</code></summary>

**Cause:** macOS did not give the Screen Recording permission.

**Fix:** Give the permission. See [macOS installation](install.md#macos). If the app is already in the list, remove it and add it again.

</details>

<details>
<summary><code>video not available: the hardware H.264 encoder does not open now</code></summary>

**Cause:** Windows or macOS: the hardware encoder worked before, but now it does not open, for example while its driver is updated. The service tries again at least every 30 seconds.

**Fix:** If video does not come back, restart the computer. If the encoder still does not open then, the CPU encodes the video.

</details>

### Linux

<details>
<summary><code>video not available: the installed capture helper is older than this service</code></summary>

**Cause:** You installed a newer version of the service, and the capture helper in `/usr/local/libexec` is older than the helper of that version. Only an administrator can replace the helper. The service does not capture with an older helper, so the KVM shows its HDMI capture. The other services work.

**Fix:** In the dialog **Update the screen capture helper**, click **Update Helper** and enter an administrator password. Video starts without a new sign-in. If the dialog is closed, open **IP-KVM OS Services** from the applications menu, or sign out and sign in again: the dialog opens at each start of the service. Without a dialog program, run `sudo ~/.local/share/ipkvm-os-services/app/AppRun --install-linux-access`.

</details>

<details>
<summary><code>video not available: drmtap-helper is not installed, or this account may not run it</code></summary>

**Cause:** The capture helper is missing, or you are not a member of the `ipkvm-capture` group.

**Fix:** Run `sudo ~/.local/share/ipkvm-os-services/app/AppRun --install-linux-access`. This command installs the helper and adds you to the group. Then restart the computer: signing out for a moment is not enough.

</details>

<details>
<summary><code>video not available: this account may not open the GPU's render node; add it to the render group</code></summary>

**Cause:** You are not a member of the `render` group. Then only the user of the active desktop session can open `/dev/dri/renderD*`. A screen lock that changes to a login screen removes this access. Another session on the same seat also removes it.

**Fix:** Run `sudo usermod -aG render "$USER"`, then restart the computer. Video starts again automatically when the access returns.

</details>

<details>
<summary><code>video not available: no display is being scanned out</code></summary>

**Cause:** The display is off or asleep. Or the computer has no display: no HDMI cable goes to the KVM, and the computer has no panel or monitor.

**Fix:** Wake the display. Video starts again automatically. On a computer with no display, connect the HDMI cable of the KVM or a monitor.

</details>

<details>
<summary><code>IP-KVM OS Services has no video: the encoder of the NVIDIA graphics card would not open</code></summary>

**Cause:** The computer runs the X server of the NVIDIA proprietary driver, and the driver's encoder NVENC is missing or does not work. The lines before this one in the log have the reason.

**Fix:** Restart the computer if the driver was updated. If that does not help, install the encoder library of the driver: `libnvidia-encode1` on Debian, and on Ubuntu `libnvidia-encode-` with the version of your driver, such as `libnvidia-encode-580`. On another graphics card, and in a Wayland session, the CPU encodes the video instead.

</details>

<details>
<summary><code>[KMSVAAPI] create cursor VPP config: the requested VAEntryPoint is not supported</code></summary>

The KVM's web UI shows no video from OS Services. The other functions work. After this line, the log shows `ipkvm-os-services: video not available: the capture pipeline failed to build; the log has why`. The first line repeats while the problem stays.

**Cause:** The Intel VAAPI driver has no video processing function. The service uses this function to draw the mouse pointer into the video. On some Intel GPUs, the free driver package `intel-media-va-driver` does not have this function. This problem occurred on Intel UHD Graphics 630, in a Lenovo M90q with Ubuntu 26.04. Then `vainfo` shows no line with `VAProfileNone` and `VAEntrypointVideoProc`. Newer Intel GPUs, for example the Intel N100, have the function with the free driver.

**Fix:** Install the non-free driver package `intel-media-va-driver-non-free`. This package replaces the free package. On Ubuntu, the package is in the `multiverse` component. On Debian, the package is in the `non-free` component. Then [restart the service](#restart-a-service).

</details>

<details>
<summary><code>Failed to initialise VAAPI connection: -1 (unknown libva error)</code></summary>

After this line, the log shows `Failed to created derived device context: -5` and `[KMSVAAPI] graph config failed: -5`. The CPU then encodes the video. In a virtual machine without a graphics card, this is how it must be.

**Cause:** The VAAPI driver for the GPU did not load. No driver package is installed, or the wrong driver is selected, for example by the `LIBVA_DRIVER_NAME` environment variable.

**Fix:** To encode on Intel or AMD graphics:

1. Run `vainfo`. If it shows an error and no list of profiles, the driver did not load.
2. Install the VAAPI driver for the GPU. For Intel, install `intel-media-va-driver` or `intel-media-va-driver-non-free` (`intel-media-driver` on Arch Linux, `libva-intel-media-driver` on Fedora). For Intel GPUs older than Broadwell, for example Haswell, install `i965-va-driver` (`libva-intel-driver` on Arch Linux, and on Fedora from RPM Fusion). For AMD, install the Mesa VA drivers package of your distribution.
3. Make sure that `LIBVA_DRIVER_NAME` is not set to a wrong value.
4. [Restart the service](#restart-a-service).

</details>

<details>
<summary><code>video not available: neither the GPU nor the CPU can encode the display's picture; the log has why</code></summary>

**Cause:** The GPU has no encoder for the display, and the CPU cannot read its picture, or the display is larger than 3840x2160.

**Fix:** Set the display to 3840x2160 or less. Or use Intel or AMD graphics with a current Mesa VAAPI driver, or NVIDIA graphics with the proprietary driver.

</details>

<details>
<summary><code>video not available: libdrmtap is not installed, or is not the version this service was built against</code></summary>

**Cause:** The build does not contain the correct version of the library.

**Fix:** Use the AppImage. For a development build, run `packaging/libdrmtap/build.sh`.

</details>

## Screen elements

<details>
<summary><code>accessibility not available: this build has no Accessibility grant</code></summary>

**Cause:** macOS did not give the Accessibility permission.

**Fix:** Give the permission. See [Screen elements](install.md#screen-elements). If the app is already in the list, remove it and add it again.

</details>

<details>
<summary><code>accessibility: no AT-SPI bus</code> or <code>accessibility: no controls: no AT-SPI bus</code></summary>

**Cause:** Linux: the desktop session does not run the AT-SPI bus. The KVM gets the windows without their controls.

**Fix:** Install the AT-SPI package of the distribution, for example `at-spi2-core` on Debian and Ubuntu. Then sign out and sign in again.

</details>

<details>
<summary>The KVM gets no screen elements on Linux</summary>

**Cause:** The desktop session is a Wayland session. The service offers the screen elements only on an X11 session.

**Fix:** Sign in to an X11 session, if the desktop has one.

</details>

<details>
<summary>An application shows a window and no controls</summary>

**Cause:** The application does not give its controls to the accessibility interface of the OS, or it gives them only after the first read.

**Fix:** Ask again. If the controls stay away, use the screenshot for this application.

</details>

## Display and resolution

<details>
<summary><code>multiple KVM displays</code></summary>

**Cause:** More than one display has a monitor name that starts with `JetKVM`.

**Fix:** Select the capture display in the KVM's web UI.

</details>

<details>
<summary><code>KVM display not found</code></summary>

**Cause:** The KVM display did not appear in 10 seconds. If you did not select a display in the KVM's web UI, the service looks only for a display whose monitor name starts with `JetKVM`.

**Fix:** Make sure that the KVM display is on in the display settings of the computer. If the service still does not find it, select the capture display in the KVM's web UI. This is necessary when the KVM is not a JetKVM, when it presents a custom EDID, or when the system does not give the service the monitor names. The log line shows the displays that the service found.

</details>

<details>
<summary><code>requested display layout not applied</code></summary>

**Cause:** The desktop did not apply the mirror or extend layout. On Linux, the service can set the layout only in an X11 session.

**Fix:** Arrange the displays in the display settings of the computer.

</details>

<details>
<summary><code>requested display mode not set</code></summary>

**Cause:** macOS or Windows did not apply the resolution from the KVM's settings.

**Fix:** Select the resolution in the display settings of the computer.

</details>

<details>
<summary>The resolution is different from the KVM's setting</summary>

On macOS and Windows, the service sets the KVM display to the resolution of the KVM each time the KVM applies its settings. The KVM applies its settings when video starts, when you turn on video, and when you change the resolution or the layout. A resolution that you select in the display settings of the computer stays until then.

To get the resolution of the KVM again, do one of these steps in the KVM's web UI:

- Turn video off and on again.
- Select a different resolution, then select the first resolution again.

On Linux, the service does not set the resolution. Each time that you turn on video or change the resolution or the layout, the KVM connects its display again, and the desktop uses the resolution of the KVM.

</details>

## Install and update

<details>
<summary><code>move IP-KVM OS Services to the Applications folder, then open it from there</code></summary>

**Cause:** macOS: you opened the app from a folder other than **Applications**.

**Fix:** Drag the app to **Applications**, then open it from there.

</details>
