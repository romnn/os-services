#!/usr/bin/env python3
"""Runs whole sessions of `--serve` on this Mac with the viewer's client, and
says of each thing that a viewer does whether it works:

    session.py SERVICE EXAMPLES MAC FOLDER

SERVICE is the program, EXAMPLES the folder with the built examples of the
viewer's client, and MAC the program from mac.swift. FOLDER gets the results,
the logs, the recordings and the pictures.

It uses the screen, the keyboard, the mouse, the clipboard and the speakers, and
locks the Mac at the end. So it is for a Mac that nobody uses, like GitHub's.

Each check waits for a fact and never for a time, with a limit that is far more
than it needs. What this Mac cannot do is not tested, and the line says why.
"""

import base64
import functools
import ipaddress
import json
import os
import plistlib
import re
import shutil
import signal
import string
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from pathlib import Path

import tone

sys.path.append(str(Path(__file__).resolve().parents[2]))
from tools import tone as microphone_tone

SERVICE, EXAMPLES, MAC, FOLDER = (Path(argument).resolve() for argument in sys.argv[1:])
ADDRESS = "127.0.0.1:8080"
# The service has a home folder of its own, and leaves the user's settings alone.
HOMES = Path(tempfile.mkdtemp())
HOME = HOMES / "service"
LIMIT = 120
# What macOS calls the reason that the display stays on for a viewer.
ACTIVITY = "IP-KVM OS Services shows the screen"
# The microphone of the service, and the driver that has it.
MICROPHONE = "com.jetkvm.os-services.microphone"
DEFAULT_INPUT = Path("/Library/Audio/jetkvm-desktop.input")
DRIVER = Path("/Library/Audio/Plug-Ins/HAL/jetkvm-desktop.driver")
PRIVATE = [ipaddress.ip_network(network) for network in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")]

# USB usages of the keys on an American keyboard.
CONTROL, SHIFT, OPTION, COMMAND = 224, 225, 226, 227
KEYS = dict(zip(string.ascii_lowercase + "1234567890", range(4, 40), strict=True)) | {" ": 44}


class Failed(Exception):
    pass


class NotTested(Exception):
    pass


class NotMeasured(Failed):
    """This Mac stood still for a moment, so what was measured says nothing of the service."""


def until(what, look, right, limit=LIMIT):
    """Looks until it is right, and returns what it saw then."""
    deadline = time.monotonic() + limit
    while not right(seen := look()):
        if time.monotonic() > deadline:
            raise Failed(f"{what}, but after {limit:.0f} s it is {str(seen)[-300:]}")
        time.sleep(0.1)
    return seen


def run(*command, text=""):
    """Runs a program to its end, and returns what it says."""
    done = subprocess.run(command, input=text, capture_output=True, text=True, timeout=LIMIT)
    with open(FOLDER / "commands.log", "a") as log:
        print("$", *command, f"\n{done.stdout}{done.stderr}", file=log)
    if done.returncode != 0:
        raise Failed(f"{Path(command[0]).name} fails: {(done.stdout + done.stderr)[-300:]}")
    return done.stdout


class Program:
    """A program that runs beside the checks, and the lines that it says."""

    def __init__(self, name, *command):
        self.name, self.lines = name, []
        self.process = subprocess.Popen(
            command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, bufsize=1
        )
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        with open(FOLDER / f"{self.name}.log", "a", buffering=1) as log:
            for line in self.process.stdout:
                log.write(line)
                self.lines.append(line.rstrip("\n"))

    def says(self, pattern, since=0):
        """Waits for a line with this pattern, from number `since` on, and returns what matched."""

        def look():
            if self.process.poll() is not None:
                self.reader.join(LIMIT)
                raise Failed(f"{self.name} ended: {self.lines[-5:]}")
            return self.lines[since:]

        lines = until(
            f"{self.name} should say {pattern!r}",
            look,
            lambda lines: any(re.search(pattern, line) for line in lines),
        )
        return next(filter(None, (re.search(pattern, line) for line in lines)))

    def tell(self, line):
        self.process.stdin.write(line + "\n")

    def command(self, line, answer):
        since = len(self.lines)
        self.tell(line)
        return self.says(answer, since)

    def wait(self):
        try:
            return self.process.wait(LIMIT)
        finally:
            if self.process.poll() is None:
                self.process.kill()
                self.process.wait(LIMIT)
            self.reader.join(LIMIT)

    def end(self):
        self.process.terminate()
        self.wait()

    def crash(self):
        self.process.kill()
        if self.wait() != -signal.SIGKILL:
            raise Failed(f"{self.name} ended before it could be killed")


@contextmanager
def controls():
    """A viewer that uses the keyboard and the mouse."""
    viewer = Program("input", EXAMPLES / "input", ADDRESS)
    try:
        viewer.says("^ready$")
        yield viewer
    finally:
        # It leaves once it has nothing more to read.
        viewer.process.stdin.close()
        viewer.process.wait(LIMIT)


def pictures(name, place):
    """Returns the size of each picture in a recording, and its color at a place of the window."""
    said = run(MAC, "pictures", FOLDER / f"{name}.h265", str(place), FOLDER / f"{name}.png")
    return re.findall(r"^\d+x\d+ \w+$", said, re.MULTILINE)


def record(name, place=0.4):
    """Records what a viewer sees. The pointer clicks in the middle, away from the usual place."""
    run(EXAMPLES / "probe", ADDRESS, "5", FOLDER / f"{name}.h265")
    return pictures(name, place)


def see_the_screen():
    """In its own size, and encoded in hardware."""
    colors = {f"{here['size']} red", f"{here['size']} blue"}
    until(f"the window should be {colors} in turn", lambda: set(record("screen")), lambda seen: seen >= colors)
    service.says(rf"^direct: capturing \S+ at {here['size']} with \w+_videotoolbox$")


def see_the_screen_with_less_bandwidth():
    try:
        restart_service(low_bandwidth_video=True)
        see_the_screen()
    finally:
        restart_service(low_bandwidth_video=False)


def point(viewer, x, y):
    viewer.tell(f"move {x} {y}")
    until(
        f"the pointer should be at {x} {y}",
        lambda: [float(number) for number in run(MAC, "pointer").split()],
        # Half a point of rounding, on a screen of 768 lines.
        lambda at: abs(at[0] - x) < 0.001 and abs(at[1] - y) < 0.001,
    )


def move_the_pointer():
    with controls() as viewer:
        point(viewer, 0.1, 0.2)
        point(viewer, 0.9, 0.8)


def click(viewer):
    """Clicks into the window, which has the keyboard from then on."""
    point(viewer, 0.5, 0.5)
    since = len(window.lines)
    viewer.tell("click")
    window.says("^clicked$", since)
    until(
        "the window should be focused",
        lambda: [line for line in window.lines if line.endswith("focused")][-1:],
        lambda last: last == ["focused"],
    )


def draw_the_pointer():
    """A viewer that draws the pointer gets the shape that another program gave it, and pictures without
    it, also while nothing else changes on the screen."""
    if not (EXAMPLES / "pointer").exists():
        raise NotTested("this viewer's client does not draw the pointer")
    window.tell("own pointer")
    try:
        with controls() as viewer:
            point(viewer, 0.1, 0.1)
            # Its hot spot is in the middle of the screen from then on.
            click(viewer)
        until("a viewer should see the pointer", lambda: record("with-pointer", 0.5)[-1:], is_own_pointer)
        window.tell("still")
        shape = FOLDER / "pointer-shape.png"
        viewer = Program("pointer", EXAMPLES / "pointer", ADDRESS, FOLDER / "pointer.h265", shape)
        try:
            leave_the_pointer_out(viewer, shape)
        finally:
            viewer.process.stdin.close()
            viewer.process.wait(LIMIT)
    finally:
        for line in ("blink", "arrow"):
            window.tell(line)


def is_own_pointer(last):
    """The upper half of the pointer is green, and its hot spot is there."""
    return last == [f"{here['size']} green"]


def is_window(last):
    return last in ([f"{here['size']} red"], [f"{here['size']} blue"])


def leave_the_pointer_out(viewer, shape):
    def last():
        # The viewer makes the file once it runs.
        return pictures("pointer", 0.5)[-1:] if (FOLDER / "pointer.h265").exists() else []

    until("the pointer should be in the picture at first", last, is_own_pointer)
    viewer.tell("draw")
    x, y, width, height = (int(points * here["scale"]) for points in (5, 7, 40, 30))
    viewer.says(f"^shape {x} {y}$")
    # Green and opaque over white and opaque.
    if (seen := run(MAC, "shape", shape).strip()) != f"{width}x{height} 0101 1111":
        raise Failed(f"the pointer of the window should come as it is, not as {seen}")
    until("the pointer should leave the picture", last, is_window)

    since = len(viewer.lines)
    window.tell("hide the pointer")
    viewer.says("^hidden$", since)
    since = len(viewer.lines)
    window.tell("show the pointer")
    viewer.says(f"^shape {x} {y}$", since)

    viewer.tell("leave")
    until("the pointer should be back in the picture", last, is_own_pointer)


def type_a_text():
    with controls() as viewer:
        click(viewer)
        # One key after the other, as a person does.
        for character in "Typed by the Viewer 1234567890":
            since = len(window.lines)
            shift = f"{SHIFT} " if character.isupper() else ""
            viewer.tell(f"press {shift}{KEYS[character.lower()]}")
            window.says(rf"^key \[{'shift' if shift else ''}\] {character}$", since)


def hold_modifiers():
    with controls() as viewer:
        click(viewer)
        for name, usage, key, types in (
            ("command", COMMAND, "k", "k"),
            ("option", OPTION, "8", "•"),
            ("control", CONTROL, "k", ""),
        ):
            since = len(window.lines)
            viewer.tell(f"press {usage} {KEYS[key]}")
            window.says(rf"^key \[{name}\] {types}", since)
            window.says(r"^holds \[\]$", since)


def get_the_clipboard():
    text = f"From the Mac: Grüße ✓ {time.time_ns()}"
    run("pbcopy", text=text)
    answer = run(EXAMPLES / "rpc", ADDRESS, "guestClipboardGet")
    if f'"text": "{text}"' not in answer:
        raise Failed(f"the viewer should get {text!r}, but gets {answer}")


def set_the_clipboard():
    text = f"From the viewer: Grüße ✓ {time.time_ns()}"
    run(EXAMPLES / "rpc", ADDRESS, "guestClipboardSet", json.dumps({"text": text}))
    until(f"the clipboard should be {text!r}", lambda: run("pbpaste"), lambda pasted: pasted == text)


def open_a_shell_and_drop_a_file():
    said = run(EXAMPLES / "guest", ADDRESS)
    dropped = re.search(r'^file drop: ok -> Some\("(.*)"\)', said, re.MULTILINE)
    if "terminal answered: true" not in said or not dropped:
        raise Failed(f"the shell should answer and the file be there, but {said}")
    # The example writes this line so many times.
    if Path(dropped[1]).read_bytes() != b"dropped by jetkvm-desktop-rs\n" * 300_000:
        raise Failed(f"{dropped[1]} is not the file that was sent")


@contextmanager
def playing():
    """Plays for as long as a check takes."""
    if "Default Output Device: Yes" not in run("system_profiler", "SPAudioDataType"):
        raise NotTested("this Mac has no sound device")
    sound = FOLDER / "tone.wav"
    tone.write(sound, 5 * LIMIT)
    # macOS leaves out of the sound what a capture's own family of processes plays, which a child
    # of this program would belong to.
    job, domain = FOLDER / "tone.plist", f"gui/{os.getuid()}"
    label = "com.jetkvm.os-services.test-tone"
    arguments = ["/usr/bin/afplay", str(sound)]
    job.write_bytes(plistlib.dumps({"Label": label, "ProgramArguments": arguments, "RunAtLoad": True}))
    run("launchctl", "bootstrap", domain, job)
    try:
        yield
    finally:
        run("launchctl", "bootout", f"{domain}/{label}")


def receive_packets():
    """Also runs with an older client, which can count packets but cannot play them."""
    with playing():
        said = run(EXAMPLES / "probe", ADDRESS, "5")
        heard = re.search(r"audio: Opus, (\d+) packets, (\d+) after a gap", said)
        if not heard or int(heard[1]) < 300 or int(heard[2]) > 5:
            raise Failed(f"expected a steady stream of Opus packets: {said}")


@contextmanager
def listener():
    """A viewer that decodes the sound of the Mac."""
    viewer = Program("listener", EXAMPLES / "sound", ADDRESS)
    try:
        viewer.says("^ready$")
        yield viewer
        if viewer.process.returncode is None and service.process.poll() is None:
            viewer.process.stdin.close()
            if viewer.wait() != 0:
                raise Failed(f"the viewer failed: {viewer.lines[-5:]}")
    finally:
        if viewer.process.returncode is None:
            viewer.process.kill()
            viewer.wait()


def save(viewer):
    """Starts a fresh recording and returns the previous one."""
    file = FOLDER / "heard.raw"
    viewer.command(f"save {file}", "^began ")
    return file.read_bytes()


def hears(viewer):
    def listen():
        save(viewer)
        time.sleep(4)
        return tone.continuous(save(viewer))

    until("the viewer should hear the tone", listen, bool)


# An output that programs can record from, which says what the speakers would play.
SPEAKERS = "BlackHole 2ch"


def loudness():
    """Measures the loudest sample at the speakers over four seconds."""
    record = ["sox", "-t", "coreaudio", SPEAKERS, "-n", "trim", "0", "4", "stat"]
    done = subprocess.run(record, capture_output=True, text=True, timeout=LIMIT)
    found = re.search(r"Maximum amplitude:\s+([\d.]+)", done.stderr)
    if done.returncode or not found:
        raise NotTested(f"cannot record the output of this Mac: {done.stderr}")
    return float(found[1])


def speakers_play():
    until("the speakers should play", loudness, lambda loudest: loudest > 0.1)


def listen_together(viewer, silent):
    """Measure the same interval at both ends while the viewer is connected."""

    def listen():
        save(viewer)
        speakers = loudness()
        return speakers, tone.continuous(save(viewer))

    until(
        "the tone should reach only the viewer" if silent else "the tone should reach both",
        listen,
        lambda found: found[1] and (found[0] == 0 if silent else found[0] > 0.1),
    )


@contextmanager
def recorded_speakers():
    """Has the Mac play on the output that can be recorded, and returns the one before."""
    if SPEAKERS not in run("system_profiler", "SPAudioDataType"):
        raise NotTested(f"{SPEAKERS} is not installed")
    before = run("SwitchAudioSource", "-c", "-t", "output").strip()
    try:
        play_on(SPEAKERS)
        yield before
    finally:
        play_on(before)


def play_on(output):
    run("SwitchAudioSource", "-t", "output", "-s", output)
    until(
        f"the default output should be {output}",
        lambda: run("SwitchAudioSource", "-c", "-t", "output").strip(),
        lambda current: current == output,
    )


def restart_service(**settings):
    global service
    service.end()
    write_settings(**settings)
    service = start_service()


def move_the_sound():
    """The speakers are silent while a viewer is connected to the Mac."""
    global service
    with recorded_speakers() as others, playing():
        since = len(service.lines)
        with listener() as viewer:
            service.says("whose speakers are silent|the speakers play too", since)
            if any("does not let this program record the sound" in line for line in service.lines[since:]):
                listen_together(viewer, silent=False)
                raise NotTested("the speakers stayed on without permission to record system audio")
            listen_together(viewer, silent=True)
            if others != SPEAKERS:
                play_on(others)
                hears(viewer)
                play_on(SPEAKERS)
                listen_together(viewer, silent=True)
        speakers_play()

        # The viewer disappears without telling the Mac.
        with listener() as viewer:
            listen_together(viewer, silent=True)
            viewer.crash()
        speakers_play()

        # The speakers come back before any service runs again.
        with listener() as viewer:
            listen_together(viewer, silent=True)
            if viewer.process.poll() is not None:
                raise Failed("the viewer left before the service")
            service.crash()
            speakers_play()
        service = start_service()


def learn_the_numbers():
    """The refresh rate of the display, as far as macOS names one, and how busy the processor is."""
    rate = here["refresh rate"]
    rate = "None" if rate == "0" else f"Some({rate}.0)"
    told = rf"^refresh rate: {re.escape(rate)}, load: Some\((0\.\d+|1\.0)\)$"
    viewer = Program("numbers", EXAMPLES / "watch", ADDRESS, FOLDER / "numbers.h265")
    try:
        viewer.says(told)
        # One answer at the start cannot pass for a continuing measurement.
        time.sleep(3)
        viewer.says(told, len(viewer.lines))
    finally:
        viewer.process.stdin.close()
        viewer.process.wait(LIMIT)


@contextmanager
def speaker():
    """A viewer with a microphone."""
    if not (EXAMPLES / "microphone").exists():
        raise NotTested("this viewer's client has no example that speaks")
    viewer = Program("speaker", EXAMPLES / "microphone", ADDRESS)
    try:
        viewer.says("^ready$")
        yield viewer
    finally:
        viewer.process.kill()
        viewer.wait()


@contextmanager
def program_that_records():
    """Record from the virtual microphone until finish collects the samples."""
    if not may_listen:
        raise NotTested("programs on this Mac may not use a microphone")
    recording = FOLDER / f"microphone-{time.time_ns()}.json"
    print(f"recording to {recording.name}", flush=True)
    recorder = Program("recorder", MAC, "listen", MICROPHONE, recording)

    def finish():
        recorder.process.stdin.close()
        if recorder.wait() != 0:
            raise Failed(f"the recording failed: {recorder.lines[-1:]}")
        data = json.loads(recording.read_text())
        parts = [(end, base64.b64decode(samples)) for end, samples in data["parts"]]
        return data["started"], parts

    try:
        recorder.says("^records$")
        yield finish
    finally:
        if recorder.process.poll() is None:
            recorder.process.stdin.close()
            recorder.wait()


def measured(listen):
    """Listens once more where this Mac stood still."""

    @functools.wraps(listen)
    def twice():
        try:
            listen()
        except NotMeasured as stall:
            print(f"once more, as {stall}", flush=True)
            listen()

    return twice


def heard(viewer, finish, turns):
    time.sleep(2)
    _, parts = finish()
    if late := [line for line in viewer.lines if line.startswith("late ")]:
        raise NotMeasured(f"the viewer spoke too late: {late}")
    parts, repeats = microphone_tone.without_repeats(parts)
    if repeats:
        print(f"macOS gave the recorder {repeats} samples a second time", flush=True)
    try:
        lines = microphone_tone.check(microphone_tone.Recording(parts), turns)
    except microphone_tone.Unusable as stall:
        raise NotMeasured(str(stall)) from stall
    except microphone_tone.Wrong as wrong:
        raise Failed(f"{wrong} (asked, on and off at {turns})") from wrong
    for line in lines:
        print(f"programs hear the viewer {line}", flush=True)


def speak(viewer):
    """Turns the microphone on for a while, and returns when the viewer asked for that and from when on it spoke."""
    asked = time.time()
    on = float(viewer.command("on", r"^on (\d+\.\d+)$")[1])
    print(f"the microphone was on after {1000 * (on - asked):.0f} ms", flush=True)
    time.sleep(6.5)
    return asked, on


def fall_silent(viewer):
    """Turns the microphone off, and returns up to when the viewer spoke."""
    return float(viewer.command("off", r"^off (\d+\.\d+)$")[1])


def vanish(viewer):
    """Has the viewer end without a word to the service, and returns up to when it spoke."""
    viewer.tell("vanish")
    viewer.wait()
    return float(viewer.lines[-1].removeprefix("off "))


def microphones():
    """How often the Mac shows a sound device with the name of the viewer."""
    return run("system_profiler", "SPAudioDataType").count(" jetkvm-desktop:")


def say(*command):
    """Shows in the log of the run what a program says, also when it fails."""
    done = subprocess.run(command, capture_output=True, text=True, timeout=LIMIT)
    print("$", *command, f"\n{done.stdout}{done.stderr}", flush=True)


def speak_to_programs():
    """The driver with its ad hoc signature, as a user installs it."""
    with speaker() as viewer:
        viewer.command("on", "^refused: .*--install-microphone")
    # What macOS protects here, and where the program and the driver come from.
    say("csrutil", "status")
    say("spctl", "--status")
    say("xattr", "-l", SERVICE)
    # This looks first whether macOS loads the driver by itself.
    before = None
    if SPEAKERS in run("system_profiler", "SPAudioDataType"):
        before = run("SwitchAudioSource", "-c", "-t", "input").strip()
        run("SwitchAudioSource", "-t", "input", "-s", SPEAKERS)
    try:
        print(run("sudo", "-n", SERVICE, "--install-microphone"), flush=True)
    finally:
        if before:
            run("SwitchAudioSource", "-t", "input", "-s", before)
    say("codesign", "--display", "--verbose=2", DRIVER)
    say("xattr", "-lr", DRIVER)
    # And not its output, which macOS shows to nobody.
    if (shown := microphones()) != 1:
        raise Failed(f"programs should find one device, not {shown}")
    hear_a_viewer_come_and_go()


@measured
def hear_the_room():
    """The second service passes BlackHole into a recording before the first gets a viewer."""
    with recorded_speakers():
        uid = DEFAULT_INPUT.read_text()
        home = HOMES / "room-service"
        settings = home / ".config/ipkvm-os-services/config.toml"
        settings.parent.mkdir(parents=True, exist_ok=True)
        settings.write_text(f"allow-sound = false\n[audio]\nmicrophone = {json.dumps(uid)}\n")
        restart_service(allow_sound=False, microphone="")

        def start_room():
            return Program("room-service", "/usr/bin/env", f"HOME={home}", SERVICE, "--serve", "127.0.0.1:8081")

        with playing():
            room = start_room()
            try:
                room.says("waiting for a viewer at")
                for allowed in (True, False):
                    restart_service(allow_sound=False, allow_microphone=allowed, microphone="")
                    with program_that_records() as finish:
                        time.sleep(4)
                        joining = time.time()
                        with speaker() as viewer:
                            joined = time.time()
                            if not allowed:
                                viewer.command("on", "^refused: it has no microphone: (Nothing|Off)$")
                            time.sleep(2)
                            leaving = time.time()
                            if allowed:
                                viewer.crash()
                            else:
                                service.crash()
                        time.sleep(4)
                        ended = time.time()
                        began, parts = finish()
                    measure_room(began, parts, joining, joined, leaving, ended)
                with program_that_records() as finish:
                    time.sleep(1)
                    room.crash()
                    room = start_room()
                    room.says("waiting for a viewer at")
                    restarted = time.time()
                    time.sleep(4)
                    ended = time.time()
                    _, parts = finish()
                hear_all_of_the_room(microphone_tone.Recording(parts, tone.LEVEL), restarted, ended)
            finally:
                room.end()
                restart_service(allow_sound=False)

        def running():
            return run(MAC, "running", uid).strip()

        until("the input should close", running, lambda state: state == "idle")
        with program_that_records():
            until("the input should reopen", running, lambda state: state == "running")
        until("the input should close", running, lambda state: state == "idle")


def hear_all_of_the_room(recording, since, until):
    """Raises unless programs hear the room soon after `since`, and from then on until `until`. Returns how soon."""
    if not recording.sounds or recording.sounds[-1].end < until - 0.1:
        raise NotMeasured("the recorder ended too early")
    if (unheard := recording.unheard()) > microphone_tone.MOST_UNHEARD:
        raise NotMeasured(f"the recorder missed {1000 * unheard:.0f} ms")
    heard = [(max(sound.begin, since), min(sound.end, until)) for sound in recording.sounds if sound.kind == 0]
    heard = [(begin, end) for begin, end in heard if begin < end]
    # Somebody who starts to record, or whose viewer leaves, does not notice a second.
    if not heard or heard[0][0] - since > 1:
        raise Failed("programs did not hear the room soon")
    # As much of it may be missing as of a viewer's voice.
    whole, length = until - heard[0][0], sum(end - begin for begin, end in heard)
    if length < (1 - microphone_tone.MOST_MISSING) * whole:
        raise Failed(f"programs heard only {length:.2f} s of {whole:.2f} s of the room")
    return heard[0][0] - since


def measure_room(began, parts, joining, joined, leaving, ended):
    recording = microphone_tone.Recording(parts, tone.LEVEL)
    start = hear_all_of_the_room(recording, began, joining)
    back = hear_all_of_the_room(recording, leaving, ended)
    quiet = next((sound for sound in recording.sounds if sound.kind == microphone_tone.SILENCE
                  and sound.begin >= joining - 0.1 and sound.end > joined + 1), None)
    if quiet is None:
        raise Failed("the room did not go quiet while the viewer was connected")
    print(f"room starts after {start * 1000:.0f} ms, stops {(quiet.begin - joined) * 1000:+.0f} ms from ready, returns after {back * 1000:.0f} ms", flush=True)
    if quiet.begin > joined + 0.025 or quiet.end < leaving - 0.02:
        raise Failed("the room did not make place for the viewer")


@measured
def hear_a_viewer_come_and_go():
    with speaker() as viewer, program_that_records() as finish:
        time.sleep(2)
        turns = []
        for _ in range(2):
            turns.append((*speak(viewer), fall_silent(viewer)))
            time.sleep(2)
        turns.append((*speak(viewer), vanish(viewer)))
        heard(viewer, finish, turns)


@measured
def hear_a_viewer():
    with speaker() as viewer, program_that_records() as finish:
        time.sleep(1)
        heard(viewer, finish, [(*speak(viewer), fall_silent(viewer))])


@measured
def kill_the_service():
    """What the viewer said is gone with the service."""
    global service
    with speaker() as viewer, program_that_records() as finish:
        time.sleep(1)
        turn = (*speak(viewer), time.time())
        service.crash()
        try:
            # It has said then whether it was late.
            viewer.wait()
            heard(viewer, finish, [turn])
        finally:
            service = start_service()


def install_again():
    run("sudo", "-n", SERVICE, "--install-microphone")
    if (shown := microphones()) != 1:
        raise Failed(f"programs should find one device, not {shown}")
    hear_a_viewer()


def load_with_a_certificate():
    """The same driver, signed with a certificate that Apple does not know."""
    if not (identity := os.environ.get("SIGNING_IDENTITY")):
        raise NotTested("this run has no certificate")
    signed = FOLDER / DRIVER.name
    shutil.copytree(DRIVER, signed)
    run("codesign", "--force", "--sign", identity, signed)
    run("sudo", "-n", "rm", "-r", DRIVER)
    run("sudo", "-n", "killall", "coreaudiod")
    until("the microphone should be gone", microphones, lambda shown: shown == 0)
    run("sudo", "-n", "cp", "-R", signed, DRIVER)
    run("sudo", "-n", "killall", "coreaudiod")
    until("macOS should load the driver", microphones, lambda shown: shown == 1)
    say("codesign", "--display", "--verbose=2", DRIVER)
    hear_a_viewer()


def uninstall_the_microphone():
    run("sudo", "-n", SERVICE, "--uninstall-microphone")
    if DRIVER.exists() or DEFAULT_INPUT.exists() or microphones() != 0:
        raise Failed("nothing of the microphone should be left")


def let_the_display_sleep():
    def reasons():
        return [line for line in run("pmset", "-g", "assertions").splitlines() if ACTIVITY in line]

    with controls():
        until("the display should stay on for a viewer", reasons, bool)
    for _ in range(10):
        run(EXAMPLES / "probe", ADDRESS, "1")
    until("the display should be free to sleep after ten viewers", reasons, lambda left: not left)


@contextmanager
def without_a_display():
    unplugged = Program("unplug", MAC, "unplug")
    try:
        said = until(
            "the displays should be gone, or the Mac say that it cannot do that",
            lambda: [line for line in unplugged.lines if re.match("unplugged$|unable: |mac: ", line)],
            bool,
        )
        if said[0].startswith("unable: "):
            raise NotTested(said[0])
        if said[0] != "unplugged":
            raise Failed(said[0])
        yield
    finally:
        unplugged.end()


def stay_without_a_display():
    """A viewer stays connected while the Mac has no display, for longer than a display has for its first
    picture. It reads why there is no picture, and then sees the next display."""
    recording = FOLDER / "watch.h265"
    viewer = Program("watch", EXAMPLES / "watch", ADDRESS, recording)
    try:
        viewer.says("^picture$")
        until("the viewer should get pictures", lambda: recording.stat().st_size, bool)
        with without_a_display():
            viewer.says("^no picture: no display is connected$")
            gone = time.monotonic()
            until("the display should be gone for long", lambda: time.monotonic() - gone, lambda past: past > 12)
            before, since = len(pictures("watch", 0.4)), len(viewer.lines)
            if viewer.process.poll() is not None:
                raise Failed(f"the viewer lost its connection: {viewer.lines[-3:]}")
        back = time.monotonic()
        until(
            "the viewer should get a new picture",
            lambda: "picture" in viewer.lines[since:] and pictures("watch", 0.4)[before:],
            lambda new: new and any(picture.startswith(here["size"]) for picture in new),
            limit=10,
        )
        print(f"the picture was back {time.monotonic() - back:.1f} s after the display", flush=True)
    finally:
        viewer.process.stdin.close()
        viewer.process.wait(LIMIT)


def is_asleep():
    return run(MAC, "asleep").strip() == "true"


def wake_the_display():
    """A viewer that comes while the display sleeps turns it on, and keeps it on."""
    run("pmset", "displaysleepnow")
    try:
        slept = time.monotonic() + LIMIT
        while not is_asleep():
            if time.monotonic() > slept:
                raise NotTested(f"the display of this Mac does not sleep within {LIMIT} s")
            time.sleep(0.1)
        with controls() as viewer:
            until("the display should be awake", is_asleep, lambda asleep: not asleep)
            until("the service should keep it on", lambda: run("pmset", "-g", "assertions"), lambda all: ACTIVITY in all)
            point(viewer, 0.7, 0.3)
    finally:
        run("caffeinate", "-u", "-t", "1")
        until("the display should be awake for the next check", is_asleep, lambda asleep: not asleep)


def see_the_lock_screen():
    # Previous checks such as `without_a_display` can leave macOS on another display or mode.
    size = json.loads(run(MAC, "facts"))["size"]
    try:
        run(MAC, "lock")
    except Failed as failure:
        raise NotTested(failure) from failure
    until(
        "the lock screen should be over the window",
        lambda: record("locked")[-1:],
        lambda last: last == [f"{size} neither"],
    )


def private_addresses():
    """The private addresses of the interfaces that lead to a router, as the Mac's own programs have
    them, and what those say."""
    routes = [line for line in run("netstat", "-rn", "-f", "inet").splitlines() if line.startswith("default ")]
    interfaces = {}
    for route in routes:
        # The flags have a G where a router is.
        _, _, flags, name = route.split()[:4]
        interfaces[name] = (run("ifconfig", name), "G" in flags)
    addresses = {
        address
        for shown, has_router in interfaces.values()
        if has_router and "POINTOPOINT" not in shown
        for address in re.findall(r"inet (\S+)", shown)
        if any(ipaddress.ip_address(address) in network for network in PRIVATE)
    }
    return addresses, "\n".join([*routes, *(shown for shown, _ in interfaces.values())])


@contextmanager
def network_without_a_router():
    """An interface like those of virtual machines, which macOS gives a default route that leads nowhere."""
    name, peer = "feth77", "feth78"
    made = []
    try:
        try:
            for each in (name, peer):
                run("sudo", "-n", "ifconfig", each, "create")
                made.append(each)
            for command in (
                f"ifconfig {name} peer {peer}",
                f"ifconfig {peer} up",
                f"ifconfig {name} inet 192.168.219.1/24 up",
                f"route -n add -inet default -interface {name} -ifscope {name}",
            ):
                run("sudo", "-n", *command.split())
        except Failed as failure:
            raise NotTested(f"this Mac makes no such interface: {failure}") from failure
        yield name
    finally:
        for each in reversed(made):
            subprocess.run(["sudo", "-n", "ifconfig", each, "destroy"], capture_output=True, timeout=LIMIT)


def leave_out_a_network_without_a_router():
    with network_without_a_router() as name:
        _, network = private_addresses()
        if not re.search(rf"^default .*{name}", network, re.MULTILINE):
            raise NotTested(f"this Mac keeps no default route for {name}: {network}")
        listen_in_the_local_network()


def listen_in_the_local_network():
    addresses, network = private_addresses()
    print(network, flush=True)
    if not addresses:
        raise NotTested(f"this Mac has no private address in a network with a router: {network}")
    home = HOMES / "local"
    settings = home / ".config/ipkvm-os-services/config.toml"
    settings.parent.mkdir(parents=True, exist_ok=True)
    settings.write_text("reachable-from-local-network = true\n")
    local = Program("local-service", "/usr/bin/env", f"HOME={home}", SERVICE, "--serve")
    try:
        local.says("waiting for a viewer at")

        def sockets():
            """The TCP and UDP sockets that the service has at its port."""
            shown = run("lsof", "-nP", "-a", "-p", str(local.process.pid), "-i", ":8080")
            return set(re.findall(r"(TCP|UDP) (\S+):8080", shown))

        wanted = {(kind, address) for kind in ("TCP", "UDP") for address in addresses}
        until(f"the service should listen at {addresses} alone, with {network}", sockets, lambda seen: seen == wanted)
        # Whoever comes from this Mac itself is no other computer.
        for address in addresses:
            subprocess.run(["curl", "--silent", f"http://{address}:8080/device/status"], timeout=LIMIT)
            local.says(f"refused a connection: {re.escape(address)} is not another computer")
    finally:
        local.end()
        print(*local.lines, sep="\n", flush=True)


def come_back_after_a_quit():
    """The service for viewers as launchd keeps it. After the user allowed it to record the screen, macOS
    quits it and opens the app."""
    agents = Path.home() / "Library/LaunchAgents"
    log = Path.home() / "Library/Logs/IP-KVM OS Services/direct.log"

    def said():
        return log.read_text() if log.exists() else ""

    def agent(field):
        label = f"gui/{os.getuid()}/com.jetkvm.os-services.direct"
        shown = subprocess.run(["launchctl", "print", label], capture_output=True, text=True, timeout=LIMIT).stdout
        found = re.search(rf"^\t{field} = (\d+)", shown, re.MULTILINE)
        return int(found[1]) if found else None

    before = len(said())
    try:
        run(SERVICE, "--install-service", "--serve")
        # From then on, it ends in order when it is asked to.
        until("the service should wait for a viewer", lambda: said()[before:], lambda new: "waiting for" in new)
        first = agent("pid")
        os.kill(first, signal.SIGTERM)
        second = until("launchd should run it again", lambda: agent("pid"), lambda now: now not in (None, first))
        # launchd always started it again after a failure, which would prove nothing.
        if (status := agent("last exit code")) != 0:
            raise Failed(f"the service should end with 0 as after a quit, but ends with {status}")

        app = Program("app", SERVICE)
        try:
            until(
                "the app should show its message",
                lambda: run(MAC, "windows", str(app.process.pid)).strip(),
                lambda count: count != "0",
            )
        finally:
            app.end()
        if (agents / "com.jetkvm.os-services.plist").exists():
            raise Failed("opening the app should install no service for a KVM")
        if (now := agent("pid")) != second:
            raise Failed(f"opening the app should leave the service alone, but {second} is {now} now")
    finally:
        run(SERVICE, "--uninstall-service", "--serve")
    if agent("last exit code") is not None or (agents / "com.jetkvm.os-services.direct.plist").exists():
        raise Failed("nothing of the service should be left once it is uninstalled")


# GitHub takes no comma in these names.
CHECKS = {
    "a viewer sees the screen": see_the_screen,
    "it sees the screen in low-bandwidth mode": see_the_screen_with_less_bandwidth,
    "it moves the pointer": move_the_pointer,
    "it clicks and types a text": type_a_text,
    "it draws the pointer itself": draw_the_pointer,
    "it uses Command and Option and Control": hold_modifiers,
    "it gets the clipboard": get_the_clipboard,
    "it sets the clipboard": set_the_clipboard,
    "it opens a shell and drops a file": open_a_shell_and_drop_a_file,
    "it receives sound packets from the Mac": receive_packets,
    "it learns the refresh rate and the load": learn_the_numbers,
    "the display stays on for it and only for it": let_the_display_sleep,
    "it stays while the Mac has no display": stay_without_a_display,
    "it wakes the display": wake_the_display,
    "the sound moves to it and back": move_the_sound,
    "it sees the lock screen": see_the_lock_screen,
}
VOICE_CHECKS = {
    "programs hear a viewer through the microphone": speak_to_programs,
    "the room returns as soon as the viewer leaves": hear_the_room,
    "what a viewer said is gone with the service": kill_the_service,
    "the microphone can be installed again": install_again,
    "it loads with a certificate too": load_with_a_certificate,
    "it can be removed": uninstall_the_microphone,
}
# These need no right of a program on this Mac.
NETWORK_CHECKS = {
    "the service listens in the local network": listen_in_the_local_network,
    "it leaves out a network without a router": leave_out_a_network_without_a_router,
    "the service comes back after a quit": come_back_after_a_quit,
}


def make_key(home):
    """Makes the key of whoever has this home folder, and returns its public half."""
    home.mkdir()
    return run("/usr/bin/env", f"HOME={home}", SERVICE, "--print-key").strip()


def write_settings(allow_sound=True, allow_microphone=True, microphone=None, low_bandwidth_video=False):
    settings = HOME / ".config/ipkvm-os-services/config.toml"
    settings.parent.mkdir(parents=True, exist_ok=True)
    settings.write_text(
        "allow-terminal = true\n"
        f"allow-sound = {str(allow_sound).lower()}\n"
        f"allow-microphone = {str(allow_microphone).lower()}\n"
        f"low-bandwidth-video = {str(low_bandwidth_video).lower()}\n\n"
        f'[viewers]\nsession = "{VIEWER}"\n'
        + (f"[audio]\nmicrophone = {json.dumps(microphone)}\n" if microphone is not None else "")
    )


def introduce():
    """Lets the service and the viewer's client know each other's key."""
    global VIEWER
    viewer = HOMES / "viewer"
    # The key file of a viewer is like the one of the service.
    os.environ["VIEWER_KEY"] = str(viewer / "Library/Application Support/ipkvm-os-services/key")
    VIEWER = make_key(viewer)
    os.environ["COMPUTER_KEY"] = make_key(HOME)
    write_settings(allow_sound=False)


def start_service():
    program = Program("service", "/usr/bin/env", f"HOME={HOME}", SERVICE, "--serve", ADDRESS)
    program.says("waiting for a viewer at")
    return program


def check(name, test, rights, required=False):
    """Runs a test that needs these rights, and returns the line that says how it went."""
    global service
    try:
        if service.process.poll() is not None:
            service = start_service()
        for right, granted in rights.items():
            if not granted:
                raise NotTested(f"programs on this Mac may not {right}")
        test()
        if service.process.poll() is not None:
            raise Failed(f"the service ended: {service.lines[-5:]}")
    except NotTested as reason:
        outcome = "FAIL" if required else "NOT TESTED"
        return f"{outcome:12}{name}: {' '.join(str(reason).split())}"
    except Exception as failure:
        # What the Mac itself shows then.
        subprocess.run(["screencapture", "-x", FOLDER / f"failed-{test.__name__}.png"], timeout=LIMIT)
        why = " ".join(str(failure).split())
        # GitHub shows this at the top of the run.
        print(f"::error title={name}::{why}")
        return f"FAIL        {name}: {why}"
    return f"PASS        {name}"


FOLDER.mkdir(parents=True, exist_ok=True)
introduce()
here = json.loads(run(MAC, "facts"))
may_listen = here.pop("use a microphone")
service = start_service()
window = Program("window", MAC, "window")
results = []
for checks, rights in ((VOICE_CHECKS, {}), (NETWORK_CHECKS, {}), (CHECKS, here)):
    if checks is NETWORK_CHECKS:
        restart_service()
    for name, test in checks.items():
        results.append(check(name, test, rights, required=checks is VOICE_CHECKS))
        print(results[-1], flush=True)
# The failures first, then what was not tested.
(FOLDER / "results.txt").write_text("\n".join(sorted(results, key=lambda line: line[0])) + "\n")
window.end()
service.end()
# A Mac on which nothing could be tested is no success either.
passed, failed = (any(line.startswith(word) for line in results) for word in ("PASS", "FAIL"))
sys.exit(failed or not passed)
