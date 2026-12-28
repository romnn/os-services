# Security

## Report a vulnerability

Report a vulnerability privately through GitHub:

1. Go to the **Security** tab of the repository.
2. Select **Report a vulnerability**.
3. Include the version, the operating system and the steps that show the problem.

Do not open a public issue for a vulnerability.

## What the service can do

A report is in scope if it lets someone use these abilities without the permission of the KVM:

- **Screen capture.** The service reads the screen of the desktop session that it runs in. On Linux, the `drmtap-helper` program has the `CAP_SYS_ADMIN` capability to read the scanout, which is what the display shows, whoever is signed in. Only members of the `ipkvm-capture` group can run it. Every program of a member can then read the screen at any time.
- **Shell access.** The KVM can open a shell as the user who is signed in. The settings of the KVM turn this ability on and off.
- **File writes.** The KVM can write files into the Downloads folder of the user, which the service creates if there is none. It never writes into the home folder itself, where programs run some files only for their names. The settings of the KVM turn this ability on and off. On Windows and macOS, the service marks each file as a download, so the OS checks the file before it opens it.
- **Clipboard.** The KVM can read and set the clipboard text while clipboard sharing is on.
- **Controls on the screen.** The KVM can read the titles of the windows on the display, and the names and the content of the controls in the window that has the keyboard focus. This includes text that the screen shows, and text in a field that is longer than the field shows. The service does not send the content of a password field. The settings of the KVM turn this ability on and off. On macOS, the user must also give the Accessibility permission. This permission lets a program also operate other applications. The service uses it only to read. To get the content of web pages, the service asks an application to make its controls available, as a screen reader does: on Linux for the desktop session, and on macOS for a Chromium or Electron application.
- **Still images.** While the service sends video, the KVM can ask for a JPEG image of the stream. The image shows what the video shows.

The service for a KVM accepts these requests only through the USB connection of the KVM, and only from a KVM that the signed-in user allowed. It opens no network port. Only a service that a user starts with `--serve` does (see below). All users with access to the web UI of the KVM can use these abilities, so the access control of the KVM protects them.

A service that a user starts with `--serve` shows the screen to a viewer over the network, without a KVM, and enters its keyboard and mouse input. The viewer also hears the sound, reads and replaces the text on the clipboard and puts files in the Downloads folder, and with `allow-terminal = true` in the settings it can open a shell. On Linux, it can also speak into a microphone of the service. On Windows, all of these but the picture and the input go on while the computer is locked. On Linux with systemd-logind, it stops both while another user has the first seat, which is the only one that it looks at.

### Who can connect without a KVM

Only a viewer whose key the user made known, on every network and without a setting that turns this off. [ADR 38 of jetkvm-desktop](https://github.com/romnn/jetkvm-desktop-rs/blob/main/adr/0038-each-side-knows-the-other-by-its-key.md) specifies how, and [its crate](https://github.com/romnn/jetkvm-desktop-rs/tree/main/crates/jetkvm-desktop-pairing) does it for both programs.

- **The key becomes known** when the user writes it into the settings, or types a code into the viewer that `--pair` shows. A code has eight digits, and is valid for two minutes, three tries and one viewer. Nobody who listens can use or guess it afterwards (OPAQUE, RFC 9807).
- **Each connection proves both keys** with signatures over the whole offer and answer. Those have the fingerprints of the certificates that encrypt the session. Before that, the service reads nothing else of an offer, and whoever is connected notices nothing.
- **A viewer takes the place of another one** only if it names that one.
- **A viewer that is removed** is disconnected within about a second, from its shells and files too.

The service also listens only on a Tailscale address or a loopback address, unless the settings say `reachable-from-local-network = true`. At a Tailscale address, it takes only other computers of the tailnet. On Linux, it also binds to the network interface of Tailscale. Windows and macOS drop what comes in for that address through another interface, as long as they have their default network settings. On Windows, the service also refuses a viewer that it would not answer through Tailscale at the moment when that viewer connects, whatever these settings are.

With `reachable-from-local-network = true`, it also listens on the private IPv4 addresses of each interface that has a default route and is no tunnel, in every network that the computer joins. There it takes only other computers whose addresses are in the subnet of that address. This keeps out containers, other networks of the computer and most of what a router forwards from the internet, but it proves nothing: the key alone decides who gets in. Whoever can read the traffic of that network also sees the names and the public keys of both sides, and can end their connection with forged packets. They cannot see or control anything, because the session itself is encrypted.

A way to connect that these rules refuse is in scope.

**Somebody who reaches the service without a known key** can learn its version, its key and the name of the computer, and whether a code is valid at the moment. They do not learn who is known or connected. They can keep others in the same network from connecting for as long as they try, with eight open connections, and everybody from pairing, by using up the tries of each code. Whoever is connected stays.

**The files of the service** are for the user alone. They are in `~/.local/share/ipkvm-os-services` on Linux, `~/Library/Application Support/ipkvm-os-services` on macOS and `%LOCALAPPDATA%\ipkvm-os-services` on Windows: its own `key`, the viewers that a code let in, `paired.toml`, and the last `code`. Every program that runs as the user can read them, and so could a viewer that had the input or a shell. After you remove a viewer that you no longer trust, also delete `key`, start the service again, and pair the others anew. [The documentation](https://romnn.github.io/jetkvm-desktop-rs/docs/direct/who-can-connect/#a-viewer-that-you-no-longer-trust) has the steps.

## Out of scope

- **A device between the computer and the KVM on the USB cable.** The keyboard of the KVM uses the same cable without protection. Such a device can read and type keystrokes, including the login password.
- **A KVM that an attacker controls.** The user allowed the key of that KVM, so the service trusts it by design.
