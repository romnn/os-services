# Develop IP-KVM OS Services

This document tells you how to build and test the service.

## Repository

| Path | Contents |
|---|---|
| `src/` | The service |
| `xtask/` | The build, test and packaging commands (`cargo xtask`) |
| `tools/` | The test tools. See [Test tools](#test-tools). |
| `packaging/` | Installer resources, service files and the build of the Linux capture helper |
| `adr/` | The decisions that this fork made, with their reasons |
| `vendor/` | The vcpkg manifest and the ports that build FFmpeg, with local changes, and nusb with two changes |

## Set up the build

1. Install the tools for your operating system:

   | OS | Tools |
   |---|---|
   | All | [rustup](https://rustup.rs), Git, and [Go 1.24](https://go.dev/dl/) for the test tools |
   | Windows | Visual Studio 2022 Build Tools with the C++ workload, and in the `PATH` [nasm](https://www.nasm.us) for x64 or [LLVM](https://releases.llvm.org) for ARM |
   | macOS | Xcode Command Line Tools, and `brew install pkg-config nasm` |
   | Linux | Docker, or the packages in the `toolchain` stage of the [Dockerfile](../Dockerfile) |

   rustup installs the Rust version that [rust-toolchain.toml](../rust-toolchain.toml) specifies.

2. Run `cargo xtask setup` one time.

`cargo xtask setup` builds FFmpeg with vcpkg. On Linux, it also builds libdrmtap.

## PipeWire devices for a direct connection

With PipeWire's PulseAudio server (`pipewire-pulse`), a viewer can already
hear the default output and the speakers stay on. This works just as on
PulseAudio. To let programs hear the viewer's microphone on PipeWire and
move playback to the viewer, install the two devices below.

Install a C compiler, pkg-config, the PipeWire utilities and development
headers (on Debian, `gcc libc6-dev pkg-config pipewire-bin libpipewire-0.3-dev`).
Run `sudo ipkvm-os-services --install-sound` once for the computer. It builds
the server module and its client against the installed version, outside
the AppImage.
Run it again after a PipeWire version change or when replacing devices from
an earlier development build. An incompatible or missing module leaves the
sound server free to start with just the ordinary devices.

As the desktop user with PipeWire running, repeat your service installation
command, `ipkvm-os-services --install-service --serve` with `--before-sign-in`
if you already use it. It saves the names of the current defaults in that
user's PipeWire configuration. To override either name, use the device's
`node.name` from `pw-dump` in the service's `config.toml`, then repeat this step.

```toml
[audio]
speakers = "desk-output"
microphone = "desk-input"
```

You can stay signed in. Restart sound as the desktop user. Sound stops for
a moment and you may need to restart some programs.

```sh
systemctl --user restart pipewire pipewire-pulse wireplumber
```

If the devices are still missing, run `sudo ipkvm-os-services --install-sound`
and restart sound again.

Select **jetkvm-desktop** once as both output and microphone, then reconnect
the viewer. If the desktop switches away, select them again by hand.
The viewer can confirm speaker takeover while the virtual output is selected.
Run `sudo ipkvm-os-services --install-sound` again if the installed client
predates those reports.
The service never changes the selection. If neither the configured speakers
nor a viewer can play sound, the output disappears so the desktop can use
another device. It returns when either is available again. The virtual
microphone works even on a computer without a physical microphone.
Ordinary updates leave the module and saved names in place.

With these devices a newer viewer takes over the output and microphone while it
uses the direct connection, even when muted and regardless of `keep-speakers-on`.
An older viewer takes them when its direct connection starts. Programs hear the
viewer's voice when the microphone is on and silence when it is off. When the
viewer gives the devices back, existing recordings stay silent until reopened.
New recordings hear the local microphone if present. With `allow-sound = false` or
`allow-microphone = false`, that direction stays local. A connection without
audio claims neither device. The client leaves after four seconds without a claim
renewal from a newer viewer or without contact from an older one. The server
restores local links even when the service is killed.

Run `ipkvm-os-services --uninstall-service --serve` to remove that user's
startup entry and `sudo ipkvm-os-services --uninstall-sound` to remove the
module for all users. The running server keeps its local links until it
restarts. The [isolated bench](../tools/sound-bench) tests these devices.

## Microphone for a direct connection on a Mac

Select the real input in Sound, then run
`sudo ipkvm-os-services --install-microphone` and select **jetkvm-desktop**
as the input. Update every copy of OS Services on the Mac and repeat the
command if you have an older driver.
The installer saves the original default input’s Core Audio UID, even across
reinstalls. To use another input, put its UID in
`~/.config/ipkvm-os-services/config.toml` and restart the direct service.
`SwitchAudioSource -a -t input -f json` lists the UIDs if you have
`switchaudio-osx` installed.

```toml
[audio]
microphone = "desk-input-uid"
```

With no viewer connected, the direct service opens that input only while
a program records from **jetkvm-desktop**. Core Audio tells the service when
recording begins. Audio before the hardware starts cannot be captured.
The startup time depends on the device and its driver. Once capture starts,
the service forwards 480 samples at a time (10 ms at 48 kHz), keeping
one 10 ms block in reserve because the two audio callbacks run independently.
Each recording app needs its own
microphone permission. The first time the installed **IP-KVM OS Services**
app needs the real input, macOS [asks separately for that app](https://developer.apple.com/documentation/avfoundation/requesting-authorization-to-capture-and-save-media).
Installing the driver and connecting a viewer do not request that permission.
A manual run from a terminal can use an existing grant but never prompts.
If you decline, the input is missing, or the direct service is stopped,
local recordings get silence. You can change the grant under **System
Settings → Privacy & Security → Microphone**.
If the service stops during a local recording, the same recording hears
the room again when the service restarts.

While connected, programs hear only the viewer. They hear silence when the
viewer’s microphone is off or `allow-microphone = false`. The viewer’s voice
does not require permission for OS Services to record the room. When the
viewer leaves, close the microphone in every app
using it. The next recording can then hear the room.

`sudo ipkvm-os-services --uninstall-microphone` removes the driver and the
saved UID.

## Lint all three systems on Linux

After setup, run `mise install --locked` and then `task lint:fc`.
Clippy checks the Rust code and tests for Linux, Windows (GNU) and macOS.
Warnings in the service or xtask fail the task. Warnings in dependencies do not.
The first run installs the missing Rust targets. The tests themselves still
run on their own systems.

Run `task --list` for the other development commands. `task test` runs the Rust
tests with nextest. `task unused` needs a nightly Rust toolchain.

## Build commands

| Command | What it does |
|---|---|
| `cargo xtask build` | Builds the service in release mode. |
| `cargo xtask test` | Runs the unit tests of the service and the Go tools. |
| `cargo xtask lint` | Checks formatting, clippy, gofmt and go vet. |
| `cargo xtask package` | Builds the installers for this operating system and processor into `dist/`. |
| `cargo xtask ci` | Runs setup, lint, test and package, as the CI job does. |
| `cargo xtask docker` | Runs `cargo xtask ci` for Linux in Docker and copies `dist/` out. |
| `cargo xtask e2e -- <lab file>` | Builds the checkout and tests it on the computers of a lab. See [tools/e2e](../tools/e2e/README.md). |
| `cargo xtask perf -- <lab file>` | Builds the checkout and measures its video pipeline on the computers of a lab. See [tools/perf](../tools/perf/README.md). |

These options change the commands:

- `--skip-go` removes the Go tools from `test`, `lint` and `ci`.
- `--hardware` adds the tests that need a hardware encoder to `test` and `ci`.

On Windows, test D3D11 pointer blending, snapshots and uploads separately with `cargo test --release dxgi::hardware::nvenc -- --ignored` on NVIDIA or `cargo test --release dxgi::hardware::amf -- --ignored` on AMD. Each test requires its encoder to open a renderable texture pool.

## Run a build

If two copies of the service run, they take the USB session of the KVM from each other. Stop the installed service before you run a build.

1. Stop the installed service:

   | OS | Command |
   |---|---|
   | Linux | `systemctl --user stop ipkvm-os-services` |
   | Linux without systemd | `pkill -xf "$HOME/.local/share/ipkvm-os-services/app/AppRun --run"` |
   | macOS | `launchctl bootout gui/$(id -u)/com.jetkvm.os-services` |
   | Windows (PowerShell) | `& "$env:LOCALAPPDATA\IP-KVM OS Services\ipkvm-os-services.exe" --stop` |

2. Run `target/release/ipkvm-os-services --run`. On Linux and macOS, the service writes its log to the terminal. On Windows, it writes its log to the log file. `--serve` writes it to a console on every system.
3. To stop the build on Linux or macOS, press Ctrl+C. On Windows, run the command in step 1 again.
4. To start the installed service again, open the app, or sign out and sign in again.

On macOS, a service that you start manually does not offer updates to the KVM.

## Test sound with two Windows users

1. As a standard user, install the service with `--install-service --serve` so it runs with the scheduled task's permissions. Connect a viewer and play sound on the computer. Both the speakers and the viewer should play it.
2. Switch to a second test account, then switch back without signing it out. Play sound again. The speakers should play it and the viewer should hear silence. Check this also with a viewer that connects while both users are signed in.
3. Keep the sound playing. In Task Manager, sign out the disconnected test account with administrator rights. Sound should return to the viewer without reconnecting or switching users again.

## What encoding on the processor costs

These are the pictures a second of a direct connection while the screen scrolls, measured in a virtual machine with Linux on a processor of 2017:

| Screen | 2 cores | 4 cores |
| --- | --- | --- |
| 1920x1080 | 60 | 60 |
| 2560x1440 | 40 to 55 | 55 |
| 3840x2160 | 15 | 20 to 25 |

That takes one core, and up to two on a larger screen. While nothing changes on the screen, the service takes a tenth of a core, and a quarter at 3840x2160.

## Test video capture without a KVM

This test is available only on Linux. `--capture-test` runs the same capture and hardware encoding as a KVM session. It writes the video to a file and does not send it to a KVM. The result shows if a problem is in capture and encoding on this computer, or in the connection to the KVM.

```sh
./<file>.AppImage --capture-test out.h264 30
```

This command records 30 seconds of the display to `out.h264`. Then it shows the frame rate and the bitrate that it got. To play the file, use `ffplay out.h264` or VLC.

- To change the bitrate during the test, as a KVM does when its network changes, add `--capture-test-retarget-after SECONDS KBPS`. After that number of seconds, the encoder gets the new bitrate in kbit/s.
- To select the display, add `--capture-test-display NAME`.
- To encode H.265 instead of H.264, add `--capture-test-h265`.

The test also writes the time of each stage of a frame every 5 seconds, in a line that starts with `kms vaapi stages` or `kms nvenc stages`. Each stage shows its median and its 95th percentile in milliseconds. To get these lines from a service that you run with `--run`, set the environment variable `OS_SERVICES_KMS_STAGES=1`. The stages are:

- Intel and AMD: `pace` (the wait for the next frame), `grab`, `map`, `cursor`, `compose`, `submit`, `encode` and `write`.
- NVIDIA: `pace`, `grab`, `cursor`, `draw`, `copy` and `encode`.

## Test the monitors of an X11 session

This test arranges two monitors of an X server in several ways, with other sizes, turned, scaled and in each other's place. It checks that each copy of the screen is of one monitor, pixel by pixel, and that a capture from before a new arrangement gives no copy any more. Run it in a virtual machine, never on your own desktop. The machine needs `xrandr` and two monitors that have the modes 1280x720 and 1024x768, such as those of QEMU's `virtio-vga,max_outputs=2`. A window manager must not run.

```sh
echo on | sudo tee /sys/class/drm/card*-Virtual-2/status
sudo Xorg :7 vt3 &
IPKVM_TEST_DISPLAY=:7 cargo test a_copy_is_always_of_the_chosen_monitor -- --ignored
```

Repeat with `-extension MIT-SHM` on the Xorg command line to check copies sent in the server's reply.

### On a real AMD or Intel card

A virtual machine has no VAAPI encoder, so nobody has seen what one makes of an X11 screen. If you have such a computer, sign in to an X11 session with two monitors, and tell us what you find in an issue. `NAME` is a display such as `card0-DP-1`, as `ls /sys/class/drm` shows it.

1. **The encoder:** run `--capture-test out.h264 30 --capture-test-display NAME`, as above. The first lines have to name `h264_vaapi`, and those that start with `kms vaapi stages` have the time that each stage takes.
2. **The picture:** show red, green, blue and gray areas and small text meanwhile, and move the pointer onto that monitor and away from it. Play `out.h264`. Look for wrong colors, for blocks out of place, and for a picture that changes with the pointer.
3. **New arrangements:** connect with a viewer. Swap the monitors, turn one, scale one up and down, make the other one primary, and pull and plug a cable. The viewer must never show a part of another monitor.
4. **The mouse:** after each of these, click in the four corners and in the middle, directly and through a KVM.
5. **Other users:** switch to another user and back. The viewer must show nothing of the other desktop.
6. **Speed.** Compare CPU use by the service and Xorg and the times from step 1 with the previous release. Measure at rest, while scrolling and while playing a video. Repeat the idle measurement with a driver that converts pictures but lacks an H.264 encoder. With the OpenH264 library installed, look for `openh264` and `kms vaapi stages` in the same log.

## Release

A pushed tag such as `1.0.0` starts [release.yml](../.github/workflows/release.yml). It runs the jobs of [build.yml](../.github/workflows/build.yml) for every system, and then one job publishes all files on GitHub and the cask in `romnn/homebrew-tap`. Until the release is public, a job that fails or a file that is missing stops it. If only the cask fails after that, run the failed job again, and only that one: it replaces the files with equal ones, while a new build would change the checksums of files that are public already.

### The certificate of the Mac app

macOS keeps the permissions of an app for its identifier and for the certificate that signed it. So every release has the same certificate. We made it ourselves, and Apple has no part in it. Without it, a build is signed ad hoc, and macOS takes each one for another app. A release fails if any other certificate, or none, signed its app.

Make it one time, and answer with a password of your choice:

```sh
cd "$(mktemp -d)"
cat > certificate.cnf <<'EOF'
[req]
prompt = no
distinguished_name = name
x509_extensions = code_signing
[name]
CN = IP-KVM OS Services (romnn)
[code_signing]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
EOF
openssl req -x509 -newkey rsa:2048 -nodes -days 7300 -config certificate.cnf \
  -keyout key.pem -out certificate.pem
openssl pkcs12 -export -inkey key.pem -in certificate.pem -out certificate.p12 \
  -keypbe PBE-SHA1-3DES -certpbe PBE-SHA1-3DES -macalg sha1
base64 < certificate.p12 | gh secret set MACOS_CERTIFICATE --repo romnn/os-services
gh secret set MACOS_CERTIFICATE_PASSWORD --repo romnn/os-services
gh variable set MACOS_CERTIFICATE_SHA1 --repo romnn/os-services \
  --body "$(openssl x509 -in certificate.pem -noout -fingerprint -sha1 | cut -d= -f2 | tr -d :)"
```

It is valid for 20 years. The options of `openssl pkcs12` make a file that macOS reads. The last command stores the fingerprint, which names the certificate and is no secret.

Then put `certificate.p12` and its password into your password manager, and delete the folder. GitHub shows no secret again. If both copies are lost, the next release needs another certificate, and every user has to allow the app again.

## Test tools

| Tool | Use it to |
|---|---|
| [e2e](../tools/e2e/README.md) | Test a build end to end on real computers through a real KVM. |
| [standin](../tools/standin) | Test a whole KVM session without a KVM. CI does it after each build for x86-64, on Windows and Linux, and on Windows for ARM when the workflow **Build** is started by hand. On a Linux computer, `machine.sh` runs it in a virtual machine. |
| [windows-setup](../tools/windows-setup/check.ps1) | Install, update and remove the service with the setup on Windows, and check that the service for viewers without a KVM stays registered. CI does it after each build for x86-64. |
| [mac-session](../tools/mac-session/session.py) | Run whole sessions of `--serve` on GitHub's Mac with the viewer's client, for each pull request that changes the code for the Mac and when the workflow **Mac session** is started by hand. |
| [windows-microphone](../tools/windows-microphone/check.py) | Install VB-CABLE on Windows, and check that programs hear a viewer of `--serve` through it. CI does it for each pull request that changes the microphone, and when the workflow **Windows microphone** is started by hand. |
| [perf](../tools/perf/README.md) | Measure the frame rate, the stage times and the key-to-video latency of a build, with the same lab file as e2e. |
