"""Says whether programs on Windows hear a viewer of `--serve`, through VB-CABLE:

    check.py SERVICE EXAMPLE PROGRAMS

SERVICE is the program, and EXAMPLE the built example `microphone` of the viewer's
client. PROGRAMS has a folder each with what is in the archives of VB-CABLE, Voicemeeter
and the module AudioDeviceCmdlets for PowerShell: `cable`, `voicemeeter` and
`AudioDeviceCmdlets`. It needs an administrator and ffmpeg. The last line says PASSED.

GitHub's computers have no sound card, so an output of Voicemeeter stands in for the
speakers. It is of the same maker as VB-CABLE, and must never get the voice.

Run it only in a virtual machine: it installs these drivers, and gives the service a
new key.
"""

import os
import re
import subprocess
import sys
import threading
import time
from pathlib import Path

sys.path.append(str(Path(__file__).resolve().parents[1]))
from tone import RATE, SILENCE, Recording, Wrong, check

SERVICE, EXAMPLE, PROGRAMS = (Path(argument).resolve() for argument in sys.argv[1:])
ADDRESS = "127.0.0.1:8080"
MICROPHONE = "CABLE Output (VB-Audio Virtual Cable)"
LIMIT = 120
LOCAL, ROAMING = (Path(os.environ[name]) / "ipkvm-os-services" for name in ("LOCALAPPDATA", "APPDATA"))


def until(what, look, right):
    """Looks until it is right, and returns what it saw then."""
    deadline = time.monotonic() + LIMIT
    while not right(seen := look()):
        if time.monotonic() > deadline:
            raise SystemExit(f"FAILED: {what}, but after {LIMIT} s it is {seen}")
        time.sleep(0.1)
    return seen


class Program:
    """A program that runs beside the check, and the lines that it says."""

    def __init__(self, *command):
        self.lines = []
        self.process = subprocess.Popen(
            command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, bufsize=1
        )
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.process.stdout:
            print(f"  {self.process.pid}: {line}", end="", flush=True)
            self.lines.append(line.rstrip("\n"))

    def ask(self, line, answer):
        since = len(self.lines)
        self.process.stdin.write(line + "\n")
        self.says(answer, since)

    def says(self, pattern, since=0):
        until(
            f"it should say {pattern!r}",
            lambda: self.lines[since:],
            lambda lines: any(re.search(pattern, line) for line in lines),
        )


def make_key():
    """Gives this computer a new key, and returns its public half."""
    (LOCAL / "key").unlink(missing_ok=True)
    return subprocess.run([SERVICE, "--print-key"], capture_output=True, text=True, check=True).stdout.strip()


def introduce():
    """Lets the service and the viewer's client know each other's key."""
    viewer = make_key()
    # The key file of a viewer is like the one of the service.
    key = LOCAL / "key-of-the-viewer"
    (LOCAL / "key").replace(key)
    os.environ["VIEWER_KEY"] = str(key)
    os.environ["COMPUTER_KEY"] = make_key()
    ROAMING.mkdir(parents=True, exist_ok=True)
    (ROAMING / "config.toml").write_text(f'[viewers]\nsession = "{viewer}"\n')


class Recorder:
    """Records from the microphone the whole time, as a program does."""

    def __init__(self):
        self.parts = []
        self.process = subprocess.Popen(
            ["ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin"]
            + ["-f", "dshow", "-audio_buffer_size", "20", "-i", f"audio={MICROPHONE}"]
            + ["-f", "s16le", "-ac", "1", "-ar", str(RATE), "-flush_packets", "1", "-"],
            stdout=subprocess.PIPE,
        )
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()
        until("programs should record from VB-CABLE", lambda: len(self.parts), bool)

    def read(self):
        while part := self.process.stdout.read1():
            self.parts.append((time.time(), part))

    def end(self):
        self.process.kill()
        self.reader.join(LIMIT)
        return Recording.from_pipe(self.parts)


def heard(what, recorder, turns):
    """Says how programs heard the viewer, after a moment in which they must hear no more."""
    time.sleep(2)
    recording = recorder.end()
    reads = [read for read, _ in recorder.parts]
    rate = (recording.ends[-1] - recording.ends[0]) / (reads[-1] - reads[0])
    lag = max(read - end for read, end in zip(reads, recording.times))
    print(f"{what}: a second had {rate:.0f} samples, largest timing correction {lag * 1000:.0f} ms", flush=True)
    try:
        lines = check(recording, turns)
    except Wrong as wrong:
        raise SystemExit(f"FAILED: {what}: {wrong}")
    for line in lines:
        print(f"ok: {what}: {line}", flush=True)


