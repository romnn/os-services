# Details of a direct connection

[Connect directly](direct.md) goes from nothing to the first picture. This page says what works then, and how. As there, **the other computer** is the one that you see, and **your computer** is the one with the viewer.

## The service

- **Where it listens:** at port 8080 of the computer's Tailscale address, for example `100.64.0.7:8080`. It waits for Tailscale, and listens again when that starts again or gives the computer another address.
- **One viewer at a time:** a new one takes the place of the one before.
- **By hand:** `ipkvm-os-services --serve` runs it in a terminal until you press Ctrl+C. On Windows, it opens a window of its own.
- **At another port,** only by hand and with the address of the computer: `ipkvm-os-services --serve 100.64.0.7:8081`.
- **On one computer, to try it:** `ipkvm-os-services --serve 127.0.0.1:8080`. Every user of that computer can then connect. The viewer hears itself too, so mute it.

Only one copy can have the port, so do not start it by hand while it runs already. The service for a KVM is another one: a computer can have both, and neither ends with the other.

## The picture

You see one display. When there are several, that is:

- **On Windows and a Mac,** the main one. When another one becomes that, for example after you unplug a dock, the picture and the mouse follow.
- **On Linux with Wayland,** the first one by its name, such as `DP-1` before `HDMI-A-1`.
- **On Linux with X11,** the one at the top left, or the primary one with NVIDIA's own driver.

The log names it, as in `direct: capturing card0-DP-1 at 2560x1440`.

- **On a Mac,** the picture is as sharp as macOS draws the desktop, also on a Retina display.
- **On Windows and a Mac,** the display turns on when a viewer connects, and stays on while it is there. On Windows, a screen saver still starts.
- **On Linux,** a key or a mouse move from the viewer wakes a display that sleeps.

### Without a video encoder

The graphics card encodes the video. Without an encoder, as in most virtual machines, the processor does that in H.264, by itself:

- **On Linux** and **on Windows,** up to 3840x2160. A larger display has no video.
- **Not under NVIDIA's own driver with X11.** Only the encoder of the card can take that picture.
- **Not on a Mac,** which needs its encoder.

These are the pictures a second while the screen scrolls, measured in a virtual machine with Linux on a processor of 2017:

| Screen | 2 cores | 4 cores |
| --- | --- | --- |
| 1920x1080 | 60 | 60 |
| 2560x1440 | 40 to 55 | 55 |
| 3840x2160 | 15 | 20 to 25 |

That takes one core, and up to two on a larger screen. When the processor is too slow, there are fewer pictures, and none waits in a queue. While nothing changes on the screen, the service takes a tenth of a core, and a quarter at 3840x2160.

### Virtual machines

