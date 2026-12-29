import json
import os
import socket
import subprocess as sp
import time
import wave
from array import array
from pathlib import Path
from statistics import median


def device(name, kind, position="MONO"):
    return f""" {{
        factory.name = support.null-audio-sink
        node.name = {name}
        object.linger = true
        node.suspend-on-idle = true
        media.class = Audio/{kind}
        audio.position = [ {position} ]
        adapter.auto-port-config = {{ mode = dsp monitor = true position = preserve }}
    }}"""


if not Path("/.dockerenv").exists() or Path("/dev/snd").exists():
    raise SystemExit("Run through run.sh inside an isolated container")

config = Path("/etc/pipewire/pipewire.conf.d/bench.conf")
config.parent.mkdir(parents=True, exist_ok=True)
speakers = device("speakers", "Sink", "FL FR")
mic = device("mic", "Source/Virtual")
config.write_text(f"""
context.properties = {{ default.clock.rate = 48000 default.clock.min-quantum = 128 default.clock.max-quantum = 128 default.clock.quantum = 128 }}
context.objects = [ {{ factory = adapter args = {speakers} }} ]
""")


def graph():
    # A change during pw-dump can append an update to the initial snapshot.
    snapshot, _ = json.JSONDecoder().raw_decode(sp.check_output(["pw-dump"], text=True).lstrip())
    return snapshot


def nodes():
    return {o["info"]["props"]["node.name"]: o["info"]["state"]
            for o in graph() if o["type"].endswith(":Node")}


def unplug(name):
    node = next(o for o in graph() if o["type"].endswith(":Node")
                and o["info"]["props"]["node.name"] == name)
    sp.run(["pw-cli", "destroy", str(node["id"])], check=True)


def wait_for(predicate):
    for _ in range(80):
        if predicate():
            return
        time.sleep(0.1)
    sp.run(["pw-link", "-l"])
    raise RuntimeError(nodes())


def probe(name, *args):
    with open(name, "wb") as file:
        return sp.Popen(["./probe", name, *args], stdout=file)


def recorder(name):
    return sp.Popen(["pw-record", "--target=ipkvm.input", "--channels=1", "--rate=48000",
                     "--format=s16", name + ".wav"])


def finish(process):
    process.kill()
    status = process.wait()
    assert status == -9


def recording(process, name):
    process.terminate()
    process.wait()
    with wave.open(name + ".wav") as f:
        return array("h", f.readframes(f.getnframes()))


def local():
    links = sp.check_output(["pw-link", "-l"], text=True)
    return ("ipkvm.viewer:" not in links and "|-> speakers:playback_FL" in links
            and "|-> speakers:playback_FR" in links and "|-> ipkvm.input:input_MONO" in links)


def reopen_call():
    outputs = sp.check_output(["pw-link", "-o"], text=True).splitlines()
    quiet = next(port for port in outputs if port.startswith("ipkvm.quiet:"))
    sp.run(["pw-link", "-d", quiet, "sink:call"], check=True)
    sp.run(["pw-link", "ipkvm.input:capture_MONO", "sink:call"], check=True)


def samples(start):
    with open("sink", "rb") as f:
        f.seek(start)
        return array("i", f.read())


def position():
    return Path("sink").stat().st_size


def observe():
    start = position()
    time.sleep(.25)
    data = samples(start)
    assert len(data) >= 4 * 4800
    return (data[i::4] for i in range(4))


def displacement(reference, routed):
    # Compare the positions of identical samples in one four-channel
    # recording. A zero is a hole and cannot identify a frame.
    positions = {x: j for j, x in enumerate(reference) if x}
    delays = [j - positions[x] for j, x in enumerate(routed) if x in positions]
    assert len(delays) >= 4800
    return delays


