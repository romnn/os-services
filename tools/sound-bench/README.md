# PipeWire sound bench

Run `tools/sound-bench/run.sh` from the checkout. It uses Cargo's rootless
Docker daemon and runs the service's PipeWire client on Debian 12 and Ubuntu
24.04 and 26.04. Each container has its own sound server, an empty runtime
directory, no bind mounts, no sound device and no external network.

The stand-ins for the speakers and microphone send numbered frames, and the
viewer sends a distinct constant. A four-channel recording compares direct
and routed samples. Divide the reported frame counts by 48 for milliseconds.
The bench also checks local audio across restarts, audio in both directions
during a viewer session, recovery into an open recording and suspension
when idle. The graph runs at 48 kHz. The viewer test checks a 128-frame
quantum with a clean shutdown and a 1,024-frame quantum with a forced stop.
