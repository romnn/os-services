# Can PipeWire own both routes?

Run `tools/sound-bench/run.sh` from the checkout. It uses Cargo's rootless
Docker daemon. Only the image build needs a network. Each run has an empty
runtime directory, no bind mounts, no sound device and no external network.
Before starting even the session bus, `isolate.sh` checks the routes, named
Unix sockets, socket files, device directory and server overrides.

The image builds and installs the same module as the service. Only the two
stand-ins for the hardware come from the test configuration. The module
creates the stereo output, mono microphone and silent port. The bench adds
the user's configuration to a running session and checks that the devices
appear after restarting only PipeWire, pipewire-pulse and WirePlumber.
The session bus and runtime directory stay in place. The bench checks
playback when speakers disappear and return, voice without a physical
microphone, the session manager's default metadata, passive links, incomplete viewer,
kill recovery, isolation of existing calls, median added delay (at most
4 ms), suspension and startup with an incompatible or removed module.
It exercises the installed client with both directions and each alone,
with speech, with the microphone off, and with an unresponsive service.

## Prototype measurements

I first tried two stock passive loopbacks. I selected the virtual sink and
source, gave the dummy hardware session priority 1000 and created a temporary
sink and source at 2000 on one client connection. All three stacks moved both
streams back on client death. Between the two creations playback had already
moved while the real mic was still linked. With the two local devices pinned
by `target.object`, **0 of 2** links moved on any stack.

The original C module built separately in each image with GCC, `-shared -fPIC`
and the distribution's `pkg-config --cflags --libs libpipewire-0.3`. PipeWire
creates the devices and the module links the named ports at startup. Both
viewer ports on one node constitute the claim. Losing either restores the
passive local links. No client edits a local link or runs a cleanup command.

The prototype was 116 lines, about 90 for switching and 26 for existing recordings.
The shared objects were 17,072 bytes on Debian 12, 17,240 on Ubuntu 24.04
and 17,232 on Ubuntu 26.04.

Before restoring local input the module moves every recording to the monitor
of an empty filter. The link lives as long as that recording. This needs one
silent port and no list of applications. The raw timing probe checks that its
recording stays silent while the physical microphone supplies samples, then
opens a new recording for the next measurement.

In a separate Debian 12 test, two headless Baresip 1.0 endpoints called each
other over container loopback with the PipeWire ALSA input pinned to the
virtual mic. Both capture node serials stayed the same through mute, viewer
death and unmute. Both remained linked to silence. An application that
reopens capture on unmute will instead hear the local mic.

## How to read the numbers

The source numbers every frame, positive for playback and negative for the
mic. The viewer sends a distinct constant. A single four-channel capture
compares the two sides of the same dummy sink (right direct, left via the
virtual sink) and the direct and virtual mic. Equal nonzero samples identify
the same frame. The difference in their positions gives the added delay.
Zero samples are reported separately. At 48 kHz, divide frames by 48 for ms.

Playback gaps count missing frame numbers between the last sample at one
destination and the first at the other. Mic gaps count zeros before the
viewer signal. The idle test runs before attaching the direct mic tap and
after removing it. With WirePlumber's usual timeout the dummy mic suspended
about five seconds after close. With `node.suspend-on-idle` it was suspended
at the first check on all three stacks.

Each row covers five startup kills, one kill with only a playback port and
six active kills. Three recordings started before the viewer arrived and
three during its session. All six received silence after the kill while a
second copy of the same recorder received local input.

These are short mono runs at a fixed 128-frame quantum. They test the graph
and node state. Hardware latency and physical device handles are untested.
An earlier run had one 128-frame hole in local playback on each Ubuntu image
and a 384-frame switch gap on the newer one. The table gives one complete
run. Gaps depend on scheduling.

| System | PipeWire / WirePlumber | Local links | Restored | Output median/p95/max (frames) | Mic median/p95/max | Worst gap out/mic | Idle mic | Old silent, new local |
|---|---|---:|---:|---:|---:|---:|---|---:|
| Debian 12 | 0.3.65 / 0.4.13 | 2 | 12/12 | 128/128/128 | 0/0/0 | 256/128 | suspended | 6/6 |
| Ubuntu 24.04 | 1.0.5 / 0.4.17 | 2 | 12/12 | 128/128/128 | 0/0/0 | 256/128 | suspended | 6/6 |
| Ubuntu 26.04 | 1.6.2 / 0.5.13 | 2 | 12/12 | 128/128/128 | 0/0/0 | 384/256 | suspended | 6/6 |

FEASIBLE: a PipeWire module switches passive links with the lifetime of one viewer node and moves existing recordings to silence.
