#!/usr/bin/env python3
"""Says in one line where the first voice of a session went:

    trial.py FOLDER

FOLDER is the one of session.py. Every time is in milliseconds after the viewer learned that the microphone is
on, which is from when on it speaks."""

import base64
import json
import re
import sys
from pathlib import Path
from statistics import median

sys.path.append(str(Path(__file__).resolve().parents[2]))
from tools import tone

# How much of the voice this looks at, in seconds.
SPAN = 1.5
# A packet has 10 ms of it.
PACKET = 10


def notes(file):
    """What the first voice noted, each with its time. The program prints them as the microphone goes off."""
    lines = re.findall(r"^trial (\d+\.\d+) (\S+) ?(.*)$", file.read_text(), re.MULTILINE)
    return [(float(at), what, [int(number) for number in numbers.split()]) for at, what, numbers in lines]


def first_voice(notes, start):
    """Up to where the next voice starts."""
    again = [index for index, (_, what, _) in enumerate(notes) if what == start][1:2]
    return notes[: again[0]] if again else notes


def main(folder):
    since = float(re.search(r"^on (\d+\.\d+)$", (folder / "speaker.log").read_text(), re.MULTILINE)[1])
    viewer = first_voice(notes(folder / "speaker.log"), "asks")
    service = first_voice(notes(folder / "service.log"), "asked")

    def after(at):
        return 1000 * (at - since)

    def first(notes, what):
        return next((f"{after(at):+.0f}" for at, name, _ in notes if name == what), "never")

    def all_of(notes, what):
        """Those at the beginning of the voice, with their times after its start."""
        return [(after(at), *numbers) for at, name, numbers in notes if name == what and at < since + SPAN]

    handed, dropped = all_of(viewer, "handed"), all_of(viewer, "dropped")
    arrived, rejected = all_of(service, "arrived"), all_of(service, "rejected")
    played = all_of(service, "played")
    built = all_of(service, "built")

    def longest(events):
        """The longest time without one of these, and when that began."""
        pauses = [(later[0] - before[0], before[0]) for before, later in zip(events, events[1:])]
        pause, at = max(pauses, default=(0, 0))
        return f"{pause:.0f} at {at:+.0f}"

    # At, blocks, packets, blocks read past, packets thrown away, and microseconds until ready and done.
    decoded = next((play for play in played if play[2]), None)
    slowest = max(played, key=lambda play: play[6], default=None)
    loud = next((play[0] for play in played if play[8] > 1_000), None)
    pauses = [(later[0] - before[0], later[7] - before[7]) for before, later in zip(played, played[1:])]
    pause = max(pauses, default=(0, 0))

    recording = min(folder.glob("microphone-*.json"), key=lambda file: file.name)
    parts = [(end, base64.b64decode(samples)) for end, samples in json.loads(recording.read_text())["parts"]]
    recording = tone.Recording(parts)
    tones = [s for s in recording.sounds if isinstance(s.kind, int) and s.end - s.begin > tone.SHORT and s.begin > since]
    # As in tone.py, and only within the first voice.
    late = [
        (one.end + other.begin) / 2 - tone.second_of(other)
        for one, other in zip(tones, tones[1:])
        if other.kind == (one.kind + 1) % 10 and other.begin - one.end <= tone.SHORT and other.begin < since + 6
    ]
    heard = after(tones[0].begin) if tones else float("nan")
    delay = 1000 * median(late) if late else float("nan")

    print(
        f"TRIAL lost {heard - delay:.0f} ms (heard {heard:+.0f}, delay {delay:.0f})"
        f" | viewer: asks {first(viewer, 'asks')}, speaks {first(viewer, 'speaks')}, made {first(viewer, 'made')},"
        f" handed {first(viewer, 'handed')}, longest pause {longest(handed)},"
        f" slowest {max((one[2] for one in handed), default=0) / 1000:.0f}, dropped {len(dropped) * PACKET}"
        f" | service: asked {first(service, 'asked')}, answered {first(service, 'answered')}, told {first(service, 'told')},"
        f" first packet {first(service, 'arrived')}, {len(arrived) + len(rejected)} of {len(handed)} packets,"
        f" longest pause {longest(arrived)}, rejected {len(rejected) * PACKET}"
        f" | decoder: built in {built[0][1] / 1000 if built else float('nan'):.1f} at {built[0][0] if built else float('nan'):+.0f},"
        f" first decode took {(decoded[6] if decoded else float('nan')) / 1000:.1f} at {decoded[0] if decoded else float('nan'):+.0f},"
        f" slowest {(slowest[6] if slowest else float('nan')) / 1000:.1f} at {slowest[0] if slowest else float('nan'):+.0f},"
        f" longest pause {pause[0]:.0f} with {pause[1]} calls of macOS, skipped {sum(play[3] for play in played) * PACKET},"
        f" thrown away {max((play[4] for play in played), default=0) * PACKET},"
        f" first loud {loud if loud is not None else float('nan'):+.0f}"
    )


main(Path(sys.argv[1]))
