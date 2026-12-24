#!/usr/bin/env python3
"""Checks a picture of the screen, pixel by pixel.

check_screen.py PICTURE COLUMNS ROWS

PICTURE is what `screendump` of QEMU writes, after `rootfs/testdata/screen.txt` was shown at the
top of an empty screen. The letters come from the files in `kernel/fonts/`.
"""

import pathlib
import sys

FONTS = pathlib.Path(__file__).resolve().parent.parent / "kernel" / "fonts"
FRONT, BACK = 0xC8C8C8, 0x000000

# The lines of screen.txt, as pieces with their colors, and what is drawn into the letters.
LINES = [
    [("┌──┬──┐ ╔══╗ ┏━━┓ ╭──╮ ░▒▓█▄▀ ⠋⠙⠹⠸ ✓×●○◆ →←↑↓ …€", FRONT, BACK, "")],
    [("│áé│ñç│ ║¿¡║ ┃Ωα┃ │Яя│", FRONT, BACK, "")],
    [("red", 0xCD3131, BACK, ""), (" ", FRONT, BACK, ""), ("blue", 0x3D62D2, BACK, ""),
     (" ", FRONT, BACK, ""), ("bright", 0x4BE068, BACK, "")],
    [("256", 0xFF8700, 0x303030, ""), ("true", 0x0A141E, 0xF0C8A0, "")],
    [("bold", 0xFFFFFF, BACK, ""), ("reversed", BACK, FRONT, ""),
     ("under", FRONT, BACK, "under"), ("crossed", FRONT, BACK, "crossed")],
    [("□ □ wide", FRONT, BACK, "")],
    [("(q)", FRONT, BACK, ""), ("┌─┐", FRONT, BACK, "")],
]


class Font:
    def __init__(self, path):
        data = path.read_bytes()
        self.width, self.height = data[4], data[5]
        count = int.from_bytes(data[6:8], "little")
        size = (self.width + 7) // 8
        self.glyphs = {}
        for index in range(count):
            number = int.from_bytes(data[8 + index * 2 :][:2], "little")
            start = 8 + count * 2 + index * size * self.height
            self.glyphs[chr(number)] = [
                int.from_bytes(data[start + row * size :][:size], "big") >> (size * 8 - self.width)
                for row in range(self.height)
            ]


def read_picture(path):
    head, data = path.read_bytes().split(b"\n255\n", 1)
    kind, width, height = head.split()
    if kind != b"P6":
        sys.exit(f"{path}: not a picture of the kind P6")
    return int(width), int(height), data


def main():
    width, height, data = read_picture(pathlib.Path(sys.argv[1]))
    columns, rows = int(sys.argv[2]), int(sys.argv[3])
    fonts = map(Font, FONTS.glob("*.font"))
    fitting = [it for it in fonts if (width // it.width, height // it.height) == (columns, rows)]
    if not fitting:
        sys.exit(f"no font gives {columns}x{rows} characters on {width}x{height} pixels")
    font = fitting[0]
    left, top = width % font.width // 2, height % font.height // 2
    thickness = font.height // 16
    checked = 0
    for row, pieces in enumerate(LINES):
        # Nothing may be behind the end of a line.
        used = sum(len(piece[0]) for piece in pieces)
        rest = (" " * (columns - used), FRONT, BACK, "")
        cells = [(it, *piece[1:]) for piece in [*pieces, rest] for it in piece[0]]
        for column, (character, front, back, line) in enumerate(cells):
            for y, bits in enumerate(font.glyphs[character]):
                below = font.height - 1 - y
                if line == "under" and thickness <= below < 2 * thickness:
                    bits = (1 << font.width) - 1
                if line == "crossed" and 0 <= y - font.height // 2 < thickness:
                    bits = (1 << font.width) - 1
                start = ((top + row * font.height + y) * width + left + column * font.width) * 3
                expected = b"".join(
                    (front if bits >> (font.width - 1 - x) & 1 else back).to_bytes(3, "big")
                    for x in range(font.width)
                )
                if data[start : start + font.width * 3] != expected:
                    sys.exit(f"row {row}, column {column}: {character!r} looks wrong")
            checked += 1
    print(f"check_screen: {checked} characters of {font.width}x{font.height} are right")


if __name__ == "__main__":
    main()