def speak(viewer, seconds=6.5):
    """Turns the microphone on for a while, and returns when that was."""
    began = time.time()
    viewer.ask("on", "^on$")
    time.sleep(seconds)
    return began


def powershell(command):
    module = f"Import-Module '{PROGRAMS / 'AudioDeviceCmdlets' / 'AudioDeviceCmdlets.dll'}'; "
    done = subprocess.run(
        ["powershell", "-NoProfile", "-Command", module + command], capture_output=True, text=True, timeout=LIMIT
    )
    return done.stdout + done.stderr


def play_to(name):
    """Makes the output with this name the default, as in the settings, and returns whether it is."""
    chosen = "Get-AudioDevice -List | Where-Object { $_.Type -eq 'Playback' -and $_.Name -like '" + name + "' }"
    powershell(f"{chosen} | Select-Object -First 1 | Set-AudioDevice -DefaultOnly")
    powershell(f"{chosen} | Select-Object -First 1 | Set-AudioDevice -CommunicationOnly")
    now = powershell("(Get-AudioDevice -Playback).Name; (Get-AudioDevice -PlaybackCommunication).Name")
    return [name.strip("*") in line for line in now.splitlines()] == [True, True]


# The service also records the default speakers as soon as the viewer connects.
voicemeeter = PROGRAMS / "voicemeeter"
subprocess.run([voicemeeter / "voicemeetersetup.exe", "-install"], cwd=voicemeeter, timeout=LIMIT)
until("something should stand in for the speakers", lambda: play_to("*Voicemeeter*"), bool)

introduce()
service = Program(SERVICE, "--serve", ADDRESS)
service.says("waiting for a viewer at")
viewer = Program(EXAMPLE, ADDRESS)
viewer.says("^ready$")
viewer.ask("on", "^refused: .*vb-cable.com")
print("ok: the viewer hears what is missing", flush=True)

cable = PROGRAMS / "cable"
subprocess.run([cable / "VBCABLE_Setup_x64.exe", "-i", "-h"], cwd=cable, timeout=LIMIT)
devices = ["ffmpeg", "-hide_banner", "-f", "dshow", "-list_devices", "true", "-i", "dummy"]
until(
    "VB-CABLE should be there without a restart of Windows",
    lambda: subprocess.run(devices, capture_output=True, text=True).stderr,
    lambda listed: MICROPHONE in listed,
)
# What Windows knows of its outputs, for the day on which the service finds the wrong one.
outputs = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render"
subprocess.run(["reg", "query", outputs, "/s"])

until("the cable should be an output", lambda: play_to("*VB-Audio Virtual Cable*"), bool)
viewer.ask("on", "^refused: .*choose the speakers")
print("ok: the service leaves the cable alone while the computer plays into it", flush=True)

until("something should stand in for the speakers", lambda: play_to("*Voicemeeter*"), bool)

# A program that records the whole time, from before the first word until after the last.
recorder = Recorder()
time.sleep(2)
turns = []
for _ in range(2):
    began = speak(viewer)
    turns.append((began, time.time()))
    viewer.ask("off", "^off$")
    time.sleep(2)
began = speak(viewer)
turns.append((began, time.time()))
viewer.process.kill()
heard("programs hear the viewer, until it is gone", recorder, turns)

viewer = Program(EXAMPLE, ADDRESS)
viewer.says("^ready$")
recorder = Recorder()
began = speak(viewer)
# Only the end is known, as PowerShell takes its time to change the output.
until("the cable should be an output", lambda: play_to("*VB-Audio Virtual Cable*"), bool)
viewer.says("^ended: .*choose the speakers")
lost = time.time()
until("something should stand in for the speakers", lambda: play_to("*Voicemeeter*"), bool)
sounds = [sound for sound in recorder.end().sounds if sound.kind != SILENCE]
if not sounds or sounds[-1].end > lost:
    raise SystemExit(f"FAILED: programs heard the viewer in a cable that is the output, until {lost}: {sounds}")
print("ok: programs hear nothing in a cable that becomes the output", flush=True)

recorder = Recorder()
time.sleep(1)
began = speak(viewer)
turns = [(began, time.time())]
service.process.kill()
heard("programs hear the viewer, until the service is killed", recorder, turns)
print("PASSED")
