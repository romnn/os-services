import json
import os
import ctypes as c
import signal
import sys
import subprocess as sp
import time
import wave
from array import array
from pathlib import Path
from statistics import median


def device(name, kind, position, priority):
    return f""" {{
        factory.name = support.null-audio-sink
        node.name = {name}
        object.linger = true
        node.suspend-on-idle = true
        priority.session = {priority}
        media.class = Audio/{kind}
        audio.position = [ {position} ]
        adapter.auto-port-config = {{ mode = dsp monitor = true position = preserve }}
    }}"""


if not Path("/.dockerenv").exists() or Path("/dev/snd").exists():
    raise SystemExit("Run through run.sh inside an isolated container")

if len(sys.argv) > 1:
    lib = c.CDLL("./pipewire.so")
    pointer = c.c_void_p
    callback = c.CFUNCTYPE(None, pointer, c.POINTER(c.c_float), c.c_bool, c.POINTER(c.c_int16))
    lib.ipkvm_audio_open.argtypes = [pointer, pointer, c.c_bool]
    lib.ipkvm_audio_open.restype = pointer
    lib.ipkvm_audio_route.argtypes = [pointer, c.c_bool, c.c_bool]
    lib.ipkvm_audio_step.argtypes = [pointer, callback, pointer]
    lib.ipkvm_audio_close.argtypes = [pointer]
    graph = lib.ipkvm_audio_open(None, c.c_char_p(b"defaults"), False)
    assert graph
    viewer = sys.argv[1] == "viewer"
    running = True

    def stop(*_):
        global running
        running = False

    signal.signal(signal.SIGTERM, stop)
    with open("viewer" if viewer else os.devnull, "wb", buffering=0) as ear:
        @callback
        def transfer(_, playback, ready, voice):
            if not playback:
                return
            ear.write(array("i", (int(playback[2*i] * 4194304) for i in range(480))).tobytes())
            c.memmove(voice, (c.c_int16 * 480)(*([-16384] * 480)), 960)

        if viewer:
            lib.ipkvm_audio_route(graph, True, True)
        while running:
            assert lib.ipkvm_audio_step(graph, transfer, None) >= 0
        lib.ipkvm_audio_close(graph)
    sys.exit()

config = Path("/etc/pipewire/pipewire.conf.d/bench.conf")
config.parent.mkdir(parents=True, exist_ok=True)
# Give the stand-ins hardware priorities so the microphone wins over the
# speaker monitor when WirePlumber chooses a default input.
speakers = device("speakers", "Sink", "FL FR", 1000)
mic = device("mic", "Source/Virtual", "MONO", 2000)
config.write_text(f"""
context.properties = {{ default.clock.rate = 48000 default.clock.min-quantum = 128 default.clock.max-quantum = 1024 default.clock.quantum = 128 }}
context.objects = [ {{ factory = adapter args = {speakers} }} {{ factory = adapter args = {mic} }} ]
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


def defaults():
    return {entry["key"]: entry["value"]["name"]
            for o in graph() if o.get("props", {}).get("metadata.name") == "default"
            for entry in o.get("metadata", []) if entry["subject"] == 0
            and entry["key"] in ("default.audio.sink", "default.audio.source")}


def selected(speakers, mic):
    return defaults() == {"default.audio.sink": speakers, "default.audio.source": mic}


def wait_for(predicate):
    for _ in range(80):
        if predicate():
            return
        time.sleep(0.1)
    sp.run(["pw-link", "-l"])
    raise RuntimeError(nodes())


def probe(name):
    with open(name, "wb") as file:
        return sp.Popen(["./probe", name], stdout=file)


def recorder(name):
    return sp.Popen(["pw-record", "--channels=1", "--rate=48000",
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
             and selected("speakers", "mic"))
    return server, pulse, policy


def service(route="local"):
    return sp.Popen([sys.executable, __file__, route])


sp.run(["dpkg-query", "-W", "pipewire-bin", "wireplumber"], check=True)
server, pulse, policy = start_sound()
daemon = service()
wait_for(local)
assert {"ipkvm.input", "ipkvm.output"} <= nodes().keys()
assert selected("speakers", "mic")
wait_for(lambda: nodes()["mic"] == nodes()["speakers"] == "suspended")

for kind, name in (("sink", "ipkvm.output"), ("source", "ipkvm.input")):
    sp.run(["pw-metadata", "0", f"default.configured.audio.{kind}",
            json.dumps({"name": name}), "Spa:String:JSON"], check=True, stdout=sp.DEVNULL)
wait_for(lambda: selected("ipkvm.output", "ipkvm.input"))

# A picked device keeps its identity while a real speaker goes away.
unplug("speakers")
wait_for(lambda: "speakers" not in nodes())
assert "ipkvm.output" in nodes()
sp.run(["pw-cli", "create-node", "adapter", speakers], check=True)
wait_for(local)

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

time.sleep(.25)
play_delay, mic_delay = [], []
VOICE = -2097152
for hard in (False, True):
    direct, speaker, real, call = observe()
    play_delay.extend(displacement(direct, speaker))
    mic_delay.extend(displacement(real, call))

    start = position()
    if hard:
        finish(daemon)
    else:
        daemon.terminate()
        assert daemon.wait() == 0
    daemon = service()
    wait_for(local)
    _, speaker, _, call = observe()
    data = samples(start)
    for channel in (1, 3):
        frames = data[channel::4]
        assert frames.count(0) < len(frames) // 20, (hard, channel, frames.count(0))
print("Continuous local audio across a clean restart and SIGKILL")

daemon.terminate()
assert daemon.wait() == 0
for quantum in (128, 1024):
    sp.run(["pw-metadata", "-n", "settings", "0", "clock.force-quantum", str(quantum)], check=True)
    test = recorder("call")
    viewer = service("viewer")
    wait_for(lambda: "ipkvm.viewer:voice" in sp.check_output(["pw-link", "-l"], text=True))
    time.sleep(.2)
    direct, speaker, _, call = observe()
    assert not any(speaker) and set(call) <= {VOICE, 0}
    assert call.count(VOICE) > .85 * len(call)
    # Let the viewer finish the last block of the observation.
    time.sleep(.1)
    if quantum == 128:
        viewer.terminate()
        assert viewer.wait() == 0
    else:
        finish(viewer)
        daemon = service()
    wait_for(local)
    time.sleep(.25)
    audio = recording(test, "call")
    last = len(audio) - audio[::-1].index(-16384)
    assert sum(-16384 < x < 0 for x in audio[last:]) > 4800
    ear = array("i", Path("viewer").read_bytes())
    assert len(set(ear).intersection(direct)) > .85 * len(direct)
    print(f"Viewer gets both directions at {quantum} frames. Open call gets the real mic back.")

finish(sink)
finish(source)
wait_for(lambda: nodes()["mic"] == nodes()["speakers"] == "suspended")
print("Speakers and microphone suspend when idle")
assert policy.poll() is None and server.poll() is None
assert median(play_delay) <= 192 and median(mic_delay) <= 192
print("Added frames at 48 kHz (median/p95/max)")
print("output", len(play_delay), "samples", summary(play_delay))
print("mic", len(mic_delay), "samples", summary(mic_delay))
daemon.terminate()
assert daemon.wait() == 0
