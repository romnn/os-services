"""Finds out from a recording of a microphone how programs hear the example `microphone` of the
viewer's client. Its tone says by its pitch which second it is, by the clock of the computer: 1000 Hz in
one that ends with 0, 1200 Hz in one that ends with 1, and so on up to 2800 Hz."""

from array import array
from bisect import bisect_right
from dataclasses import dataclass
from itertools import accumulate, groupby
from statistics import median

RATE = 48_000
# What one look takes in, and how far the next one is, in samples.
LOOK = RATE // 50
STEP = RATE // 200
SILENCE, NOISE = "silence", "noise"
# Where one tone becomes the next, there is noise for about one look, in seconds.
SHORT = 0.06
# The most that programs may be late, and how much that may change, in seconds.
MOST_LATE = 0.3
MOST_CHANGE = 0.1
# How much longer the voice may last after the measured delay, in seconds.
TAIL = 0.1
# The most of the voice that may be missing.
MOST_MISSING = 0.05


class Wrong(Exception):
    """What programs hear is not what the viewer said."""


@dataclass
class Sound:
    """What was heard without a change: silence, noise, or the tone of the seconds with this last digit."""

    kind: str | int
    begin: float
    end: float
    steps: int


class Recording:
    """Each part has the time of its last sample in seconds since 1970 and the samples,
    16 bits on one channel."""

    def __init__(self, parts):
        self.samples = array("h", b"".join(samples for _, samples in parts))
        self.times = [end for end, _ in parts]
        self.ends = list(accumulate(len(samples) // 2 for _, samples in parts))
        self.sounds = self.listen()

    @classmethod
    def from_pipe(cls, parts):
        """A read tells us only the latest time its samples could have been recorded.
        When the reader falls behind, several parts arrive at once.
        Each must have ended by the start of the next, but can have ended earlier."""
        recorded = []
        end = float("inf")
        for read, samples in reversed(parts):
            end = min(read, end)
            recorded.append((end, samples))
            end -= len(samples) / (2 * RATE)
        recording = cls(recorded[::-1])
        # Between two silences, four overlapping 20 ms looks can contain at most
        # a 5 ms click, shorter than one 10 ms block from the viewer.
        sounds = recording.sounds
        for before, sound, after in zip(sounds, sounds[1:], sounds[2:]):
            if before.kind == after.kind == SILENCE and sound.kind == NOISE and sound.steps * STEP <= LOOK:
                sound.kind = SILENCE
        return recording

    def time(self, sample):
        """Use the time of this part because the clock of a virtual device can drift."""
        part = min(bisect_right(self.ends, sample), len(self.ends) - 1)
        return self.times[part] - (self.ends[part] - sample) / RATE

    def listen(self):
        def count(marks):
            return list(accumulate(marks, initial=0))

        waves = count(a < 0 <= b for a, b in zip(self.samples, self.samples[1:]))
        # The last bits can be noise of a conversion, which nobody hears.
        heard = count(abs(sample) >= 8 for sample in self.samples)
        loud = count(abs(sample) > 1_000 for sample in self.samples)

        def kind(at):
            if heard[at + LOOK] == heard[at]:
                return SILENCE
            pitch = (waves[at + LOOK] - waves[at]) * RATE // LOOK
            digit = (pitch - 900) // 200
            is_tone = 0 <= digit <= 9 and abs(pitch - 1_000 - 200 * digit) <= 50
            return digit if is_tone and loud[at + LOOK] - loud[at] > 0.8 * LOOK else NOISE

        sounds = []
        # Each look identifies just the middle step. Its neighbours cover the rest.
        middle = (LOOK - STEP) // 2
        for what, looks in groupby(range(0, len(self.samples) - LOOK, STEP), kind):
            looks = list(looks)
            begin = self.time(looks[0] + middle)
            end = self.time(looks[-1] + middle + STEP)
            sounds.append(Sound(what, begin, end, len(looks)))
        return sounds


def second_of(tone):
    """The last second that has this tone, as of when it began."""
    second = int(tone.begin)
    return second - (second - tone.kind) % 10


def check(recording, turns):
    """Raises unless programs heard the viewer while it had its microphone on, soon and whole, and silence
    otherwise. `turns` has the times at which it turned it on and off. Returns a line for each turn."""
    if not recording.sounds or recording.sounds[-1].end <= turns[-1][1] + MOST_LATE + TAIL:
        raise Wrong("the recording ended before the final silence check")
    sounds = [sound for sound in recording.sounds if sound.kind != SILENCE]
    ends = [on for on, _ in turns[1:]] + [float("inf")]
    if early := [sound for sound in sounds if sound.begin < turns[0][0]]:
        raise Wrong(f"something was there before the viewer turned its microphone on: {early}")
    return [
        check_turn([sound for sound in sounds if on <= sound.begin < end], on, off)
        for (on, off), end in zip(turns, ends)
    ]


def check_turn(sounds, on, off):
    tones = [sound for sound in sounds if sound.kind != NOISE and sound.end - sound.begin > SHORT]
    # A look across a change can hear both pitches. Time the change halfway between the two.
    late = [
        round(1000 * ((before.end + tone.begin) / 2 - second_of(tone)))
        for before, tone in zip(tones, tones[1:])
        if tone.kind == (before.kind + 1) % 10 and tone.begin - before.end <= SHORT
    ]
    if len(late) < max(3, off - on - 3):
        raise Wrong(f"of {off - on:.0f} s, programs heard only {tones}")
    if second_of(tones[0]) + 1 < on:
        raise Wrong(f"at first, programs heard what the viewer said {on - second_of(tones[0]):.1f} s before")
    if max(late) > 1000 * MOST_LATE or max(late) - min(late) > 1000 * MOST_CHANGE:
        raise Wrong(f"programs heard the viewer {late} ms late")
    # Count each pitch only in its own second of the turn, including partial first and last seconds.
    delay = median(late) / 1000
    whole = 0
    for sound in sounds:
        if sound.kind == NOISE:
            continue
        second = second_of(sound)
        begin = max(on, second, sound.begin - delay)
        end = min(off, second + 1, sound.end - delay)
        # A gap between arrivals adds time but no samples.
        whole += min(sound.steps * STEP / RATE, max(0, end - begin))
    if whole < (1 - MOST_MISSING) * (off - on):
        raise Wrong(f"programs heard only {whole:.1f} s of {off - on:.1f} s: {sounds}")
    after = round(1000 * (sounds[-1].end - off))
    if after > max(late) + 1000 * TAIL:
        raise Wrong(
            f"programs heard the viewer for {after} ms after the end, and {late} ms late before. "
            f"The last sounds were {sounds[-3:]}"
        )
    return f"{late} ms late, and for {after} ms after the end"
