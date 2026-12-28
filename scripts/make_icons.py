#!/usr/bin/env python3
"""Makes the icons of the desktop from those of Lucide.

Usage: make_icons.py ICONS_DIRECTORY OUTPUT

ICONS_DIRECTORY is `icons` in the package `lucide-static` (version 1.96.0) of npm, whose license is
`programs/drawing/icons/LICENSE`. The output is `programs/drawing/src/icons.rs`, which is in the
repository. Every shape becomes lines and curves, so that drawing them needs no more than that.
"""

import math
import pathlib
import re
import sys
import xml.etree.ElementTree as xml

NAMES = """
activity app-window archive arrow-down arrow-left arrow-right arrow-up arrow-up-from-line battery
bell bluetooth bot calculator calendar case-sensitive chart-pie check chevron-down chevron-left
chevron-right chevron-up circle-check circle-x clipboard-paste clock command copy cpu download
ellipsis ellipsis-vertical ethernet-port external-link eye eye-off file file-code file-text film
folder folder-open folder-plus globe hard-drive history house image info keyboard languages
layout-grid list lock log-out maximize memory-stick menu mic minimize minus monitor moon mouse music
package palette panel-bottom pause pencil play plus power redo-2 refresh-cw rotate-cw save scissors
search server settings shield skip-back skip-forward sparkles square-terminal star sticky-note sun
terminal timer trash-2 triangle-alert undo-2 usb user users volume volume-1 volume-2 volume-x wifi
wifi-off x
""".split()


def arc(x, y, rx, ry, turn, is_large, is_forward, to_x, to_y):
    """The curves for a part of an ellipse, by the notes on implementation in the SVG standard."""
    if (x, y) == (to_x, to_y):
        return
    if rx == 0 or ry == 0:
        yield "L", [to_x, to_y]
        return
    rx, ry, turn = abs(rx), abs(ry), math.radians(turn)
    cos, sin = math.cos(turn), math.sin(turn)
    dx, dy = (x - to_x) / 2, (y - to_y) / 2
    a, b = cos * dx + sin * dy, cos * dy - sin * dx
    grow = (a / rx) ** 2 + (b / ry) ** 2
    if grow > 1:
        rx, ry = rx * math.sqrt(grow), ry * math.sqrt(grow)
    below = (rx * b) ** 2 + (ry * a) ** 2
    root = math.sqrt(max(0, (rx * ry) ** 2 / below - 1))
    root = -root if is_large == is_forward else root
    ca, cb = root * rx * b / ry, -root * ry * a / rx
    cx, cy = cos * ca - sin * cb + (x + to_x) / 2, sin * ca + cos * cb + (y + to_y) / 2
    start = math.atan2((b - cb) / ry, (a - ca) / rx)
    sweep = math.atan2((-b - cb) / ry, (-a - ca) / rx) - start
    if is_forward and sweep < 0:
        sweep += 2 * math.pi
    if not is_forward and sweep > 0:
        sweep -= 2 * math.pi
    count = math.ceil(abs(sweep) / (math.pi / 2) - 1e-9)
    step = sweep / count
    bend = 4 / 3 * math.tan(step / 4)

    def at(u, v):
        return [cx + cos * rx * u - sin * ry * v, cy + sin * rx * u + cos * ry * v]

    for number in range(count):
        one, two = start + number * step, start + (number + 1) * step
        yield "C", (
            at(math.cos(one) - bend * math.sin(one), math.sin(one) + bend * math.cos(one))
            + at(math.cos(two) + bend * math.sin(two), math.sin(two) - bend * math.cos(two))
            + at(math.cos(two), math.sin(two))
        )


def numbers(text, kind):
    """The numbers of a command. The two flags of an arc may stand without a space."""
    found, rest = [], text
    while rest := rest.lstrip(" ,\n\t"):
        is_flag = kind in "aA" and len(found) % 7 in (3, 4)
        match = re.match(r"[01]" if is_flag else r"[-+]?(\d+\.?\d*|\.\d+)(e[-+]?\d+)?", rest)
        found.append(float(match.group(0)))
        rest = rest[match.end() :]
    return found


