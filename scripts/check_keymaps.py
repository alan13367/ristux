#!/usr/bin/env python3
"""Compares the descriptions of keyboard layouts for windows with the tables of the kernel.

Usage: check_keymaps.py DIRECTORY LAYOUTS

It needs a Linux system with libxkbcommon, which most programs with windows use. DIRECTORY has the
descriptions, which `KEYMAPS=DIRECTORY cargo test` writes for `programs/desktop`, and LAYOUTS is
`keyboard/src/layouts.rs`.
"""

import ctypes
import pathlib
import re
import sys

lib = ctypes.CDLL("libxkbcommon.so.0")
P = ctypes.c_void_p
for name in ("xkb_context_new", "xkb_keymap_new_from_string", "xkb_state_new"): getattr(lib, name).restype = P
lib.xkb_context_new.argtypes = [ctypes.c_int]
lib.xkb_keymap_new_from_string.argtypes = [P, ctypes.c_char_p, ctypes.c_int, ctypes.c_int]
lib.xkb_state_new.argtypes = [P]
lib.xkb_state_update_mask.argtypes = [P] + [ctypes.c_uint32] * 6
lib.xkb_state_key_get_one_sym.argtypes = [P, ctypes.c_uint32]
lib.xkb_keysym_to_utf32.argtypes = [ctypes.c_uint32]
lib.xkb_keysym_get_name.argtypes = [ctypes.c_uint32, ctypes.c_char_p, ctypes.c_size_t]
lib.xkb_keymap_mod_get_index.argtypes = [P, ctypes.c_char_p]
context = lib.xkb_context_new(0)
DEAD = dict(zip("\u0300\u0301\u0302\u0303\u0304\u0306\u0307\u0308\u030a\u030b\u030c\u0327\u0328",
  "grave acute circumflex tilde macron breve abovedot diaeresis abovering doubleacute caron cedilla ogonek".split()))
source = open(sys.argv[2]).read()
keys = [int(x, 16) for x in re.findall(r"0x[0-9a-f]+", source.split("KEYS", 1)[1].split("];", 1)[0].split("=", 1)[1])]
def text(s): return re.sub(r"\\u\{([0-9a-f]+)\}|\\(.)", lambda m: chr(int(m[1], 16)) if m[1] else m[2], s)
tables = {}
for part in source.split("    Table {")[1:]:
    name = re.search(r'name: "([^"]+)"', part)[1]
    tables[name] = [text(m) for m in re.findall(r'^            "((?:[^"\\]|\\.)*)",$', part, re.M)][:4]
# `Layout::key` in keyboard/src/lib.rs changes some keys of the Spanish layouts.
EXTRA = ((8, 3, "\\"), (0x1A, 3, "{"), (0x1B, 3, "}"), (0x27, 2, "~"), (0x31, 2, "~"))
for name in ("es", "es-mac"):
    levels = [list(level.ljust(len(keys))) for level in tables[name]]
    for scancode, level, character in EXTRA:
        levels[level][keys.index(scancode)] = character
    if name == "es-mac":
        a, b = keys.index(0x29), keys.index(0x56)
        for level in levels:
            level[a], level[b] = level[b], level[a]
    tables[name] = ["".join(level) for level in levels]


def name_of(sym):
    buffer = ctypes.create_string_buffer(64); lib.xkb_keysym_get_name(sym, buffer, 64); return buffer.value.decode()
wrong = count = 0
for name, levels in tables.items():
    keymap = lib.xkb_keymap_new_from_string(context, (pathlib.Path(sys.argv[1]) / name).read_bytes(), 1, 0)
    if not keymap: print(name, "does not compile"); wrong += 1; continue
    state = lib.xkb_state_new(keymap)
    mods = [lib.xkb_keymap_mod_get_index(keymap, m) for m in (b"Shift", b"Lock", b"Control", b"Mod1", b"Mod2", b"Mod4", b"Mod5")]
    if mods != [0, 1, 2, 3, 4, 6, 7]: print(name, "modifiers", mods); wrong += 1
    for level, mask in enumerate((0, 1, 128, 129)):
        lib.xkb_state_update_mask(state, mask, 0, 16, 0, 0, 0)
        for key, character in zip(keys, levels[level].ljust(len(keys))):
            sym = lib.xkb_state_key_get_one_sym(state, (89 if key == 0x73 else key) + 8)
            found = name_of(sym); count += 1
            ok = found == "dead_" + DEAD[character] if character in DEAD else (sym == 0 if character == " " else lib.xkb_keysym_to_utf32(sym) == ord(character))
            if not ok: print(name, hex(key), level, repr(character), found); wrong += 1
    # Caps Lock, and the keypad
    lib.xkb_state_update_mask(state, 0, 0, 2, 0, 0, 0)
    for key, character in zip(keys, levels[0]):
        if character.isalpha() and len(character.upper()) == 1 and character not in "ºª":
            sym = lib.xkb_state_key_get_one_sym(state, key + 8 if key != 0x73 else 97); count += 1
            if chr(lib.xkb_keysym_to_utf32(sym)) != character.upper(): print(name, "caps", character, name_of(sym)); wrong += 1
    for locked, expected in ((0, "KP_Home"), (16, "KP_7")):
        lib.xkb_state_update_mask(state, 0, 0, locked, 0, 0, 0)
        found = name_of(lib.xkb_state_key_get_one_sym(state, 71 + 8)); count += 1
        if found != expected: print(name, "keypad", found); wrong += 1
print(f"check_keymaps: {len(tables)} layouts, {count} keys, {wrong} wrong")
sys.exit(wrong > 0)
