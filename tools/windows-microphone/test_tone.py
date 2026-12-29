"""The same pause in reading the pipe, with and without speech after the viewer turned it off."""

import sys
import unittest
from array import array
from math import sin, tau
from pathlib import Path

sys.path.append(str(Path(__file__).resolve().parents[1]))
from tone import RATE, Recording, Wrong, check


def record(extra, late=b""):
    # Each part has 20 ms of the pitch of its second, delayed by 160 ms in the cable.
    size = RATE // 50
    tones = [
        array("h", (round(16_000 * sin(tau * pitch * i / RATE)) for i in range(size))).tobytes()
        for pitch in range(1_000, 3_000, 200)
    ]
    parts = []
    for ms in range(0, 9_000, 20):
        said = ms - 160
        samples = tones[said // 1000] if 1_000 <= said < 7_500 + extra else bytes(2 * size)
        if ms == 8_600:
            samples = late + samples[len(late):]
        end = (ms + 20) / 1000
        read = 8.37 if 7.5 < end < 8.37 else end
        parts.append((read, samples))
    return Recording.from_pipe(parts)


class Cutoff(unittest.TestCase):
    def test_silence_queued_behind_the_last_word(self):
        check(record(0), [(1, 7.5)])

    def test_speech_queued_behind_the_last_word(self):
        with self.assertRaisesRegex(Wrong, "after the end"):
            check(record(180), [(1, 7.5)])

    def test_an_isolated_click_is_not_a_late_word(self):
        check(record(0, array("h", [16_000]).tobytes()), [(1, 7.5)])

    def test_even_one_late_block_fails(self):
        block = array("h", (round(16_000 * sin(tau * 2_400 * i / RATE)) for i in range(RATE // 100)))
        with self.assertRaisesRegex(Wrong, "after the end"):
            check(record(0, block.tobytes()), [(1, 7.5)])

    def test_a_gap_in_the_recording_stays_a_gap(self):
        part = bytes(2 * RATE // 50)
        recording = Recording.from_pipe([(1.02, part), (1.52, part)])
        self.assertAlmostEqual(recording.time(0), 1)
        self.assertAlmostEqual(recording.time(RATE // 50), 1.5)


if __name__ == "__main__":
    unittest.main()
