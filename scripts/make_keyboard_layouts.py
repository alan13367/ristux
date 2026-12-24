#!/usr/bin/env python3
"""Makes the tables of keyboard layouts from those of the X keyboard database.

Usage: make_keyboard_layouts.py KERNEL_FILE LIST_FILE

It needs a Linux system with libxkbcommon and xkb-data, whose license is that of MIT. The results
are `kernel/src/tty/layouts.rs` and `userland/src/keyboards.rs`, which are in the repository. Run it
after changing LAYOUTS.
"""

import ctypes
import sys
import unicodedata

# Our name, those of the database, a title, and the time zone where most of these keyboards are.
LAYOUTS = [
    ("be", "be", "", "Belgian", "Europe/Brussels"),
    ("hr", "hr", "", "Croatian", "Europe/Zagreb"),
    ("cz", "cz", "", "Czech", "Europe/Prague"),
    ("dk", "dk", "", "Danish", "Europe/Copenhagen"),
    ("nl", "nl", "", "Dutch", "Europe/Amsterdam"),
    ("gb", "gb", "", "English (UK)", "Europe/London"),
    ("us", "us", "", "English (US)", "America/New_York"),
    ("us-colemak", "us", "colemak", "English (US), Colemak", "America/New_York"),
    ("us-dvorak", "us", "dvorak", "English (US), Dvorak", "America/New_York"),
    ("us-intl", "us", "intl", "English (US), with accents", "America/New_York"),
    ("ee", "ee", "", "Estonian", "Europe/Tallinn"),
    ("fi", "fi", "", "Finnish", "Europe/Helsinki"),
    ("fr", "fr", "", "French", "Europe/Paris"),
    ("ca", "ca", "", "French (Canada)", "America/Toronto"),
    ("ch-fr", "ch", "fr", "French (Switzerland)", "Europe/Zurich"),
    ("de", "de", "", "German", "Europe/Berlin"),
    ("ch", "ch", "", "German (Switzerland)", "Europe/Zurich"),
    ("hu", "hu", "", "Hungarian", "Europe/Budapest"),
    ("is", "is", "", "Icelandic", "Atlantic/Reykjavik"),
    ("it", "it", "", "Italian", "Europe/Rome"),
    ("lv", "lv", "", "Latvian", "Europe/Riga"),
    ("lt", "lt", "", "Lithuanian", "Europe/Vilnius"),
    ("no", "no", "", "Norwegian", "Europe/Oslo"),
    ("pl", "pl", "", "Polish", "Europe/Warsaw"),
    ("pt", "pt", "", "Portuguese", "Europe/Lisbon"),
    ("br", "br", "", "Portuguese (Brazil)", "America/Sao_Paulo"),
    ("ro", "ro", "", "Romanian", "Europe/Bucharest"),
    ("sk", "sk", "", "Slovak", "Europe/Bratislava"),
    ("si", "si", "", "Slovenian", "Europe/Ljubljana"),
    ("es", "es", "", "Spanish", "Europe/Madrid"),
    ("es-mac", "es", "", "Spanish, on a keyboard of Apple", "Europe/Madrid"),
    ("latam", "latam", "", "Spanish (Latin America)", "America/Mexico_City"),
    ("se", "se", "", "Swedish", "Europe/Stockholm"),
    ("tr", "tr", "", "Turkish", "Europe/Istanbul"),
]

# The scancodes of the keys that differ, and for the last one the number that Linux has for it.
KEYS = [*range(0x02, 0x0E), *range(0x10, 0x1C), *range(0x1E, 0x2A), 0x2B, *range(0x2C, 0x36), 0x56, 0x73]
LINUX_NUMBERS = {0x73: 89}

# Accents that wait for a letter: the mark in Unicode, and what it types twice and before a space.
ACCENTS = {
    "grave": ("\u0300", "`", "`"),
    "acute": ("\u0301", "´", "'"),
    "circumflex": ("\u0302", "^", "^"),
    "tilde": ("\u0303", "~", "~"),
    "macron": ("\u0304", "¯", "¯"),
    "breve": ("\u0306", "˘", "˘"),
    "abovedot": ("\u0307", "˙", "˙"),
    "diaeresis": ("\u0308", "¨", '"'),
    "abovering": ("\u030a", "°", "°"),
    "doubleacute": ("\u030b", "˝", "˝"),
    "caron": ("\u030c", "ˇ", "ˇ"),
    "cedilla": ("\u0327", "¸", "¸"),
    "ogonek": ("\u0328", "˛", "˛"),
}


class Names(ctypes.Structure):
    _fields_ = [(name, ctypes.c_char_p) for name in ("rules", "model", "layout", "variant", "options")]


