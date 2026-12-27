# Connect without a KVM

On Linux, and on a Mac, a viewer can show and control the screen straight over [Tailscale](https://tailscale.com), without a KVM in between. The computer and the viewer then need no hardware, and the video is not limited by what a KVM can carry.

This is experimental. Use [jetkvm-desktop](https://github.com/romnn/jetkvm-desktop-rs) as the viewer.

1. On Linux, let your user capture the screen: run the last two commands of [Install on Linux](install.md#linux), then sign out and in again. Every program that you run can then read the screen too. Under NVIDIA's X server this is not needed. A Mac needs [other steps](#on-a-mac).

2. On the computer to show, start the service:

   ```sh
   ipkvm-os-services --serve
   ```

3. On another computer of the tailnet, connect to it:

   ```sh
   jetkvm-desktop <address>:8080
   ```

   Without an address, it lists the computers of the tailnet that run the service at port 8080.

The service listens at port 8080 of the computer's Tailscale address, for example `100.64.0.7:8080`, and runs until you stop it with Ctrl+C. It waits for Tailscale, and listens again when that starts again or gives the computer another address. `--serve <address>:<port>` makes it listen at another port. It shows the primary display, or the first one where the desktop names none. It serves one viewer at a time, and a new one takes the place of the one before.

When the screen sleeps on Linux, as after a time without input or when you lock it, the viewer stays connected and says that there is no picture. A key or a mouse move wakes the screen, as at the computer itself.

On Linux, a viewer sees and controls only your own desktop. While another user has the screen, as after **Switch User**, the viewer stays connected and says so, and the picture comes back with your desktop. It still sees the sign-in screen, because some desktops lock the screen with that. Your clipboard, your sound and a shell go on meanwhile. This needs systemd-logind: without it, a viewer sees and controls whatever the screen shows. On a computer that several people use at the same time, each at a seat of their own, the service looks only at who has the first seat.

## Start with the desktop

To have the service start each time you sign in, register it:

```sh
ipkvm-os-services --install-service --serve
```

On Linux, this needs systemd. A window manager without a desktop environment, such as sway or i3, may not start the service. Then add the same command to its configuration, as [for a KVM](install.md#window-managers-and-computers-without-systemd). The log is in the journal:

```sh
journalctl --user -u ipkvm-os-services-direct
```

`--uninstall-service --serve` removes it. The service for a KVM is another one, so a computer can have both, and neither ends with the other. Nobody can connect before you sign in.

## On a Mac

1. If the Mac already has **IP-KVM OS Services**, from JetKVM or an older build of this one, [remove it](install.md#remove) first, because Homebrew does not replace it. macOS then asks for the permissions again.

   Install the service with [Homebrew](https://brew.sh):

   ```sh
   brew install romnn/tap/os-services
   ```

   This also puts **IP-KVM OS Services** into **Applications**, since macOS gives the permissions of step 3 only to an app. You need not open it: that sets up the service for a KVM.

2. Register the service, so that it starts each time you sign in:

   ```sh
   ipkvm-os-services --install-service --serve
   ```

   macOS may say that the app added items that run in the background. If the service does not start after you sign in, turn the app on in **System Settings > General > Login Items & Extensions**.

3. macOS asks for two permissions. Turn on **IP-KVM OS Services** for both in **System Settings > Privacy & Security**:

   | For the viewer to | Turn it on in |
   | --- | --- |
   | see the screen and, from macOS 13 on, hear the sound | **Screen & System Audio Recording**, or up to macOS 13 **Screen Recording** |
   | use the keyboard and the mouse | **Accessibility** |

   macOS 27.0 to 27.2 calls the second one **Device Control and Data Access**. From 27.3 on it is **System & App Protection Override**. If the app is not in that list, add it. Then click **Bypass System Protections**, so that the viewer can control the whole desktop.

4. Run the command of step 2 again. The log, `~/Library/Logs/IP-KVM OS Services/direct.log`, says which permission is still missing. Without the first one a viewer gets neither picture nor sound. Without the second one it cannot type or click, but it still sees the screen, exchanges clipboard text and sends files to the Mac.

If you start the service in a terminal instead, macOS can ask for the permissions of the terminal. Turn on the app that it names.

macOS 15 and later asks again from time to time whether the app may go on recording the screen. Until you allow that at the Mac, a viewer may get no picture.

The viewer sees the main display. When another one becomes that, for example after you unplug a dock, the picture and the mouse follow. The picture is as sharp as macOS draws the desktop, also on a Retina display. The display turns on when a viewer connects, and stays on while it is there.

Nobody has used the service on a Mac with an Intel processor yet. Homebrew warns that it no longer supports such a Mac, but installs the service. The Mac needs a hardware encoder for H.264, which most have since 2011. Where macOS has one for H.265 too, as with Apple's T2 chip, the viewer can get H.265.

These do not work:

- Nobody can connect before you sign in to the Mac, which includes the time after a restart.
- A Mac without a display has neither picture nor sound. An HDMI plug that stands in for a display helps.
- A Mac that sleeps cannot be reached. To keep it awake, look for **Prevent automatic sleeping** in the energy or battery settings.

### Update or remove on a Mac

To update, run the command of step 2 again after the upgrade, with `--terminal` if you want to keep [the terminal](#terminal). Until then the old version goes on running, and macOS may no longer let it see the screen:

```sh
brew upgrade os-services
ipkvm-os-services --install-service --serve
```

Every release is signed with the same certificate, so macOS keeps the permissions. A build of your own is not, and macOS may no longer accept them after you replace the app. Then remove it from both lists in the settings, and allow it again.

To remove it:

```sh
ipkvm-os-services --uninstall-service --serve
brew uninstall os-services
```

If you forgot the first command, macOS tries to start the missing program each time you sign in. Remove the registration by hand:

```sh
launchctl bootout gui/$(id -u)/com.jetkvm.os-services.direct
rm ~/Library/LaunchAgents/com.jetkvm.os-services.direct.plist
```

## Virtual machines

A Linux computer can be a virtual machine, or another computer whose graphics hardware has no video encoder. The processor then captures and encodes the screen, in H.264. This needs no setting, and hardware that can do it always comes first.

These are the pictures a second while the screen scrolls, measured in a virtual machine on a processor of 2017:

| Screen | 2 cores | 4 cores |
| --- | --- | --- |
| 1920x1080 | 60 | 60 |
| 2560x1440 | 40 to 55 | 55 |
| 3840x2160 | 15 | 20 to 25 |

That takes one core, and up to two on a larger screen. When the processor is too slow, there are fewer pictures, and none waits in a queue. While nothing changes on the screen, the service takes a tenth of a core, and a quarter at 3840x2160.

The virtual machine needs a display that has a DRM driver: `ls /dev/dri` then shows a `card0` or `card1`. Tested are the displays virtio, with and without 3D acceleration, QXL and standard VGA of QEMU. A display larger than 3840x2160 has no video.

## Without a monitor

A computer without a monitor has no picture to show.

- **A real computer** needs a plug that stands in for a monitor, sold as a dummy plug or display emulator. Look for one that does 3840x2160 at 60 Hz: many that say 4K do only 30 Hz. To use a real monitor again, pull the plug out. We have not tried one yet.
- **A virtual machine** has the size of its display in its own settings.

The service starts when you sign in, so nobody can connect to a computer that waits at the sign-in screen. For now, let the desktop sign you in automatically: in GNOME, that is **Settings > System > Users > Automatic Login**.

**Everyone who can switch the computer on is then signed in as you**, and can open your files with a keyboard and a monitor. So do this only where you trust everyone who can reach the computer. A disk that asks for a password when the computer starts still needs someone there.

A computer that sleeps cannot be reached either. In GNOME, turn off **Settings > Power > Automatic Suspend**.

## With Homebrew

[Homebrew](https://docs.brew.sh/Homebrew-on-Linux) installs and updates the service on a Linux computer with an x86-64 or an [ARM processor](install.md#computers-with-an-arm-processor). It needs a desktop and systemd. A Mac has [its own steps](#on-a-mac).

1. Install [Tailscale](https://tailscale.com/download/linux), and connect the computer to your tailnet:

   ```sh
   sudo tailscale up
   ```

2. Install the service:

   ```sh
   brew install romnn/tap/os-services
   ```

   If `ipkvm-os-services --version` says that a library is missing, [install the graphics libraries](install.md#linux) of your system.

3. Let your user capture the screen, and with it [every program that you run](install.md#linux). The commands name the full path, because `sudo` does not look where Homebrew puts programs:

   ```sh
   sudo "$(command -v ipkvm-os-services)" --install-linux-capture-access
   sudo usermod -aG ipkvm-capture "$USER"
   ```

4. On a Wayland desktop, let a viewer use the keyboard and the mouse. [Allow input on Wayland](#allow-input-on-wayland) says what else this allows:

   ```sh
   sudo "$(command -v ipkvm-os-services)" --install-linux-input-access
   ```

5. Sign out and in again, and start the service. From then on it starts with the desktop, and your tailnet can control this computer: see [Who can connect](#who-can-connect).

   ```sh
   ipkvm-os-services --install-service --serve
   ```

6. On another computer of the tailnet, connect to the address that `tailscale ip -4` shows on the first one, for example:

   ```sh
   jetkvm-desktop 100.64.0.7:8080
   ```

A running service keeps the old version, so upgrade and restart it, with `--terminal` if you want to keep [the terminal](#terminal):

```sh
brew upgrade os-services
ipkvm-os-services --install-service --serve
```

If the log of the service then says that the installed capture helper is older than the service, run the command that it names, which updates only the helper, and connect again.

To remove it:

```sh
ipkvm-os-services --uninstall-service --serve
brew uninstall os-services
```

The capture helper stays, since a service for a KVM uses it too. [Remove](install.md#remove) says how to delete it.

## Keyboard and mouse

| Desktop | Keyboard | Mouse |
| --- | --- | --- |
| X11 | Yes | Yes |
| Wayland | [After one step](#allow-input-on-wayland) | After the same step |
| macOS | [With a permission](#on-a-mac) | With the same permission |

On Linux, the mouse does nothing while the display is rotated, except under NVIDIA's X server.

A key does what the same key on the computer's own keyboard does, in the layout of the whole desktop. A layout that is set for one keyboard only does not apply. On a Mac, the Windows key is Command and Alt is Option, and Caps Lock counts only for what the viewer types. The viewer sends no Fn key. A viewer that runs on a Mac swaps Command and Control for every computer it shows, also for another Mac.

When the viewer or its connection is gone, the service releases every key and button that it holds: at once when the viewer leaves, and after about 4 seconds when nothing comes from it any more. If the service itself is killed, a Wayland desktop releases them, but an X server keeps them held.

Typing a text, as the viewer does to paste, does not work yet.

### Allow input on Wayland

A Wayland desktop takes no input from programs, so the service adds an input device of its own to the computer while a viewer is there, which is a keyboard and a mouse. For that, it needs access to `/dev/uinput`:

```sh
sudo ~/.local/share/ipkvm-os-services/app/AppRun --install-linux-input-access
```

Then sign out and in again. The command gives the access to the group `ipkvm-input` and adds you to it. **Every program that a member of the group runs can then type and click everywhere on this computer**: in every window, in a password prompt and at the sign-in screen, whoever is signed in. Wayland alone prevents that; X11 does not.

[Remove](install.md#remove) says how to take the access away again. A program that has `/dev/uinput` open at that time keeps it until it ends, so restart the computer afterwards.

## Sound

You hear what the computer plays, in stereo and full quality, and its own speakers go on playing. The computer's own microphone is never sent.

On Linux, this is what goes to the default output. When another output becomes the default, such as headphones that you plug in, the sound follows after a moment. Turning the computer's volume down or muting it can change what you hear too, depending on its sound card. This needs PipeWire with its PulseAudio server, which nearly all desktops have, or PulseAudio.

On a Mac, this is what all its programs play. This needs macOS 13 or later.

Without these, or with a version of the viewer that does not take Opus sound, you see the screen without sound.

## Microphone

On Linux, you can talk to programs on the computer, for example in a call. Turn on the microphone in the viewer, and choose the microphone **jetkvm-desktop** in the program on the computer.

It is there only while you have it turned on. It goes when you turn it off, when the viewer disconnects, and when the service ends, however that happens. After you connect again, turn it on again.

**A program that goes on recording can then get another microphone, such as the one of the computer itself.** The sound server of the computer decides that, and it also remembers the microphone that you chose for a program. If nobody may be heard, mute the call itself.

This needs PipeWire 1.0 with its PulseAudio server, or PulseAudio 16. Older ones have not been tried. A program hears you about 70 ms late with PipeWire and 50 ms late with PulseAudio, besides the time that your microphone and the network take. If the network varies a lot, it is later than that, and once the network is even again, the voice catches up within seconds.

On a Mac, programs cannot hear you, because macOS lets only an installed driver add a microphone.

## Clipboard

Text that you copy on one computer can be pasted on the other. The viewer asks for the text and sends it, and the service only answers. When this computer restarts, it loses the text, and the viewer sends it again once it is connected, unless something else is on the clipboard by then. A clipboard that you empty yourself during a connection stays empty. What you copy on this computer and a password manager marks as secret never leaves it. Sway and other desktops that are built on wlroots lose the mark of a program that runs through Xwayland, so what it copies is shared. The viewer makes no such difference: when you click into its window, it sends the text that you copied on its computer, a password too. Files and pictures on the clipboard are not shared.

## Files

A file that you drop on the viewer's window is saved in your Downloads folder on the computer, which is created if there is none. When that is not possible, as on a disk that is not connected, the file is refused. A file with the same name stays, and the new one gets another name. Until it is complete, it has a name that starts with `IP-KVM OS Services` and ends with `.part`. If the service is killed before that, such a file stays, and you can delete it.

## Terminal

A viewer can open a shell only if you start or register the service with `--terminal`:

```sh
ipkvm-os-services --serve --terminal
ipkvm-os-services --install-service --serve --terminal
```

To take that away, register it again without `--terminal`, or stop the one that you started by hand and start it without.

On another computer, `jetkvm-desktop machine terminal <address>:8080` opens the shell in your own terminal. It works without a picture too, such as where the capture is not set up, and the screen is not captured meanwhile.

The service serves one viewer at a time, so a terminal takes the place of a window that shows the screen, and the other way round. The shell ends when you close its terminal, when another viewer takes over, and with the service. As with any terminal, a program that ignores this, such as one started with `nohup`, goes on. When the service itself ends, a program that the shell runs in the background can go on too.

## Who can connect

**Every computer of the tailnet that can reach the port sees and controls the desktop, reads and replaces its clipboard, sends files to it, hears its sound and, on Linux, talks to its programs.** With `--terminal`, it can also open a shell as the user that the service runs as, also while the screen is locked. The service asks for no password. It cannot tell apart who uses an address of the tailnet, so all of these can connect:

- every program and every user on such a computer
- every container on it, which Docker by default lets out under the address of the computer
- every device in a network whose router passes connections on under its own address in the tailnet

Tailscale encrypts the connection and says which computer is at the other end, and its [access controls](https://tailscale.com/kb/1018/acls) decide who reaches the port. By default, every computer of the tailnet does. This rule allows only your own devices:

```json
{
  "grants": [
    { "src": ["autogroup:member"], "dst": ["autogroup:self"], "ip": ["8080"] }
  ]
}
```

Rules only add to each other, so it has no effect until you remove the default one, which allows everything. Then add rules for the other connections that you use. A device with a [tag](https://tailscale.com/kb/1068/tags) belongs to no user, so this rule leaves it out: give a tag to a server whose programs or containers must not reach your desktop.

Nothing on the screen tells that a viewer is connected; the service names each one in its output.

The service refuses:

- to listen on any other address, such as one of the local network
- connections from other users of the same computer
- connections from web pages
- on Linux, everything that does not come in through Tailscale's network interface, `tailscale0`

A Mac has no such name to go by. There the service listens at the address of the first `utun` interface that has one in Tailscale's range `fd7a:115c:a1e0::/48`. With its default network settings, macOS drops packets for that address that come in elsewhere, unless the Mac forwards packets for other computers.

When you switch Tailscale to another tailnet, its computers can connect, and those of the one before cannot. Tailscale needs a network interface on the computer: with its [userspace networking](https://tailscale.com/docs/concepts/userspace-networking) the service only waits.

The firewall of the computer must let the port through on that interface, for TCP and UDP. That of macOS asks whether the app may accept connections, if you turned it on. While your service does not run, another user of the computer can listen at its port, and a viewer cannot tell the difference.

`--serve 127.0.0.1:8080` tries it on one computer. Every user of that computer can then connect. The viewer then hears itself too, so the sound echoes: mute it.