def summary(values):
    values.sort()
    return "/".join(str(v) for v in (median(values), values[(len(values)*95-1)//100], values[-1]))


def start_sound():
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    server = sp.Popen(["pipewire"])
    wait_for(lambda: (runtime / "pipewire-0").is_socket())
    pulse = sp.Popen(["pipewire-pulse"])
    policy = sp.Popen(["wireplumber"])
    wait_for(lambda: (runtime / "pulse/native").is_socket()
             and any(o.get("props", {}).get("metadata.name") == "default"
                     and o.get("metadata") for o in graph()))
    return server, pulse, policy


def microphone_loaded():
    ports = sp.check_output(["timeout", "0.5", "pw-link", "-o"], text=True)
    return any(port.startswith("ipkvm.input:") for port in ports.splitlines())


def stop_sound():
    for process in (policy, pulse, server):
        process.terminate()
        assert process.wait() == 0


sp.run(["dpkg-query", "-W", "pipewire-bin", "wireplumber"], check=True)
server, pulse, policy = start_sound()
assert "speakers" in nodes()

# Install the user's entry while the desktop and sound server are running.
entry = Path.home() / ".config/pipewire/pipewire.conf.d/90-ipkvm.conf"
entry.parent.mkdir(parents=True)
entry.write_text(json.dumps({"context.modules": [{
    "name": "libpipewire-module-ipkvm",
    "args": {"speakers": "speakers", "microphone": "mic",
             "defaults": {"speakers": "speakers", "microphone": "mic"}},
    "flags": ["ifexists", "nofail"],
}]}, indent=2, sort_keys=True))
assert not microphone_loaded()
stop_sound()
server, pulse, policy = start_sound()
wait_for(lambda: {"ipkvm.input", "ipkvm.quiet", "ipkvm.output"} <= nodes().keys())
assert microphone_loaded()
print("Restarting only PipeWire, pipewire-pulse and WirePlumber loaded the devices")

# The first viewer can speak even before the computer has a microphone.
viewer = probe("viewer")
wait_for(lambda: "ipkvm.viewer:voice" in sp.check_output(["pw-link", "-l"], text=True))
test = recorder("headless")
time.sleep(.3)
assert recording(test, "headless").count(-16384) > 4800
unplug("speakers")
wait_for(lambda: "speakers" not in nodes())
assert "ipkvm.output" in nodes()
finish(viewer)
wait_for(lambda: "ipkvm.output" not in nodes())
sp.run(["pw-cli", "create-node", "adapter", speakers], check=True)
sp.run(["pw-cli", "create-node", "adapter", mic], check=True)
wait_for(local)
unplug("speakers")
wait_for(lambda: "ipkvm.output" not in nodes())
sp.run(["pw-cli", "create-node", "adapter", speakers], check=True)
wait_for(local)
assert nodes()["mic"] == "suspended"
wait_for(lambda: any(o.get("props", {}).get("metadata.name") == "default"
                     and len(o.get("metadata", [])) >= 2 for o in graph()))
metadata = next(o for o in graph() if o.get("props", {}).get("metadata.name") == "default")
for key in ("default.audio.sink", "default.audio.source"):
    entry = next(m for m in metadata["metadata"] if m["subject"] == 0 and m["key"] == key)
    assert entry["value"]["name"] in nodes()
test = recorder("open")
wait_for(lambda: nodes()["mic"] == "running")
finish(test)
closed = time.monotonic()
wait_for(lambda: nodes()["mic"] == "suspended")
print(f"Local links present. Mic suspended, running, suspended again after {time.monotonic()-closed:.2f} s")

# Even an idle desktop can have a viewer. A service that stops answering
# must lose its node without help from the network thread.
service, client = socket.socketpair(type=socket.SOCK_SEQPACKET)
viewer = sp.Popen(["/usr/local/libexec/ipkvm-pipewire", "both"], stdin=client)
client.close()
service.settimeout(3)
assert len(service.recv(4096)) == 480 * 8 + 2
assert nodes()["mic"] == "suspended"
assert viewer.wait(timeout=6) != 0
service.close()
wait_for(local)

# Catch the client between launch and a complete pair of ports.
for delay in (0, .002, .005, .01, .02):
    viewer = probe("viewer")
    time.sleep(delay)
    finish(viewer)
    wait_for(local)
half = probe("viewer", "ear")
wait_for(lambda: "ipkvm.viewer" in nodes())
assert local()
finish(half)
wait_for(lambda: "ipkvm.viewer" not in nodes())

# Neither side of the timing comparison may hold the microphone open
# during the idle check above. The direct reference alone would do so.
source = probe("source")
sink = probe("sink")
wait_for(lambda: {"source", "sink"} <= nodes().keys())
for a, b in [
    ("source:play", "sink:direct"),
    ("source:play", "ipkvm.output:playback_FL"),
    ("source:mic", "mic:input_MONO"),
    ("speakers:monitor_FL", "sink:local"),
    ("mic:capture_MONO", "sink:real"),
    ("ipkvm.input:capture_MONO", "sink:call"),
]:
    sp.run(["pw-link", a, b], check=True)

play_delay, mic_delay, play_gaps, mic_gaps = [], [], [], []
holes = [0] * 4
VOICE = -2097152
for i in range(6):
    time.sleep(.1)
    direct, speaker, real, call = observe()
    for channel, values in enumerate((direct, speaker, real, call)):
        holes[channel] += values.count(0)
    assert min(speaker) >= 0 and max(call) <= 0 and min(call) > VOICE
    play_delay.extend(displacement(direct, speaker))
    mic_delay.extend(displacement(real, call))

    start = position()
    already_open = i % 2 == 1
    if already_open:
        old = recorder("old")
    time.sleep(.1)
    viewer = probe("viewer")
    wait_for(lambda: "ipkvm.viewer:voice" in sp.check_output(["pw-link", "-l"], text=True))
    time.sleep(.1)
    if not already_open:
        old = recorder("old")
    direct, speaker, real, call = observe()
    assert not any(speaker) and call.count(VOICE) > 4800 and set(call) <= {VOICE, 0}
    finish(viewer)
    wait_for(local)
    new = recorder("new")
    time.sleep(.25)
    old_audio = recording(old, "old")
    new_audio = recording(new, "new")
    assert old_audio.count(-16384) > 4800 and not any(old_audio[-4800:])
    voice_start = old_audio.index(-16384)
    assert set(old_audio[voice_start:]) == {-16384, 0}
    assert already_open == any(old_audio[:voice_start])
    assert sum(-16384 < x < 0 for x in new_audio) > 4800
    assert min(new_audio) > -16384 and max(new_audio) <= 0

    ear = array("i", Path("viewer").read_bytes())
    heard = [x for x in ear if x]
    data = samples(start)
    assert len(set(heard).intersection(data[::4])) > 4800
    # Compare the last and first playback frame numbers across each
    # handoff. The raw recording stays silent even as the real mic runs.
    speaker, real, call = data[1::4], data[2::4], data[3::4]
    first = call.index(VOICE)
    last = len(call) - 1 - call[::-1].index(VOICE)
    middle = (first+last)//2
    before = next(x for x in reversed(speaker[:middle]) if x)
    after = next(x for x in speaker[middle:] if x)
    play_gaps.extend([heard[0]-before-1, after-heard[-1]-1])
    mic_gaps.append(next(j for j, x in enumerate(reversed(call[:first])) if x))
    assert any(real[-4800:]) and not any(call[-4800:])
    assert set(call[first:]) == {VOICE, 0}
    reopen_call()

# The installed client uses a single socket for both directions. Silence
# must persist with the viewer's microphone off and when playback is muted.
for claim in ("both", "sound", "microphone"):
    service, client = socket.socketpair(type=socket.SOCK_SEQPACKET)
    viewer = sp.Popen(["/usr/local/libexec/ipkvm-pipewire", claim], stdin=client)
    client.close()
    service.settimeout(3)
    heard = []
    start = position()
    for _ in range(50):
        block = service.recv(4096)
        assert len(block) == 480 * 8 + 2
        heard.extend(array("f", block[:-2])[::2])
        service.send(bytes(960))
    data = samples(start)
    assert block[-2] == (claim != "sound")
    assert any(heard) == (claim != "microphone")
    assert any(data[1::4][-4800:]) == (claim == "microphone")
    assert any(data[3::4][-4800:]) == (claim == "sound")
    if claim != "sound":
        start = position()
        for _ in range(25):
            service.send(array("h", [-16384] * 480))
            service.recv(4096)
        assert samples(start)[3::4].count(VOICE) > 4800
    service.close()
    viewer.wait(timeout=2)
    wait_for(local)
    if claim != "sound":
        reopen_call()

finish(sink)
finish(source)
wait_for(lambda: nodes()["mic"] == "suspended")
assert policy.poll() is None and server.poll() is None
assert median(play_delay) <= 192 and median(mic_delay) <= 192
print("Passed 5 startup kills, 1 partial client, 6 active kills and 6 pairs of recordings")
print("Local silent frames (direct out, virtual out, direct mic, virtual mic)", *holes)
print("Added frames at 48 kHz (median/p95/max)")
print("output", len(play_delay), "samples", summary(play_delay),
      "worst gap entering/leaving", max(play_gaps[::2]), max(play_gaps[1::2]))
print("mic", len(mic_delay), "samples", summary(mic_delay), "worst gap entering", max(mic_gaps))

# The startup entry is harmless after an uninstall or a failed module load.
stop_sound()
config.with_name("mic.conf").write_text(f"context.objects = [ {{ factory = adapter args = {mic} }} ]")
# A module built for another library must fail before publishing anything.
lib = sp.check_output(["pkg-config", "--variable=moduledir", "libpipewire-0.3"], text=True).strip()
flags = sp.check_output(["pkg-config", "--cflags", "--libs", "libpipewire-0.3"], text=True).split()
sp.run(["cc", "-shared", "-fPIC", "-Wl,--wrap=pw_get_library_version", "switch.c",
        "-x", "c", "-", *flags, "-o", f"{lib}/libpipewire-module-ipkvm.so"],
       input=b'const char *__wrap_pw_get_library_version(void) { return "other"; }', check=True)
for state in ("incompatible", "removed"):
    if state == "removed":
        sp.run(["sh", "install.sh", "remove"], check=True)
    server = sp.Popen(["pipewire"])
    wait_for(lambda: (Path(os.environ["XDG_RUNTIME_DIR"]) / "pipewire-0").is_socket())
    assert {"speakers", "mic"} <= nodes().keys()
    assert not any(name.startswith("ipkvm.") for name in nodes())
    server.terminate()
    assert server.wait() == 0
    print("Ordinary devices available with the module", state)
