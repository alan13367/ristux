#!/usr/bin/env python3
"""Damages a volume with ext2 in a file, as `damage` in quick_fixture.sh needs it: the root directory has a
wrong number of links, some blocks in use are marked as free, and the superblock says that the system has
noticed something.

usage: damage_volume.py IMAGE
"""

import struct
import sys

START, STATE, DAMAGED = 1024, 58, 2

with open(sys.argv[1], "r+b") as image:

    def number(place, form):
        image.seek(place)
        return struct.unpack(form, image.read(struct.calcsize(form)))[0]

    def put(place, data):
        image.seek(place)
        image.write(data)

    assert number(START + 56, "<H") == 0xEF53, "no volume with ext2"
    block = 1024 << number(START + 24, "<I")
    descriptors = (number(START + 20, "<I") + 1) * block
    bitmap, _, inodes = (number(descriptors + at, "<I") * block for at in (0, 4, 8))
    put(inodes + number(START + 88, "<H") + 26, struct.pack("<H", 99))
    put(bitmap + 40, bytes(4))
    put(START + STATE, struct.pack("<H", number(START + STATE, "<H") | DAMAGED))
