# Connect without a KVM

On Linux, the service can send the screen straight to a viewer over [Tailscale](https://tailscale.com), without a KVM in between. The computer and the viewer then need no hardware, and the video is not limited by what a KVM can carry.

This is experimental: the viewer shows the screen, and cannot control the computer yet. Use [jetkvm-desktop](https://github.com/romnn/jetkvm-desktop-rs) as the viewer.

1. Let your user capture the screen: run the last two commands of [Install on Linux](install.md#linux), then sign out and in again. Under NVIDIA's X server this is not needed.

2. On the computer to show, start the service with its Tailscale address and a free port:

   ```sh
   ipkvm-os-services --serve "$(tailscale ip -4):8080"
   ```

3. On another computer of the tailnet, connect to it:

   ```sh
   jetkvm-desktop <address>:8080
   ```

The service runs until you stop it with Ctrl+C. It shows the primary display, or the first one where the desktop names none. It serves one viewer at a time, and a new one takes the place of the one before.

## Who can connect

**Every computer of the tailnet that can reach the port sees the screen.** The service asks for no password. Tailscale encrypts the connection and says which computer is at the other end, and its [access controls](https://tailscale.com/kb/1018/acls) decide who reaches the port. If you share the tailnet or this computer with others, allow only your own devices. Nothing on the screen tells that a viewer is connected; the service names each one in its output.

The service refuses:

- to listen on any other address, such as one of the local network
- everything that does not come in through Tailscale's network interface, `tailscale0`, and connections from other users of the same computer
- connections from web pages

The firewall of the computer must let the port through on that interface, for TCP and UDP. Start the service again after Tailscale was restarted.

`--serve 127.0.0.1:8080` tries it on one computer. Every user of that computer can then connect.