def load():
    library = ctypes.CDLL("libxkbcommon.so.0")
    library.xkb_context_new.restype = ctypes.c_void_p
    library.xkb_keymap_new_from_names.restype = ctypes.c_void_p
    library.xkb_keymap_new_from_names.argtypes = [ctypes.c_void_p, ctypes.POINTER(Names), ctypes.c_int]
    library.xkb_keymap_key_get_syms_by_level.argtypes = [
        ctypes.c_void_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_uint32,
        ctypes.POINTER(ctypes.POINTER(ctypes.c_uint32))]
    return library, library.xkb_context_new(0)


def character(library, symbol):
    """What a symbol types, or a space for nothing."""
    name = ctypes.create_string_buffer(64)
    library.xkb_keysym_get_name(symbol, name, len(name))
    name = name.value.decode()
    if name.startswith("dead_"):
        return ACCENTS.get(name.removeprefix("dead_"), " ")[0]
    code = library.xkb_keysym_to_utf32(symbol)
    # The console has only one place for each character, and no font for the rest.
    is_simple = 0x20 < code < 0x180 and code not in range(0x7F, 0xA1) and code != 0xAD
    is_known = is_simple or code in (0x20AC, *range(0x218, 0x21C), *range(0x2018, 0x201F), 0x2013, 0x2014)
    return chr(code) if is_known else " "


def layout(library, context, name, variant):
    """The characters of all keys, for each of four levels."""
    names = Names(b"evdev", b"pc105", name.encode(), variant.encode(), b"")
    keymap = library.xkb_keymap_new_from_names(context, ctypes.byref(names), 0)
    if not keymap:
        sys.exit(f"no layout {name} {variant}")
    levels = []
    for level in range(4):
        text = ""
        for key in KEYS:
            symbols = ctypes.POINTER(ctypes.c_uint32)()
            number = LINUX_NUMBERS.get(key, key) + 8
            count = library.xkb_keymap_key_get_syms_by_level(keymap, number, 0, level, ctypes.byref(symbols))
            text += character(library, symbols[0]) if count == 1 else " "
        levels.append(text)
    # What AltGr does not change needs no place.
    for special, plain in ((2, 0), (3, 1)):
        pairs = zip(levels[special], levels[plain])
        levels[special] = "".join(" " if one == other else one for one, other in pairs)
    return levels


def quote(text):
    escaped = (f"\\u{{{ord(c):x}}}" if unicodedata.combining(c) else c for c in
               text.replace("\\", "\\\\").replace('"', '\\"'))
    return '"' + "".join(escaped).rstrip(" ") + '"'


def compositions(mark):
    letters, results = "", ""
    for code in [*range(ord("A"), ord("Z") + 1), *range(ord("a"), ord("z") + 1)]:
        result = unicodedata.normalize("NFC", chr(code) + mark)
        if len(result) == 1 and (ord(result) < 0x180 or 0x218 <= ord(result) < 0x21C):
            letters += chr(code)
            results += result
    return letters, results


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    library, context = load()
    head = "// Made by scripts/make_keyboard_layouts.py. Do not edit this file.\n\n"
    out = head + "use super::keymap::{Accent, Table};\n\n"
    out += "/// The scancodes of the characters in the tables.\n"
    out += f"pub static KEYS: [u8; {len(KEYS)}] = [\n    "
    out += ", ".join(f"0x{key:02x}" for key in KEYS) + ",\n];\n\n"
    out += f"pub static TABLES: [Table; {len(LAYOUTS)}] = [\n"
    for name, base, variant, _, _ in LAYOUTS:
        levels = ",\n            ".join(quote(level) for level in layout(library, context, base, variant))
        out += f'    Table {{\n        name: "{name}",\n        levels: [\n            {levels},\n        ],\n    }},\n'
    out += f"];\n\npub static ACCENTS: [Accent; {len(ACCENTS)}] = [\n"
    for mark, twice, space in ACCENTS.values():
        letters, results = compositions(mark)
        space = {"'": "\\'"}.get(space, space)
        out += (f"    Accent {{\n        mark: '\\u{{{ord(mark):x}}}',\n        letters: \"{letters}\",\n"
                f"        results: \"{results}\",\n        alone: '{twice}',\n        before_space: '{space}',\n    }},\n")
    out += "];\n"
    with open(sys.argv[1], "w", encoding="utf-8") as file:
        file.write(out)

    out = head + "/// A keyboard layout that the kernel has.\npub struct Keyboard {\n"
    out += "    /// For `loadkeys` and `kbd=`.\n    pub name: &'static str,\n    pub title: &'static str,\n"
    out += "    /// Where most of these keyboards are.\n    pub zone: &'static str,\n}\n\n"
    out += f"pub static KEYBOARDS: [Keyboard; {len(LAYOUTS)}] = [\n"
    for name, _, _, title, zone in LAYOUTS:
        out += f'    Keyboard {{\n        name: "{name}",\n        title: "{title}",\n        zone: "{zone}",\n    }},\n'
    with open(sys.argv[2], "w", encoding="utf-8") as file:
        file.write(out + "];\n")


if __name__ == "__main__":
    main()
