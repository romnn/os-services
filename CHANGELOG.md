# Changelog

What this fork adds to [jetkvm/os-services](https://github.com/jetkvm/os-services), for its users.

## Unreleased

- **On Linux, the screen stays on and the computer stays awake** while a viewer is connected directly. You can still lock the screen or put the computer to sleep yourself.
- **On Windows, a busy computer delays the picture less:** the service runs at normal priority, where Windows had put it below that, and the direct connection asks for the processor and the graphics card as early as the one for a KVM. The setup takes care of it. If you replace the program by hand, run `ipkvm-os-services --install-service` once, with `--serve` for the direct connection.
- **On Windows, the viewer hears when it cannot control the computer:** while a program that runs as an administrator is in front, such as Task Manager, it says so and changes to your JetKVM if there is one.
- **On Windows, no key stays held when the service crashes:** it is released as soon as the service runs again, after about two seconds.
- **On Windows, Hangul, Hanja and Zenkaku/Hankaku switch only once,** however long you hold them. A separate Zenkaku/Hankaku key works too.
- **On Windows, an update leaves out the service for a KVM** if you removed it with `--uninstall-service`. The setup starts the registered services and leaves the box to open the app unchecked.
- **A slow desktop keeps up with the mouse** of a direct connection: of the positions that wait for it, only the newest counts. Newer viewers send up to 250 a second.
- **Breaking: a KVM opens no shell until you allow it.** As for a direct connection, that takes `allow-terminal = true` in [the settings](https://romnn.github.io/jetkvm-desktop-rs/docs/settings/os-services/) of this computer. Without the line, the terminal in the JetKVM's web page is off too. It counts from the next connection with the KVM.
- **A paired viewer can restart a Linux computer, put it to sleep or shut it down** over a direct connection if `allow-terminal` is on, and wake it on the local network with Wake-on-LAN. OS Services waits up to three seconds for Linux to answer.
- **Let paired viewers get files and folders from the clipboard** over a direct connection with `allow-file-copy = true` in the settings. It is off by default and needs a viewer newer than 1.0.0.
- **Paste here** accepts large file lists sent in parts on X11. If the file manager stops responding, a delayed clipboard write can no longer overwrite newer text when it resumes.
- **On a Mac, the direct connection survives Quit & Reopen:** its service comes back by itself after macOS quits it for a permission. Opening the app no longer starts the service for a KVM on a Mac that has only the one for a direct connection. After the update, run `ipkvm-os-services --install-service --serve` once.
- **On macOS 15 or later, the app explains why it needs local network access** when the first viewer connects on that network. If setup times out, the viewer tells you where to check the permission. A connection over Tailscale needs no such permission.
- **The strongest encryption, for a viewer that asks for it:** with [`cipher = "aes256-gcm"`](https://romnn.github.io/jetkvm-desktop-rs/docs/settings/reference/#encryption) in the settings of jetkvm-desktop, a direct connection uses AES-256. It takes a jetkvm-desktop that is newer than 1.0.0. All others stay at AES-128, which is secure as well and costs a computer the least.
- **A click on a display that is gone no longer lands on the next one,** as when a laptop leaves its dock. It does nothing, and neither does one on a display that has another place or size by now. The wheel turns only once you have moved the mouse over the picture.
- **Under X11, you see exactly the chosen monitor,** even on AMD, Intel and virtual graphics cards. The mouse follows rotation and scaling, through a KVM too. A direct connection keeps the same monitor when you rearrange the desktop or return from the sign-in screen. X11 capture needs no helper and cannot show another user's desktop or a separate sign-in screen. A KVM then shows its HDMI input.
- **Under X11 with NVIDIA's driver, you still get a picture when NVENC is missing or busy.** The processor encodes it in H.264 until NVENC is available.
- **After a crash under X11, the direct connection releases stuck keys and mouse buttons** when the service restarts. Keys and buttons held at the computer stay down.
- **On a still X11 desktop, the viewer recovers sooner after a lost picture.** If the resolution changes and a KVM switches from H.265 to H.264, the bitrate follows the new resolution from the first picture.
- **On Linux, a paired viewer can show the sign-in screen after a restart** with GDM, LightDM or SDDM. It gets only the picture, keyboard and mouse. The mouse works only while a single display is active. Sign-in access is off until an administrator allows it for one account, whose programs can then read the screen at any time. To switch back to desktop-only startup, run `ipkvm-os-services --install-service --serve` locally or over SSH. [How to turn it on](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/sign-in-screen/)
- **On a Mac, the direct connection stays open while the display is off or disconnected.** The clipboard, file transfers and open shells keep working. The picture and sound return with the display. When another user takes the screen, the service releases held keys and buttons and ignores input from the viewer. Stopping sharing in the menu bar ends the connection.
- **On a Mac, the first click after switching back to your desktop works** even if you released the button while another user had the screen. A button held through the switch causes no click.
- **Choose a display in the viewer's side window** on a direct connection to a Wayland, macOS or Windows desktop. The viewer remembers your choice. If you unplug the monitor, you see the default display until you plug it back in. If a Mac cannot encode the chosen resolution, it shows another active display when available. With only one display, lowering its resolution can bring the picture back without reconnecting. On Wayland, the service skips a rotated display when the mouse cannot control it. Through a JetKVM, the viewer warns when the mouse cannot reach a display on Windows or macOS.
- **The viewer shows how long this computer takes** to capture and encode a picture, as a part of the latency, directly and through a KVM. It takes a jetkvm-desktop that is newer than 1.0.0; an older one works as before.
- **On a Mac, the viewer no longer counts the time a picture stood still as latency** when another encoder takes over.
- **The viewer shows how busy this computer is** and the fixed refresh rate of its screen over a direct connection. CPU usage is missing with viewer version 1.0.0, on Windows with several processor groups, or when an answer takes more than three seconds.
- **On a Mac and on Windows, the pointer follows the mouse without delay** once a directly connected viewer takes over drawing it. On Windows the pointer fits the display you see, even when the mouse is on another display. Capture keeps running without a restart when the graphics card includes the pointer, and colored pointers that invert the background stay visible. It takes a jetkvm-desktop newer than 1.0.0. An older one works as before.
- **Smooth scrolling** works over a direct connection with a touchpad or a high-resolution wheel on Wayland, Windows and macOS. X11 takes whole notches. Switching from a touchpad to a wheel preserves the first notch in either direction. Smooth scrolling needs a viewer newer than 1.0.0. Older viewers work as before.
- **On a Mac, a picture goes to the encoder without a copy,** so it is sent a little sooner and leaves more of the processor to your programs.
- **On Linux, sending a picture to a viewer takes less work** when the kernel can send several packets at once, even through a tunnel. If it refuses a group of packets, the service sends those packets one by one and tries again with the next group.
- **On Windows and on a Mac, the first picture comes sooner.** Opening each encoder at the size of the display saves about a second on a computer with an NVIDIA card.
- **On Windows and on a Mac, video through a KVM keeps playing** when a new frame rate limit leaves the actual rate unchanged. The service checks for H.265 at the display’s refresh rate and requests another keyframe if the encoder drops the first picture.
- **On Windows and on a Mac, the processor takes over** if the graphics card cannot encode a picture at the size of the display or fails during a stream. The log says which encoder failed and why.
- **On a Mac, Caps Lock is what the Mac has when a viewer connects** directly, and not always off.
- **Breaking:** Sound moves to a directly connected viewer newer than 1.0.0 while it plays this computer's audio, even when muted. The speakers come back if playback stops or capture fails. After four seconds without contact or a closed control channel, they stay on until the viewer confirms playback again. This works on macOS 15 or newer with permission to record system audio, and on Linux with PipeWire and WirePlumber 0.5 or newer. After a stall, the Mac skips ahead to the newest sound. On Linux, a filter on another output no longer prevents the switch. Apps pinned to an output bypass the viewer and apps that forbid reconnection may need playback restarted. Elsewhere the speakers stay on. To keep them on everywhere, set `keep-speakers-on = true` in [the settings](https://romnn.github.io/jetkvm-desktop-rs/docs/settings/os-services/).
- **On Linux, the viewer hears the computer even when a filter sits in front of the default audio output.**

## 1.0.0

The first release of the fork. It is based on version 0.4.8 of upstream.

- **Shows and controls a computer without a KVM**, over Tailscale: `--serve` lets [jetkvm-desktop](https://github.com/romnn/jetkvm-desktop-rs) connect straight to it, on Linux, on Windows 11 and on a Mac. [How to set it up](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/)
- **Only viewers that you paired can connect.** `--pair` shows a code, which lets one viewer in for good. Or write the key of a viewer into the settings, `ipkvm-os-services/config.toml`, as `jetkvm-desktop --print-key` prints it. `--list-viewers` and `--forget-viewer` show and remove them, and `--print-key` prints the key of this computer.
- **Nobody loses the connection to someone else without a question.** A viewer learns who is connected, and takes over only if its user says so. The other one learns by whom.
- **From the local network too, if you want:** with `reachable-from-local-network = true` in the settings, paired viewers connect without Tailscale, in every network that the computer joins. It is off without that line.
- **Picture, keyboard, mouse, sound, clipboard and files** go over that connection, and with `allow-terminal = true` in the settings a shell does too.
- **On Linux, programs hear you** while you have the microphone on in the viewer: they find one named **jetkvm-desktop**. This needs PipeWire 1.0 or PulseAudio 16.
- **Starts with the desktop** after `--install-service --serve`.
- **On Linux, the viewer stays connected while the screen sleeps,** and a key or a mouse move wakes it.
- **On Windows, some things need someone at the computer:** the lock screen, questions for permission, and programs that run as an administrator. [What does not work there](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/windows/#what-does-not-work)
- **Works under NVIDIA's X server,** and, on Windows too, in a virtual machine or on a computer whose graphics card cannot encode.
- **Builds for 64-bit ARM** on [Linux and on Windows](https://romnn.github.io/jetkvm-desktop-rs/docs/getting-started/encoders/#arm-processors).
- **Installs with Homebrew** on Linux and on a Mac, with Apple silicon or an Intel processor: `brew install romnn/tap/os-services`.
- **A text that a password manager marks as secret stays on the computer,** also when you copy it at the very moment when the clipboard is read.
- **Dropped files always land in the Downloads folder,** which is created if it is missing, and never in the home folder.
- **A short gap in the network loses no key and no click,** and does not end the connection.
- **A full disk does not end a connection:** on Windows and on a Mac, a line that the log has no room for is lost, and nothing else happens.
- **On Windows, no message that this program might not have run correctly,** which came after you closed one of its windows.
- **On Windows, the service is gone once you remove it.** Before, it could stay registered and running without a word, when a scheduled task of another program went away at that moment.
- **Through a KVM too:** during full-screen motion, the encoder of an NVIDIA or AMD card, and on Linux of an Intel one, is held to its bitrate. On Linux with several monitors, the mouse lands where it points under NVIDIA's X server, and under Wayland unless the monitor is turned.