COUNTS = {"m": 2, "l": 2, "h": 1, "v": 1, "c": 6, "s": 4, "q": 4, "t": 2, "a": 7, "z": 0}


def path(text):
    x = y = start_x = start_y = 0
    bend = None
    for kind, rest in re.findall(r"([a-zA-Z])([^a-zA-Z]*)", text):
        values, lower = numbers(rest, kind), kind.lower()
        if lower == "z":
            yield "Z", []
            x, y, bend = start_x, start_y, None
            continue
        size = COUNTS[lower]
        for number in range(0, len(values), size):
            v = values[number : number + size]
            if kind.islower():
                if lower == "h":
                    v[0] += x
                elif lower == "v":
                    v[0] += y
                elif lower == "a":
                    v[5], v[6] = v[5] + x, v[6] + y
                else:
                    v = [value + (y if index % 2 else x) for index, value in enumerate(v)]
            next_bend = None
            if lower == "m" and number == 0:
                yield "M", v
                start_x, start_y = v
            elif lower in "ml":
                yield "L", v
            elif lower == "h":
                v = [v[0], y]
                yield "L", v
            elif lower == "v":
                v = [x, v[0]]
                yield "L", v
            elif lower in "cs":
                if lower == "s":
                    first = [2 * x - bend[0], 2 * y - bend[1]] if bend else [x, y]
                    v = first + v
                yield "C", v
                next_bend = v[2:4]
            elif lower in "qt":
                sys.exit("make_icons: no chosen icon had this kind of curve")
            elif lower == "a":
                yield from arc(x, y, *v)
            x, y, bend = *v[-2:], next_bend


def shapes(element):
    get = lambda name, usual=0.0: float(element.get(name, usual))
    match element.tag.split("}")[1]:
        case "path":
            yield from path(element.get("d"))
        case "line":
            yield "M", [get("x1"), get("y1")]
            yield "L", [get("x2"), get("y2")]
        case "polyline":
            yield from path("M" + element.get("points"))
        case "circle" | "ellipse":
            rx, ry = get("rx", element.get("r")), get("ry", element.get("r"))
            left, right, y = get("cx") - rx, get("cx") + rx, get("cy")
            yield "M", [left, y]
            yield from arc(left, y, rx, ry, 0, 0, 1, right, y)
            yield from arc(right, y, rx, ry, 0, 0, 1, left, y)
            yield "Z", []
        case "rect":
            x, y, w, h = get("x"), get("y"), get("width"), get("height")
            r = get("rx", element.get("ry", 0))
            yield from path(
                f"M{x + r} {y}h{w - 2 * r}a{r} {r} 0 0 1 {r} {r}v{h - 2 * r}a{r} {r} 0 0 1 {-r} {r}"
                f"h{2 * r - w}a{r} {r} 0 0 1 {-r} {-r}v{2 * r - h}a{r} {r} 0 0 1 {r} {-r}z"
            )
        case other:
            sys.exit(f"make_icons: what is `{other}`?")


def main():
    directory, output = map(pathlib.Path, sys.argv[1:])
    out = [
        "// Made by scripts/make_icons.py from the icons of Lucide. Do not edit this file.",
        "// Their license is in `programs/drawing/icons/LICENSE`.",
        "",
        "/// The names, and lines and curves in a square of 24. They are drawn with a pen of 2.",
        f"pub const ICONS: [(&str, &str); {len(NAMES)}] = [",
    ]
    for name in sorted(NAMES):
        text = ""
        for element in xml.parse(directory / f"{name}.svg").getroot():
            for kind, values in shapes(element):
                parts = [f"{value:.2f}".rstrip("0").rstrip(".") for value in values]
                text += kind + " ".join("0" if part == "-0" else part for part in parts)
        out += ["    (", f'        "{name}",', f'        "{text}",', "    ),"]
    output.write_text("\n".join(out + ["];", ""]))


main()
