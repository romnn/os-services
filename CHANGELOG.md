# Changelog

What this fork adds to [jetkvm/os-services](https://github.com/jetkvm/os-services), for its users.

## Unreleased

The first release of the fork. It is based on version 0.4.8 of upstream.

- **Shows and controls a computer without a KVM**, over Tailscale: `--serve` lets [jetkvm-desktop](https://github.com/romnn/jetkvm-desktop-rs) connect straight to it, on Linux and on a Mac with Apple silicon. [How to set it up](docs/direct.md)
- **Picture, keyboard, mouse, sound, clipboard and files** go over that connection, and with `--terminal` a shell does too.
- **Starts with the desktop** after `--install-service --serve`.
- **The picture stays connected while the screen sleeps,** and a key or a mouse move wakes it.
- **Works under NVIDIA's X server,** and in a virtual machine or on a computer whose graphics card cannot encode.
- **Installs with Homebrew** on Linux: `brew install --cask romnn/tap/os-services`.
- **Through a KVM too:** the mouse lands where it points when the computer has several monitors, and the video under NVENC stays at its bitrate.