A virtual machine with Linux is set up as [any other computer](direct.md#on-linux). It needs a display that has a DRM driver, which you see in this folder:

```sh
ls /sys/class/drm
# card0  card0-Virtual-1  renderD128  version
```

A name such as `card0-Virtual-1` is a display. `renderD128` alone is none. Tested are the displays virtio, with and without 3D acceleration, QXL and standard VGA of QEMU.

### Without a monitor

A computer without a monitor has no picture to show.

- **A real computer** needs a plug that stands in for a monitor, sold as a dummy plug or display emulator. Look for one that does 3840x2160 at 60 Hz: many that say 4K do only 30 Hz. To use a real monitor again, pull the plug out. We have not tried one yet.
- **A virtual machine** has the size of its display in its own settings.

The service starts when you sign in, so nobody can connect to a computer that waits at the sign-in screen. For now, let the desktop sign you in automatically: in GNOME, that is **Settings > System > Users > Automatic Login**.

**Everyone who can switch the computer on is then signed in as you**, and can open your files with a keyboard and a monitor. So do this only where you trust everyone who can reach the computer. A disk that asks for a password when the computer starts still needs someone there.

A computer that sleeps cannot be reached either. In GNOME, turn off **Settings > Power > Automatic Suspend**.

## Keyboard and mouse

| Desktop | What it needs |
| --- | --- |
| Linux with X11 | Nothing |
| Linux with Wayland | [One more command](direct.md#on-linux) |
| Windows | Nothing, but [not everything takes them](direct.md#what-to-know-on-windows) |
| macOS | [A permission](direct.md#on-a-mac) |

A key does what the same key on the other computer's own keyboard does, in the layout of the whole desktop. A layout that is set for one keyboard only does not apply.

- **On a Mac,** the Windows key is Command and Alt is Option, and Caps Lock counts only for what the viewer types. The viewer sends no Fn key.
- **From a Mac,** the viewer swaps Command and Control for every computer it shows, also for another Mac.
- **On Linux,** the mouse does nothing while the display is rotated, except with NVIDIA's own driver under X11.

When the viewer or its connection is gone, the service releases every key and button that it holds: at once when the viewer leaves, and after about 4 seconds when nothing comes from it any more.

- **While the window of a Windows program that runs as an administrator is in front,** Windows does not let the service do that. It does so once another window is in front.
- **If the service itself is killed,** a Wayland desktop releases them. An X server and Windows keep them held until someone presses the same key.

Wayland takes no input from programs. So the service adds a keyboard and a mouse of its own to the computer while a viewer is there, for which it needs `/dev/uinput`.

## Sound

You hear what the other computer plays, in stereo, and its own speakers go on playing. Its own microphone is never sent.

- **On Linux,** this is what goes to the default output. When another output becomes the default, such as headphones that you plug in, the sound follows after a moment. Turning the computer's volume down or muting it can change what you hear too, depending on its sound card. This needs PipeWire with its PulseAudio server, which nearly all desktops have, or PulseAudio.
- **On Windows,** this is what goes to the default output, and the sound follows when another one becomes that. It includes the programs of other users who are signed in too. Once one of them uses the screen, the sound ends about a second later.
- **On a Mac,** this is what all its programs play. This needs macOS 13 or later.

Without these, you see the screen without sound.

## Microphone

On Linux, you can talk to programs on the other computer, for example in a call. Turn on the microphone in the viewer, and choose the microphone **jetkvm-desktop** in the program on the other computer.

It is there only while you have it turned on. It goes when you turn it off, when the viewer disconnects, and when the service ends, however that happens. After you connect again, turn it on again.

**A program that goes on recording can then get another microphone, such as the one of the computer itself.** The sound server of the computer decides that, and it also remembers the microphone that you chose for a program. If nobody may be heard, mute the call itself.

This needs PipeWire 1.0 with its PulseAudio server, or PulseAudio 16. Older ones have not been tried. A program hears you about 70 ms late with PipeWire and 50 ms late with PulseAudio, besides the time that your microphone and the network take. If the network varies a lot, it is later than that, and once the network is even again, the voice catches up within seconds.

On Windows and on a Mac, programs cannot hear you, because only an installed driver can add a microphone there.

## Clipboard

Text that you copy on one computer can be pasted on the other. [The viewer](https://github.com/romnn/jetkvm-desktop-rs/blob/main/docs/use.md#clipboard) sends yours when you click into it, and gets the other one when you leave it.

- **What a password manager marks as secret** never leaves the other computer. The viewer does the same on yours, unless its settings file says otherwise. Sway and other desktops that are built on wlroots lose the mark of a program that runs through Xwayland, so what it copies is shared.
- **Text only,** up to about 64 KB. A longer text, a picture and files stay where they are.
- **After a restart** of the other computer, the viewer sends the text again, unless something else is on the clipboard by then. A clipboard that you empty yourself during a connection stays empty.

## Files

A file that you drop on the viewer is saved in the Downloads folder of the other computer, which is created if there is none.

- **When that is not possible,** as on a disk that is not connected, the file is refused.
- **A file with the same name** stays, and the new one gets another name.
- **Until it is complete,** it has a name that starts with `IP-KVM OS Services` and ends with `.part`. If the service is killed before that, such a file stays, and you can delete it.

## Terminal

The viewer can open a shell of the other computer only if you start the service with `--terminal`:

```sh
ipkvm-os-services --install-service --serve --terminal
```

To take that away, run the same command without `--terminal`.

On your computer, this opens the shell in your own terminal:

```sh
jetkvm-desktop machine terminal 100.64.0.7:8080
```

- **It needs no picture,** so it works where the capture is not set up, and also while the screen is locked.
- **It takes the place of a window** that shows the screen, and the other way round, since the service serves one viewer at a time.
- **The shell ends** when you close its terminal, when another viewer takes over, and with the service. As with any terminal, a program that ignores this, such as one started with `nohup`, goes on. When the service itself ends, a program that the shell runs in the background can go on too.

## What the service refuses

[Who can connect](direct.md#who-can-connect) is up to Tailscale. Besides that, the service refuses:

- to listen on any other address, such as one of the local network
- connections from other users of the same computer
- connections from web pages
- on Linux, everything that does not come in through Tailscale's network interface, `tailscale0`

Tailscale needs a network interface on the computer: with its [userspace networking](https://tailscale.com/docs/concepts/userspace-networking) the service only waits. When you switch Tailscale to another network, its computers can connect, and those of the one before cannot.

While your service does not run, another user of the computer can listen at its port, and a viewer cannot tell the difference.

### On Windows

The service knows Tailscale's network interface by the ID that Tailscale gives it. With its default network settings, Windows drops packets for its address that come in elsewhere. No other program can listen at the same address and port while the service has them open.

If you turned on that Windows forwards packets for other computers, it takes them, and the service refuses every viewer that it would not answer through Tailscale. As a subnet router or an exit node, Tailscale does not turn that on.

The service decides this when a viewer comes. If on such a computer only the way to that viewer changes later, for example because you remove its computer from the network, the packets of the open connection can go to the local network until the service notices the loss, which took 13 seconds when we tried it. Nobody there can read the picture, the sound or the input, which are encrypted, or take control. The packets that only check the connection are signed, but not encrypted.

### On a Mac

A Mac has no name for Tailscale's interface to go by. There the service listens at the address of the first `utun` interface that has one in Tailscale's range `fd7a:115c:a1e0::/48`. With its default network settings, macOS drops packets for that address that come in elsewhere, unless the Mac forwards packets for other computers.
