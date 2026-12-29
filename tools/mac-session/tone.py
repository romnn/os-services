"""A continuous 1 kHz tone and the check of what the viewer decoded."""

import wave
from array import array

LEVEL = 8_000


def write(path, seconds):
    """Writes one cycle per eight samples, at 8 kHz."""
    cycle = array("h", [0, 5_657, LEVEL, 5_657, 0, -5_657, -LEVEL, -5_657])
    with wave.open(str(path), "wb") as file:
        file.setparams((1, 2, 8_000, 0, "NONE", ""))
        file.writeframes((cycle * (1_000 * seconds)).tobytes())


def continuous(recording):
    """Checks the frequency and level in each tenth of a second of 48 kHz mono sound.

    Allow one buffer at either end for packets in flight when the viewer starts
    and stops the recording. Require at least three seconds of uninterrupted tone.
    """
    samples = array("h", recording)
    block = 4_800
    if len(samples) < 32 * block:
        return False
    for start in range(block, len(samples) - 2 * block + 1, block):
        part = samples[start : start + block]
        waves = sum(one < 0 <= other for one, other in zip(part, part[1:]))
        if abs(waves - 100) > 5 or abs(max(map(abs, part)) - LEVEL) > LEVEL / 4:
            return False
    return True
