#!/usr/bin/env python3
"""Checks what QEMU recorded from a sound card with `-audiodev wav`.

check_tone.py FILE PITCH SECONDS [--other PITCH] [--right PITCH] [--runs]

The file must have a tone of this pitch for about this long, on both sides, without gaps and
jumps. `--other` is a second tone that is there at the same time, and `--right` the tone of the
right side, if it has another one. With `--runs` there may be silence between parts, and the length
is that of all parts together.
"""

import argparse
import array
import cmath
import math
import sys


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("file")
    parser.add_argument("pitch", type=float)
    parser.add_argument("seconds", type=float)
    parser.add_argument("--other", type=float)
    parser.add_argument("--right", type=float)
    parser.add_argument("--runs", action="store_true")
    options = parser.parse_args()

    with open(options.file, "rb") as file:
        data = file.read()
    # QEMU writes the lengths only when it ends by itself, but the rest is always the same.
    channels = int.from_bytes(data[22:24], "little")
    rate = int.from_bytes(data[24:28], "little")
    if data[:4] != b"RIFF" or channels != 2:
        sys.exit("this is not a file of QEMU")
    body = data[44:]
    samples = array.array("h", body[: len(body) // 4 * 4])
    if sys.byteorder == "big":
        samples.byteswap()
    problems = []
    pitches = [options.pitch, options.right or options.pitch]
    for side, pitch in enumerate(pitches):
        name = ("left", "right")[side]
        parts = [samples[side::2]]
        if options.runs:
            parts = split(parts[0], rate)
            total = sum(map(len, parts)) / rate
            print(f"{name}: {len(parts)} parts, {total:.2f} s")
            if abs(total - options.seconds) > 0.3:
                problems.append(f"{name}: all parts last {total:.2f} s, not {options.seconds:.2f} s")
        for part in parts:
            problems += check(part, rate, pitch, options, name)
    for problem in problems:
        print(problem)
    sys.exit(1 if problems else 0)


def split(samples, rate):
    """The parts between which there is silence for some milliseconds. QEMU does not record longer breaks."""
    # A wave is never that quiet for so long.
    parts, first, last = [], None, None
    for index, value in enumerate(samples):
        if abs(value) <= 300:
            continue
        if last is not None and index - last > rate // 200:
            parts.append(samples[first : last + 1])
            first = None
        first, last = index if first is None else first, index
    if first is not None:
        parts.append(samples[first : last + 1])
    return parts


def check(samples, rate, pitch, options, name):
    # Windows with a whole number of waves of each tone, so that they do not disturb each other.
    size = rate // 50
    loud = [index for index, value in enumerate(samples) if abs(value) > 300]
    if not loud:
        return [f"{name}: there is no sound"]
    first, last = loud[0], loud[-1]
    seconds = (last - first) / rate
    problems = []
    if not options.runs and abs(seconds - options.seconds) > (0.15 if options.other else 0.05):
        problems.append(f"{name}: it lasts {seconds:.2f} s, not {options.seconds:.2f} s")

    def strength(start, wanted):
        step = cmath.exp(-2j * math.pi * wanted / rate)
        turn = cmath.exp(-2j * math.pi * wanted * start / rate)
        total = 0
        for value in samples[start : start + size]:
            total += value * turn
            turn *= step
        return total * 2 / size

    # Without the ends, where the tone begins and stops in a window.
    # Two tones do not start and stop at quite the same time.
    margin = size * 10 if options.other else size
    starts = list(range(first + margin, last - margin - size, size))
    for wanted in filter(None, (pitch, options.other)):
        found = [strength(start, wanted) for start in starts]
        usual = sorted(map(abs, found))[len(found) // 2]
        if usual < 300:
            problems.append(f"{name}: there is no tone of {wanted:g} Hz")
            continue
        for start, value, before in zip(starts[1:], found[1:], found, strict=False):
            at = (start - first) / rate
            if abs(abs(value) - usual) > usual * 0.05:
                problems.append(f"{name}: {wanted:g} Hz has a gap after {at:.2f} s")
                break
            # The phase only moves if something is missing or comes twice.
            if abs(cmath.phase(value / before)) > 0.05:
                problems.append(f"{name}: {wanted:g} Hz jumps after {at:.2f} s")
                break
        else:
            print(f"{name}: {wanted:g} Hz for {seconds:.2f} s, strength {usual:.0f}")
    if not options.other:
        # What is left without the tone.
        noise = 0
        count = 0
        for start in starts[:: max(1, len(starts) // 20)]:
            value = strength(start, pitch)
            for index in range(start, start + size):
                wave = value * cmath.exp(2j * math.pi * pitch * index / rate)
                noise += (samples[index] - wave.real) ** 2
                count += 1
        noise = math.sqrt(noise / max(count, 1)) * math.sqrt(2)
        usual = abs(strength(starts[len(starts) // 2], pitch))
        if usual and noise > usual * 0.02:
            problems.append(f"{name}: noise of {noise / usual:.1%}")
    return problems


if __name__ == "__main__":
    main()
