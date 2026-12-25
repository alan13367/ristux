#!/usr/bin/env python3
"""Checks what `display_check show` puts on the screen.

check_picture.py BEFORE PICTURE OTHER AGAIN AFTER

All are pictures that `screendump` of QEMU writes: an empty terminal, the picture of the program,
another console in front of it, the picture again, and the terminal after the program was killed.
"""

import pathlib
import sys


def read(name):
    data = pathlib.Path(name).read_bytes()
    kind, size, most, pixels = data.split(b"\n", 3)
    width, height = map(int, size.split())
    if kind != b"P6" or most != b"255" or len(pixels) != width * height * 3:
        sys.exit(f"check_picture: {name} is no picture")
    return width, height, pixels


def expected(width, height):
    def color(x, y):
        if x in (0, width - 1) or y in (0, height - 1):
            return b"\xff\xff\xff"
        if y // 50 == 1 and 1 <= x // 50 <= 3:
            return [b"\xff\0\0", b"\0\xff\0", b"\0\0\xff"][x // 50 - 1]
        return b"\x20\x40\x60"

    return b"".join(color(x, y) for y in range(height) for x in range(width))


before, picture, other, again, after = map(read, sys.argv[1:])
failures = []
if picture[2] != expected(*picture[:2]):
    failures.append("the picture is wrong")
if other[2] in (picture[2], before[2]):
    failures.append("the other console does not show")
if again != picture:
    failures.append("the picture is not the same after another console")
if after != before:
    failures.append("the terminal is not the same after the program")
if failures:
    sys.exit("check_picture: " + ", ".join(failures))
print("check_picture: the pictures are correct")
