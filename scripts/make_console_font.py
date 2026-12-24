#!/usr/bin/env python3
"""Turns fonts of the format BDF into the files in `kernel/fonts/`.

make_console_font.py DIRECTORY OUTPUT

DIRECTORY has the source of Spleen (https://github.com/fcambus/spleen). The result has the
letters `RFNT`, the width and the height of a character, the number of characters in two bytes,
their numbers in Unicode in two bytes each, in order, and then their pixels. Each row starts at a
byte, with the leftmost pixel in the highest bit.
"""

import pathlib
import sys

SIZES = ("8x16", "12x24", "16x32", "32x64")


def convert(path):
    lines = iter(path.read_text().splitlines())
    glyphs = {}
    for line in lines:
        words = line.split()
        if not words:
            continue
        if words[0] == "FONTBOUNDINGBOX":
            width, height = int(words[1]), int(words[2])
        elif words[0] == "ENCODING":
            number = int(words[1])
        elif words[0] == "BBX" and [int(it) for it in words[1:3]] != [width, height]:
            sys.exit(f"{path}: {number:#x} has another size")
        elif words[0] == "BITMAP":
            rows = [bytes.fromhex(next(lines)) for _ in range(height)]
            glyphs[number] = b"".join(rows)
    numbers = sorted(glyphs)
    if len(glyphs[numbers[0]]) != (width + 7) // 8 * height or numbers[-1] > 0xFFFF:
        sys.exit(f"{path}: this is not expected")
    head = b"RFNT" + bytes([width, height]) + len(numbers).to_bytes(2, "little")
    index = b"".join(number.to_bytes(2, "little") for number in numbers)
    return head + index + b"".join(glyphs[number] for number in numbers)


def main():
    source, output = map(pathlib.Path, sys.argv[1:])
    for size in SIZES:
        data = convert(source / f"spleen-{size}.bdf")
        (output / f"spleen-{size}.font").write_bytes(data)
        print(f"{size}: {len(data)} bytes")
    (output / "LICENSE").write_bytes((source / "LICENSE").read_bytes())


if __name__ == "__main__":
    main()
