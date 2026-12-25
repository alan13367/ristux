//! What the keys type, as a description in the format of the X keyboard extension, which programs
//! get and most of them read with `libxkbcommon`. It is made from the tables of the kernel, so a
//! key types the same in a window as on a terminal.

use std::{fmt::Write as _, fs::File, io};
#[cfg(target_os = "linux")]
use std::{io::Write as _, os::fd::FromRawFd};

use crate::system;

/// These have the shape that the kernel gives them, and not all of it is needed here.
#[allow(dead_code)]
mod tables {
    pub mod keymap {
        pub struct Table {
            pub name: &'static str,
            pub levels: [&'static str; 4],
        }

        pub struct Accent {
            pub mark: char,
            pub letters: &'static str,
            pub results: &'static str,
            pub alone: char,
            pub before_space: char,
        }
    }

    pub mod layouts {
        include!("../../../kernel/src/tty/layouts.rs");
    }
}

use tables::layouts::{KEYS, TABLES};

/// The layout until somebody chooses another one.
const USUAL: &str = "us";

/// Keys that are the same everywhere: the number that Linux gives them, and what they are alone
/// and with Shift.
const FIXED: &[(u16, &str)] = &[
    (1, "Escape"),
    (14, "BackSpace, BackSpace"),
    (15, "Tab, ISO_Left_Tab"),
    (28, "Return"),
    (29, "Control_L"),
    (42, "Shift_L"),
    (54, "Shift_R"),
    (56, "Alt_L"),
    (57, "space"),
    (58, "Caps_Lock"),
    (59, "F1"),
    (60, "F2"),
    (61, "F3"),
    (62, "F4"),
    (63, "F5"),
    (64, "F6"),
    (65, "F7"),
    (66, "F8"),
    (67, "F9"),
    (68, "F10"),
    (69, "Num_Lock"),
    (70, "Scroll_Lock"),
    (74, "KP_Subtract"),
    (78, "KP_Add"),
    (55, "KP_Multiply"),
    (87, "F11"),
    (88, "F12"),
    (96, "KP_Enter"),
    (97, "Control_R"),
    (98, "KP_Divide"),
    (99, "Print, Sys_Req"),
    (100, "ISO_Level3_Shift"),
    (102, "Home"),
    (103, "Up"),
    (104, "Prior"),
    (105, "Left"),
    (106, "Right"),
    (107, "End"),
    (108, "Down"),
    (109, "Next"),
    (110, "Insert"),
    (111, "Delete"),
    (113, "XF86AudioMute"),
    (114, "XF86AudioLowerVolume"),
    (115, "XF86AudioRaiseVolume"),
    (116, "XF86PowerOff"),
    (119, "Pause, Break"),
    (125, "Super_L"),
    (126, "Super_R"),
    (127, "Menu"),
];

/// Without and with Num Lock.
const KEYPAD: &[(u16, &str)] = &[
    (71, "KP_Home, KP_7"),
    (72, "KP_Up, KP_8"),
    (73, "KP_Prior, KP_9"),
    (75, "KP_Left, KP_4"),
    (76, "KP_Begin, KP_5"),
    (77, "KP_Right, KP_6"),
    (79, "KP_End, KP_1"),
    (80, "KP_Down, KP_2"),
    (81, "KP_Next, KP_3"),
    (82, "KP_Insert, KP_0"),
    (83, "KP_Delete, KP_Decimal"),
];

const MODIFIERS: &[(&str, &[u16])] = &[
    ("Shift", &[42, 54]),
    ("Lock", &[58]),
    ("Control", &[29, 97]),
    ("Mod1", &[56]),
    ("Mod2", &[69]),
    ("Mod4", &[125, 126]),
    ("Mod5", &[100]),
];

const TYPES: &str = r#"
xkb_types "ristux" {
    virtual_modifiers NumLock, Alt, LevelThree, Super;
    type "ONE_LEVEL" {
        modifiers = none;
        level_name[1] = "Any";
    };
    type "TWO_LEVEL" {
        modifiers = Shift;
        map[Shift] = 2;
        level_name[1] = "Base";
        level_name[2] = "Shift";
    };
    type "KEYPAD" {
        modifiers = Shift + NumLock;
        map[Shift] = 2;
        map[NumLock] = 2;
        level_name[1] = "Base";
        level_name[2] = "Number";
    };
    type "FOUR_LEVEL" {
        modifiers = Shift + LevelThree;
        map[Shift] = 2;
        map[LevelThree] = 3;
        map[Shift + LevelThree] = 4;
        level_name[1] = "Base";
        level_name[2] = "Shift";
        level_name[3] = "AltGr";
        level_name[4] = "Shift AltGr";
    };
    type "FOUR_LEVEL_ALPHABETIC" {
        modifiers = Shift + Lock + LevelThree;
        map[Shift] = 2;
        map[Lock] = 2;
        map[LevelThree] = 3;
        map[Shift + LevelThree] = 4;
        map[Lock + LevelThree] = 4;
        map[Shift + Lock + LevelThree] = 3;
        level_name[1] = "Base";
        level_name[2] = "Shift";
        level_name[3] = "AltGr";
        level_name[4] = "Shift AltGr";
    };
};
xkb_compatibility "ristux" {
    virtual_modifiers NumLock, Alt, LevelThree, Super;
    interpret Alt_L + AnyOf(all) {
        virtualModifier = Alt;
        action = SetMods(modifiers = modMapMods, clearLocks);
    };
    interpret Super_L + AnyOf(all) {
        virtualModifier = Super;
        action = SetMods(modifiers = modMapMods, clearLocks);
    };
    interpret Super_R + AnyOf(all) {
        virtualModifier = Super;
        action = SetMods(modifiers = modMapMods, clearLocks);
    };
    interpret ISO_Level3_Shift + AnyOf(all) {
        virtualModifier = LevelThree;
        action = SetMods(modifiers = modMapMods, clearLocks);
    };
    interpret Num_Lock + AnyOf(all) {
        virtualModifier = NumLock;
        action = LockMods(modifiers = modMapMods);
    };
    interpret Caps_Lock + AnyOf(all) {
        action = LockMods(modifiers = modMapMods);
    };
    interpret Any + AnyOf(all) {
        action = SetMods(modifiers = modMapMods, clearLocks);
    };
};
"#;

/// The name of what a character of a table types.
fn symbol(character: char) -> String {
    let accent = match character {
        ' ' => "NoSymbol",
        '\u{300}' => "dead_grave",
        '\u{301}' => "dead_acute",
        '\u{302}' => "dead_circumflex",
        '\u{303}' => "dead_tilde",
        '\u{304}' => "dead_macron",
        '\u{306}' => "dead_breve",
        '\u{307}' => "dead_abovedot",
        '\u{308}' => "dead_diaeresis",
        '\u{30a}' => "dead_abovering",
        '\u{30b}' => "dead_doubleacute",
        '\u{30c}' => "dead_caron",
        '\u{327}' => "dead_cedilla",
        '\u{328}' => "dead_ogonek",
        character => return format!("U{:04X}", u32::from(character)),
    };
    String::from(accent)
}

/// The number that Linux gives to a key of the tables.
fn number(scancode: u8) -> u16 {
    // One more key of Brazilian and Japanese keyboards. All others are the same.
    if scancode == 0x73 {
        89
    } else {
        scancode.into()
    }
}

/// The description of a layout of the kernel, or of the usual one if there is none with the name.
pub fn describe(name: &str) -> String {
    let find = |name: &str| TABLES.iter().find(|table| table.name == name);
    let Some(table) = find(name).or_else(|| find(USUAL)) else {
        return String::new();
    };
    let mut text = String::from("xkb_keymap {\nxkb_keycodes \"ristux\" {\n");
    text.push_str("    minimum = 8;\n    maximum = 255;\n");
    let numbers = KEYS.iter().map(|code| number(*code));
    let fixed = FIXED.iter().chain(KEYPAD).map(|(number, _)| *number);
    for number in numbers.chain(fixed) {
        // Writing to a string does not fail.
        let _ = writeln!(text, "    <K{number}> = {};", number + 8);
    }
    text.push_str("};");
    text.push_str(TYPES);
    let _ = writeln!(
        text,
        "xkb_symbols \"ristux\" {{\n    name[Group1] = \"{}\";",
        table.name
    );
    let mut levels = table.levels.map(str::chars);
    for code in KEYS {
        let characters = levels.each_mut().map(|level| level.next().unwrap_or(' '));
        let [alone, shifted, ..] = characters;
        let is_letter = alone != shifted
            && (alone.to_uppercase().eq([shifted]) || shifted.to_lowercase().eq([alone]));
        let kind = if is_letter {
            "FOUR_LEVEL_ALPHABETIC"
        } else {
            "FOUR_LEVEL"
        };
        let symbols = characters.map(symbol).join(", ");
        let number = number(code);
        let _ = writeln!(
            text,
            "    key <K{number}> {{ type = \"{kind}\", symbols[Group1] = [{symbols}] }};"
        );
    }
    for (number, symbols) in FIXED {
        let kind = if symbols.contains(',') {
            "TWO_LEVEL"
        } else {
            "ONE_LEVEL"
        };
        let _ = writeln!(
            text,
            "    key <K{number}> {{ type = \"{kind}\", symbols[Group1] = [{symbols}] }};"
        );
    }
    for (number, symbols) in KEYPAD {
        let _ = writeln!(
            text,
            "    key <K{number}> {{ type = \"KEYPAD\", symbols[Group1] = [{symbols}] }};"
        );
    }
    for (modifier, keys) in MODIFIERS {
        let keys: Vec<String> = keys.iter().map(|number| format!("<K{number}>")).collect();
        let _ = writeln!(
            text,
            "    modifier_map {modifier} {{ {} }};",
            keys.join(", ")
        );
    }
    text.push_str("};\n};\n");
    text
}

/// The name of the layout that the consoles have.
pub fn current() -> String {
    const GET_KEYMAP: u32 = 0x5280;
    let mut name = [0u32; 4];
    let result = File::open("/dev/tty").and_then(|tty| system::ask(&tty, GET_KEYMAP, &mut name));
    if result.is_err() {
        return String::from(USUAL);
    }
    let bytes: Vec<u8> = name.iter().flat_map(|word| word.to_ne_bytes()).collect();
    let name = bytes.split(|byte| *byte == 0).next().unwrap_or_default();
    String::from_utf8_lossy(name).into_owned()
}

/// Puts a description where all programs can read it and none can change it. Returns the file
/// and its length, with the zero at the end that belongs to it.
#[cfg(target_os = "linux")]
pub fn share(text: &str) -> io::Result<(File, u32)> {
    // SAFETY: the name ends with a zero, and the number is that of a new file.
    let mut file = unsafe {
        let flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
        let fd = libc::memfd_create(c"keymap".as_ptr(), flags);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        File::from_raw_fd(fd)
    };
    file.write_all(text.as_bytes())?;
    file.write_all(&[0])?;
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE | libc::F_SEAL_SEAL;
    // SAFETY: this only takes numbers.
    if unsafe {
        libc::fcntl(
            std::os::fd::AsRawFd::as_raw_fd(&file),
            libc::F_ADD_SEALS,
            seals,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((file, text.len() as u32 + 1))
}

/// Only the tests run elsewhere.
#[cfg(not(target_os = "linux"))]
pub fn share(_: &str) -> io::Result<(File, u32)> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_layouts_have_a_description() {
        for table in &TABLES {
            let text = describe(table.name);
            assert_eq!(text.matches('{').count(), text.matches('}').count());
            assert!(text.contains(&format!("name[Group1] = \"{}\";", table.name)));
            if let Ok(directory) = std::env::var("KEYMAPS") {
                std::fs::write(format!("{directory}/{}", table.name), text).unwrap();
            }
        }
        assert_eq!(describe("nothing"), describe(USUAL));
        let spanish = describe("es");
        let key = "key <K39> { type = \"FOUR_LEVEL_ALPHABETIC\", symbols[Group1] = [U00F1, U00D1,";
        assert!(spanish.contains(key));
        assert!(spanish.contains("dead_acute"));
    }
}
