#!/usr/bin/env python3
"""Checks how large pictures of the screen are.

Usage: check_sizes.py WIDTHxHEIGHT FILE [WIDTHxHEIGHT FILE]...
"""

import sys


def main():
    words = sys.argv[1:]
    if not words or len(words) % 2:
        sys.exit(__doc__)
    for wanted, path in zip(words[::2], words[1::2]):
        with open(path, "rb") as file:
            _, width, height = file.read(64).split()[:3]
        size = f"{int(width)}x{int(height)}"
        if size != wanted:
            sys.exit(f"{path}: the screen has {size} and not {wanted}")
    print("The screen had the right sizes.")


main()
