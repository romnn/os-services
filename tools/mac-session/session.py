#!/usr/bin/env python3
"""Runs whole sessions of `--serve` on this Mac with the viewer's client, and
says of each thing that a viewer does whether it works:

    session.py SERVICE EXAMPLES MAC FOLDER

SERVICE is the program, EXAMPLES the folder with the built examples of the
viewer's client, and MAC the program from mac.swift. FOLDER gets the results,
the logs, the recordings and the pictures.

It uses the screen, the keyboard, the mouse and the clipboard, and locks the
Mac at the end. So it is for a Mac that nobody uses, like GitHub's.

Each check waits for a fact and never for a time, with a limit that is far more
than it needs. What this Mac cannot do is not tested, and the line says why.
"""

import ipaddress
import json
import os
import re
import signal
import string
import subprocess
import sys
import tempfile
import threading
import time
import wave
from contextlib import contextmanager
from pathlib import Path

SERVICE, EXAMPLES, MAC, FOLDER = (Path(argument).resolve() for argument in sys.argv[1:])
ADDRESS = "127.0.0.1:8080"
# The service has a home folder of its own, and leaves the user's settings alone.
HOMES = Path(tempfile.mkdtemp())
HOME = HOMES / "service"
LIMIT = 120
# What macOS calls the reason that the display stays on for a viewer.
ACTIVITY = "IP-KVM OS Services shows the screen"
PRIVATE = [ipaddress.ip_network(network) for network in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")]

# USB usages of the keys on an American keyboard.
CONTROL, SHIFT, OPTION, COMMAND = 224, 225, 226, 227
KEYS = dict(zip(string.ascii_lowercase + "1234567890", range(4, 40), strict=True)) | {" ": 44}


class Failed(Exception):
    pass


class NotTested(Exception):
    pass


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
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        with open(FOLDER / f"{self.name}.log", "a", buffering=1) as log:
            for line in self.process.stdout:
                log.write(line)
                self.lines.append(line.rstrip("\n"))

    def says(self, pattern, since=0):
        """Waits for a line with this pattern, from number `since` on."""
        until(
            f"{self.name} should say {pattern!r}",
            lambda: self.lines[since:],
            lambda lines: any(re.search(pattern, line) for line in lines),
        )

    def tell(self, line):
        self.process.stdin.write(line + "\n")

    def end(self):
        self.process.terminate()
        self.process.wait(LIMIT)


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
    colors = {f"{here['size']} red", f"{here['size']} blue"}
    until(f"the window should be {colors} in turn", lambda: set(record("screen")), lambda seen: seen >= colors)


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


def hear_the_mac():
    if "Default Output Device: Yes" not in run("system_profiler", "SPAudioDataType"):
        raise NotTested("this Mac has no sound device")
    tone = FOLDER / "tone.wav"
    with wave.open(str(tone), "wb") as file:
        file.setparams((1, 2, 8000, 0, "NONE", ""))
        # 500 Hz for longer than the limit.
        file.writeframes((b"\0\x10" * 8 + b"\0\xf0" * 8) * 500 * 2 * LIMIT)

    def packets():
        heard = re.search(r"audio: Opus, (\d+) packets", run(EXAMPLES / "probe", ADDRESS, "5"))
        return int(heard[1]) if heard else 0

    player = Program("afplay", "afplay", tone)
    try:
        until("a tone should be hundreds of packets, and silence is ten at most", packets, lambda count: count > 50)
    finally:
        player.end()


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
    try:
        run(MAC, "lock")
    except Failed as failure:
        raise NotTested(failure) from failure
    until(
        "the lock screen should be over the window",
        lambda: record("locked")[-1:],
        lambda last: last == [f"{here['size']} neither"],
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
    "it moves the pointer": move_the_pointer,
    "it clicks and types a text": type_a_text,
    "it draws the pointer itself": draw_the_pointer,
    "it uses Command and Option and Control": hold_modifiers,
    "it gets the clipboard": get_the_clipboard,
    "it sets the clipboard": set_the_clipboard,
    "it opens a shell and drops a file": open_a_shell_and_drop_a_file,
    "it hears the Mac": hear_the_mac,
    "the display stays on for it and only for it": let_the_display_sleep,
    "it stays while the Mac has no display": stay_without_a_display,
    "it wakes the display": wake_the_display,
    "it sees the lock screen": see_the_lock_screen,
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


def introduce():
    """Lets the service and the viewer's client know each other's key."""
    viewer = HOMES / "viewer"
    # The key file of a viewer is like the one of the service.
    os.environ["VIEWER_KEY"] = str(viewer / "Library/Application Support/ipkvm-os-services/key")
    key = make_key(viewer)
    os.environ["COMPUTER_KEY"] = make_key(HOME)
    settings = HOME / ".config/ipkvm-os-services/config.toml"
    settings.parent.mkdir(parents=True)
    settings.write_text(f'allow-terminal = true\n\n[viewers]\nsession = "{key}"\n')


def start_service():
    program = Program("service", "/usr/bin/env", f"HOME={HOME}", SERVICE, "--serve", ADDRESS)
    program.says("waiting for a viewer at")
    return program


def check(name, test, rights):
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
        return f"NOT TESTED  {name}: {' '.join(str(reason).split())}"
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
service = start_service()
window = Program("window", MAC, "window")
results = []
for checks, rights in ((NETWORK_CHECKS, {}), (CHECKS, here)):
    for name, test in checks.items():
        results.append(check(name, test, rights))
        print(results[-1], flush=True)
# The failures first, then what was not tested.
(FOLDER / "results.txt").write_text("\n".join(sorted(results, key=lambda line: line[0])) + "\n")
window.end()
service.end()
# A Mac on which nothing could be tested is no success either.
passed, failed = (any(line.startswith(word) for line in results) for word in ("PASS", "FAIL"))
sys.exit(failed or not passed)
