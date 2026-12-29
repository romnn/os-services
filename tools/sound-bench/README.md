# Can PipeWire own both routes?

Run `tools/sound-bench/run.sh` from the checkout. It uses Cargo's rootless
Docker daemon. Only the image build needs a network. Each run has an empty
runtime directory, no bind mounts, no sound device and no external network.
Before starting even the session bus, `isolate.sh` checks the routes, named
Unix sockets, socket files, device directory and server overrides.

The image builds and installs the same module as the service. Only the two
stand-ins for the hardware come from the test configuration. The module
creates the stereo output and the mono microphone. The bench adds
the user's configuration to a running session and checks that the devices
appear after restarting only PipeWire, pipewire-pulse and WirePlumber.
The session bus and runtime directory stay in place. The bench checks
playback when speakers disappear and return, voice without a physical
microphone, the session manager's default metadata, passive links, incomplete viewer,
kill recovery, the room coming back into an open recording, median added delay (at most
4 ms), suspension and startup with an incompatible or removed module.
It exercises the installed client with both directions and each alone,
with speech, with the microphone off, and with an unresponsive service.

## How to read the numbers

The source numbers every frame, positive for playback and negative for the
mic. The viewer sends a distinct constant. A single four-channel capture
compares the two sides of the same dummy sink (right direct, left via the
virtual sink) and the direct and virtual mic. Equal nonzero samples identify
the same frame. The difference in their positions gives the added delay.
Zero samples are reported separately. At 48 kHz, divide frames by 48 for ms.

Playback gaps count missing frame numbers between the last sample at one
destination and the first at the other. Mic gaps count zeros before and after
the viewer signal. The idle test runs before attaching the direct mic tap and
after removing it. With WirePlumber's usual timeout the dummy mic suspended
about five seconds after close. With `node.suspend-on-idle` it was suspended
at the first check on all three stacks.

Each row covers five startup kills, one kill with only a playback port and
six active kills. Three recordings started before the viewer arrived and
three during its session. All six heard the viewer, and after the kill the
local microphone again.

These are short mono runs at a fixed 128-frame quantum. They test the graph
and node state. Hardware latency and physical device handles are untested.
Gaps depend on scheduling.

| System | PipeWire / WirePlumber | Output median/p95/max (frames) | Mic median/p95/max | Worst gap out, entering/leaving | Worst gap mic, entering/leaving | Room back in an open recording |
|---|---|---:|---:|---:|---:|---:|
| Debian 12 | 0.3.65 / 0.4.13 | 0/0/0 | 128/128/128 | 128/128 | 128/128 | 6/6 |
| Ubuntu 24.04 | 1.0.5 / 0.4.17 | 0/0/0 | 128/128/128 | 128/128 | 128/128 | 6/6 |
| Ubuntu 26.04 | 1.6.2 / 0.5.13 | 0/0/0 | 128/128/128 | 128/128 | 128/128 | 6/6 |
