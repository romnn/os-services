# A computer without a monitor

[Without a KVM](direct.md), a viewer sees what the computer draws for its monitor. Without a monitor, a desktop draws nothing. There are two ways to give it one.

## With a plug

An HDMI plug that stands in for a monitor is sold as a dummy plug or display emulator. It works with every graphics card and every system, needs no setup, and is there at the sign-in screen too. Look for **3840x2160 at 60 Hz**: many plugs that say 4K do only 30 Hz. To undo it, pull it out.

## Without a plug, on Linux

The service can tell the graphics driver that a 4K monitor is plugged into an empty connector. The desktop then draws for it as for a real one. **Try it while you can still reach the computer another way**, such as over SSH: see [what is not tested](#what-is-tested).

1. List the empty connectors:

   ```sh
   sudo ~/.local/share/ipkvm-os-services/app/AppRun --install-linux-display
   ```

   With [Homebrew](direct.md#with-homebrew), write `sudo "$(command -v ipkvm-os-services)"` in place of `sudo ~/…/AppRun`, here and below.

2. Name one of them. Take an HDMI connector if there is one:

   ```sh
   sudo ~/.local/share/ipkvm-os-services/app/AppRun --install-linux-display HDMI-A-1
   ```

The desktop has the monitor at once, and after each restart. A window manager alone under X11 uses it after `xrandr --auto`, or after you sign in again. The size is 3840x2160 at 60 Hz, and you can choose a smaller one in the settings of the desktop.

The command writes two files, and changes neither the boot loader nor the kernel's parameters. It also works with Secure Boot. When the driver does not take the monitor, it removes both files again and says so. To undo it at any time, without a restart:

```sh
sudo ~/.local/share/ipkvm-os-services/app/AppRun --uninstall-linux-display
```

**If you plug a real monitor into that connector, restart the computer.** Until then the driver goes on sending what the added monitor wants, and the real one can stay dark. After a restart with the real one plugged in, that one is used, and the added one is not there. A monitor at another connector works as always, and is a second one.

### What it needs

| Graphics | Needs |
| --- | --- |
| AMD | Linux 6.8 or later |
| Intel | An HDMI connector that can do 3840x2160 at 60 Hz. DisplayPort gives a small picture only |
| NVIDIA's driver | Linux 6.2 or later, and a Wayland desktop |
| A virtual machine | Set the size of the display in the settings of the virtual machine instead |

NVIDIA's X server does not ask the kernel for its monitors. It has two options of its own for this, [`ConnectedMonitor` and `CustomEDID`](https://download.nvidia.com/XFree86/Linux-x86_64/580.119.02/README/xconfigoptions.html), which we have not tried. A plug or a Wayland desktop is simpler.

### What is tested

It is tested in a virtual machine whose graphics driver was changed to have an empty HDMI connector, with GNOME, Sway and Xorg, from a cold start to the picture in the viewer. It was as fast as with a monitor plugged in: 14 pictures a second at 3840x2160 on four busy cores, because there [the processor](direct.md#virtual-machines) draws and encodes. For Secure Boot, the kernel was locked in the way that Secure Boot locks it.

**It is not tested on a graphics card of AMD, Intel or NVIDIA.** The table comes from the source code of their drivers. At 3840x2160, 60 pictures a second need the video encoder of such a card.

## After a restart

The service starts when you sign in, so nobody can connect to a computer that waits at the sign-in screen. For now, let the desktop sign you in automatically: in GNOME, that is **Settings > System > Users > Automatic Login**.

**Everyone who can switch the computer on is then signed in as you**, and can open your files with a keyboard and a monitor. So do this only where you trust everyone who can reach the computer. Passwords that the desktop keeps can stay locked until you enter yours once. A disk that asks for a password when the computer starts still needs someone there.

A computer that sleeps cannot be reached either. In GNOME, turn off **Settings > Power > Automatic Suspend**.
