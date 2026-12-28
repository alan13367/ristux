//! Turns keys into the bytes that a terminal sends to programs, in all layouts.
//!
//! Keys have scancodes of the first set here, as old keyboards send them, or the numbers that Linux
//! gives them. The consoles of the kernel and the windows of the desktop use the same tables.

#![no_std]

#[cfg(test)]
extern crate std;

use core::sync::atomic::{AtomicUsize, Ordering};

mod layouts;

use layouts::ACCENTS;
pub use layouts::{KEYS, TABLES};

/// In the tables: the key types nothing.
const NONE: char = ' ';

const EXTENDED_KEY: u8 = 0xe0;
const PAUSE: u8 = 0xe1;
const RELEASED: u8 = 0x80;
const LEFT_SHIFT: u8 = 0x2a;
const RIGHT_SHIFT: u8 = 0x36;
const CTRL: u8 = 0x1d;
const ALT: u8 = 0x38;
const CAPS_LOCK: u8 = 0x3a;
const NUM_LOCK: u8 = 0x45;
const SPACE: u8 = 0x39;
const TAB: u8 = 0x0f;

/// Scancodes of the first set for the numbers from 96, which come after 0xe0. The numbers up
/// to 88 are the same.
pub const EXTENDED: [u8; 32] = [
    0x1c, 0x1d, 0x35, 0x37, 0x38, 0, 0x47, 0x48, 0x49, 0x4b, 0x4d, 0x4f, 0x50, 0x51, 0x52,
    0x53, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x5b, 0x5c, 0x5d,
];
pub const FIRST_EXTENDED: u16 = 96;
pub const LAST_PLAIN: u16 = 88;
/// One more key of Brazilian and Japanese keyboards, and its scancode.
pub const KEY_RO: (u16, u8) = (89, 0x73);

/// What an old keyboard sends for a key with a number of Linux. Some keys have an extra byte.
pub fn scancodes(code: u16, is_pressed: bool) -> [Option<u8>; 2] {
    let release = if is_pressed { 0 } else { RELEASED };
    if (1..=LAST_PLAIN).contains(&code) {
        return [Some(code as u8 | release), None];
    }
    if code == KEY_RO.0 {
        return [Some(KEY_RO.1 | release), None];
    }
    let index = code.checked_sub(FIRST_EXTENDED).map(usize::from);
    match index.and_then(|index| EXTENDED.get(index)) {
        Some(0) | None => [None; 2],
        Some(scancode) => [Some(EXTENDED_KEY), Some(scancode | release)],
    }
}

/// What the keys of one layout type.
pub struct Table {
    pub name: &'static str,
    /// A character for each of `KEYS`: alone, with Shift, with AltGr, and with both. Spaces at the
    /// end are left out. Accents that wait for the next key are combining characters.
    pub levels: [&'static str; 4],
}

/// An accent that waits for the next key.
pub struct Accent {
    pub mark: char,
    /// The letters that can have it, and what they become.
    pub letters: &'static str,
    pub results: &'static str,
    /// What it types when it is pressed twice, or before something that cannot have it.
    pub alone: char,
    pub before_space: char,
}

impl Accent {
    fn find(mark: char) -> Option<&'static Self> {
        ACCENTS.iter().find(|accent| accent.mark == mark)
    }

    fn on(&self, letter: char) -> Option<char> {
        let index = self.letters.chars().position(|it| it == letter)?;
        self.results.chars().nth(index)
    }
}

/// The index in `TABLES`.
static LAYOUT: AtomicUsize = AtomicUsize::new(Layout::SPANISH.0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Layout(usize);

impl Layout {
    pub const US: Self = Self::known("us");
    const SPANISH: Self = Self::known("es");
    /// Apple's Spanish keyboard, which reports the keys `º` and `<` swapped.
    const SPANISH_MAC: Self = Self::known("es-mac");
    /// On free combinations, or for rare characters: what an Apple keyboard has near there.
    const SPANISH_EXTRA: [(u8, usize, char); 5] = [
        (0x08, 3, '\\'),
        (0x1a, 3, '{'),
        (0x1b, 3, '}'),
        (0x27, 2, '~'),
        (0x31, 2, '~'),
    ];

    /// For names in this file, which are checked when the kernel is compiled.
    const fn known(name: &str) -> Self {
        let mut index = 0;
        while !is_same(TABLES[index].name.as_bytes(), name.as_bytes()) {
            index += 1;
        }
        Self(index)
    }

    pub fn from_name(name: &str) -> Option<Self> {
        TABLES.iter().position(|table| table.name == name).map(Self)
    }

    pub fn name(self) -> &'static str {
        TABLES[self.0].name
    }

    pub fn current() -> Self {
        Self(LAYOUT.load(Ordering::Relaxed))
    }

    pub fn select(self) {
        LAYOUT.store(self.0, Ordering::Relaxed);
    }

    fn is_spanish(self) -> bool {
        self == Self::SPANISH || self == Self::SPANISH_MAC
    }

    /// What a key types alone, with Shift, with AltGr, and with both.
    pub fn key(self, scancode: u8) -> [char; 4] {
        let scancode = match scancode {
            0x29 if self == Self::SPANISH_MAC => 0x56,
            0x56 if self == Self::SPANISH_MAC => 0x29,
            _ => scancode,
        };
        let Some(index) = KEYS.iter().position(|key| *key == scancode) else {
            return [NONE; 4];
        };
        let mut key = TABLES[self.0]
            .levels
            .map(|level| level.chars().nth(index).unwrap_or(NONE));
        if self.is_spanish() {
            let own = Self::SPANISH_EXTRA.iter().filter(|own| own.0 == scancode);
            own.for_each(|(_, level, character)| key[*level] = *character);
        }
        key
    }

    /// The keys that type a character, with the numbers of Linux: one, or an accent and then a letter.
    /// Beside each is its place in the result of `key`: 1 needs Shift, 2 AltGr, and 3 both.
    pub fn keys_for(self, character: char) -> Option<(Option<(u16, usize)>, (u16, usize))> {
        const SPACE_KEY: (u16, usize) = (SPACE as u16, 0);
        if character == ' ' {
            return Some((None, SPACE_KEY));
        }
        let find = |wanted: char| {
            (0..4).find_map(|level| {
                let scancode = KEYS.iter().find(|key| self.key(**key)[level] == wanted)?;
                let code = match *scancode == KEY_RO.1 {
                    true => KEY_RO.0,
                    false => u16::from(*scancode),
                };
                Some((code, level))
            })
        };
        if let Some(key) = find(character) {
            return Some((None, key));
        }
        ACCENTS.iter().find_map(|accent| {
            let mark = find(accent.mark)?;
            if accent.before_space == character {
                return Some((Some(mark), SPACE_KEY));
            }
            let index = accent.results.chars().position(|it| it == character)?;
            Some((Some(mark), find(accent.letters.chars().nth(index)?)?))
        })
    }

    /// On an Apple keyboard, the left Option key works like AltGr. Only the signs that are needed
    /// for programs come from there, because the left Alt key has other uses, too.
    fn has_on_left_alt(self, character: char) -> bool {
        self.is_spanish() && (character.is_ascii_punctuation() || matches!(character, '€' | '¬'))
    }
}

const fn is_same(a: &[u8], b: &[u8]) -> bool {
    let mut index = 0;
    while index < a.len() && index < b.len() && a[index] == b[index] {
        index += 1;
    }
    index == a.len() && index == b.len()
}

/// The bytes of one key press.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Typed {
    bytes: [u8; 8],
    len: usize,
}

impl Typed {
    fn new(bytes: &[u8]) -> Self {
        let mut typed = Self::default();
        typed.push(bytes);
        typed
    }

    fn push(&mut self, bytes: &[u8]) {
        let end = self.len + bytes.len();
        if let Some(place) = self.bytes.get_mut(self.len..end) {
            place.copy_from_slice(bytes);
            self.len = end;
        }
    }

    fn push_char(&mut self, character: char) {
        self.push(character.encode_utf8(&mut [0; 4]).as_bytes());
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    /// The cursor keys as programs get them that asked for others.
    pub fn for_application(mut self, is_wanted: bool) -> Self {
        if is_wanted && let [0x1b, middle @ b'[', b'A'..=b'D' | b'F' | b'H'] = self.bytes_mut() {
            *middle = b'O';
        }
        self
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.bytes[..self.len]
    }
}

/// The keys that are held or locked, on all keyboards together.
pub struct Keyboard {
    left_shift: bool,
    right_shift: bool,
    left_ctrl: bool,
    right_ctrl: bool,
    left_alt: bool,
    alt_gr: bool,
    caps_lock: bool,
    num_lock: bool,
    accent: Option<&'static Accent>,
    extended: bool,
    /// Scancodes to ignore, which follow the one of the Pause key.
    skip: u8,
}

impl Default for Keyboard {
    fn default() -> Self {
        Self::new()
    }
}

impl Keyboard {
    pub const fn new() -> Self {
        Self {
            left_shift: false,
            right_shift: false,
            left_ctrl: false,
            right_ctrl: false,
            left_alt: false,
            alt_gr: false,
            caps_lock: false,
            num_lock: true,
            accent: None,
            extended: false,
            skip: 0,
        }
    }

    /// Takes a key with the number that Linux gives it.
    pub fn press(&mut self, code: u16, is_pressed: bool, layout: Layout) -> Option<Typed> {
        let scancodes = scancodes(code, is_pressed).into_iter().flatten();
        scancodes.fold(None, |_, scancode| self.scancode(scancode, layout))
    }

    /// Sets what is held and locked, with the numbers of the X keyboard extension, for a program
    /// that has not seen the keys itself.
    pub fn set_modifiers(&mut self, held: u32, locked: u32) {
        let has = |mask: u32| held & mask != 0;
        (self.left_shift, self.right_shift) = (has(1), false);
        (self.left_ctrl, self.right_ctrl) = (has(4), false);
        (self.left_alt, self.alt_gr) = (has(8), has(128));
        (self.caps_lock, self.num_lock) = (locked & 2 != 0, locked & 16 != 0);
    }

    pub fn scancode(&mut self, scancode: u8, layout: Layout) -> Option<Typed> {
        if self.skip > 0 {
            self.skip -= 1;
            return None;
        }
        match scancode {
            EXTENDED_KEY => {
                self.extended = true;
                return None;
            }
            PAUSE => {
                self.skip = 2;
                return None;
            }
            _ => {}
        }
        let extended = core::mem::take(&mut self.extended);
        let pressed = scancode & RELEASED == 0;
        let code = scancode & !RELEASED;
        match (code, extended) {
            (LEFT_SHIFT, false) => self.left_shift = pressed,
            (RIGHT_SHIFT, false) => self.right_shift = pressed,
            // Keyboards add these around some keys. They are not real.
            (LEFT_SHIFT | RIGHT_SHIFT, true) => {}
            (CTRL, false) => self.left_ctrl = pressed,
            (CTRL, true) => self.right_ctrl = pressed,
            (ALT, false) => self.left_alt = pressed,
            (ALT, true) => self.alt_gr = pressed,
            (CAPS_LOCK, false) => self.caps_lock ^= pressed,
            (NUM_LOCK, false) => self.num_lock ^= pressed,
            _ if !pressed => {}
            (code, true) => return extended_key(code),
            (code, false) => return self.key(code, layout),
        }
        None
    }

    fn key(&mut self, code: u8, layout: Layout) -> Option<Typed> {
        let shift = self.left_shift || self.right_shift;
        let bytes = match code {
            TAB if shift => Some(b"\x1b[Z".as_slice()),
            _ => plain_key(code).or_else(|| self.keypad(code)),
        };
        if let Some(bytes) = bytes {
            self.accent = None;
            return Some(self.with_meta(bytes, self.left_alt));
        }
        let key = layout.key(code);
        let base = match code {
            SPACE => ' ',
            _ => key[usize::from(shift)],
        };
        let special = match key[2 + usize::from(shift)] {
            special if self.alt_gr => special,
            special if self.left_alt && layout.has_on_left_alt(special) => special,
            _ => NONE,
        };
        let is_meta = self.left_alt && special == NONE;
        let mut character = if special != NONE { special } else { base };
        if character == NONE && code != SPACE {
            return None;
        }
        if self.caps_lock {
            // In Turkish, the large letter of `i` is another one than elsewhere.
            let is_letter = special == NONE && key[..2].iter().all(|it| it.is_alphabetic());
            character = match is_letter {
                true => key[usize::from(!shift)],
                false => swap_case(character),
            };
        }
        if self.left_ctrl || self.right_ctrl {
            self.accent = None;
            let control = control_code(character)?;
            return Some(self.with_meta(&[control], is_meta));
        }
        if let Some(accent) = Accent::find(character) {
            let before = self.accent.replace(accent)?;
            // The same accent twice types it alone.
            if before.mark == accent.mark {
                self.accent = None;
            }
            let mut typed = Typed::default();
            typed.push_char(before.alone);
            return Some(typed);
        }
        let mut typed = Typed::default();
        if let Some(accent) = self.accent.take() {
            match accent.on(character) {
                Some(result) => typed.push_char(result),
                None if code == SPACE => typed.push_char(accent.before_space),
                None => {
                    typed.push_char(accent.alone);
                    typed.push_char(character);
                }
            }
            return Some(typed);
        }
        if is_meta {
            typed.push(b"\x1b");
        }
        typed.push_char(character);
        Some(typed)
    }

    /// Alt sends Escape before the key.
    fn with_meta(&self, bytes: &[u8], is_meta: bool) -> Typed {
        let mut typed = Typed::new(if is_meta { b"\x1b" } else { b"" });
        typed.push(bytes);
        typed
    }

    fn keypad(&self, code: u8) -> Option<&'static [u8]> {
        let index = usize::from(code.checked_sub(0x47)?);
        if self.num_lock || matches!(code, 0x4a | 0x4e) {
            return b"789-456+1230.".chunks(1).nth(index);
        }
        const MOVES: [u8; 13] = [
            0x47, 0x48, 0x49, 0, 0x4b, 0, 0x4d, 0, 0x4f, 0x50, 0x51, 0x52, 0x53,
        ];
        MOVES.get(index).and_then(|code| movement(*code))
    }
}

/// Keys that type the same in all layouts.
fn plain_key(code: u8) -> Option<&'static [u8]> {
    Some(match code {
        0x01 => b"\x1b",
        0x0e => b"\x7f",
        TAB => b"\t",
        0x1c => b"\r",
        0x37 => b"*",
        0x3b => b"\x1bOP",
        0x3c => b"\x1bOQ",
        0x3d => b"\x1bOR",
        0x3e => b"\x1bOS",
        0x3f => b"\x1b[15~",
        0x40 => b"\x1b[17~",
        0x41 => b"\x1b[18~",
        0x42 => b"\x1b[19~",
        0x43 => b"\x1b[20~",
        0x44 => b"\x1b[21~",
        0x57 => b"\x1b[23~",
        0x58 => b"\x1b[24~",
        _ => return None,
    })
}

fn extended_key(code: u8) -> Option<Typed> {
    let bytes = match code {
        // Enter and slash on the keypad.
        0x1c => b"\r",
        0x35 => b"/",
        code => movement(code)?,
    };
    Some(Typed::new(bytes))
}

fn movement(code: u8) -> Option<&'static [u8]> {
    Some(match code {
        0x47 => b"\x1b[H",
        0x48 => b"\x1b[A",
        0x49 => b"\x1b[5~",
        0x4b => b"\x1b[D",
        0x4d => b"\x1b[C",
        0x4f => b"\x1b[F",
        0x50 => b"\x1b[B",
        0x51 => b"\x1b[6~",
        0x52 => b"\x1b[2~",
        0x53 => b"\x1b[3~",
        _ => return None,
    })
}

fn swap_case(character: char) -> char {
    let (mut upper, mut lower) = (character.to_uppercase(), character.to_lowercase());
    // Some, such as `ß`, would become two letters.
    match (upper.next(), upper.next(), lower.next()) {
        (Some(upper), None, _) if upper != character => upper,
        (_, _, Some(lower)) if lower != character => lower,
        _ => character,
    }
}

fn control_code(character: char) -> Option<u8> {
    match character {
        'a'..='z' | '@'..='_' => Some(character as u8 & 0x1f),
        ' ' => Some(0),
        '/' | '-' => Some(0x1f),
        '?' => Some(0x7f),
        _ => None,
    }
}

pub fn self_test() -> bool {
    /// Types scancodes on a new keyboard, and checks the text.
    fn types(layout: Layout, scancodes: &[u8], expected: &str) -> bool {
        let mut keyboard = Keyboard::new();
        let mut rest = expected.as_bytes();
        let same = scancodes.iter().all(|scancode| {
            let typed = keyboard.scancode(*scancode, layout).unwrap_or_default();
            match rest.strip_prefix(typed.as_bytes()) {
                Some(after) => {
                    rest = after;
                    true
                }
                None => false,
            }
        });
        same && rest.is_empty()
    }
    let named = |name| Layout::from_name(name).unwrap_or(Layout::US);
    let (es, de, fr, us_intl) = (named("es"), named("de"), named("fr"), named("us-intl"));
    let (br, tr) = (named("br"), named("tr"));
    let has_all_keys = TABLES.iter().all(|table| {
        let counts = table.levels.map(|level| level.chars().count());
        counts[0] >= KEYS.len() - 1 && counts.iter().all(|count| *count <= KEYS.len())
    });
    // Shift is 0x2a and 0xaa, AltGr is 0xe0 0x38 and 0xe0 0xb8.
    has_all_keys
        && types(es, &[0x27, 0x2a, 0x27, 0xaa, 0x2b, 0x0d], "ñÑç¡")
        && types(es, &[0x28, 0x1e, 0x2a, 0x28, 0xaa, 0x16], "áü")
        && types(es, &[0x1a, 0x39, 0x1a, 0x1a, 0x28, 0x20], "``´d")
        && types(es, &[0xe0, 0x38, 0x03, 0x12, 0x29, 0xe0, 0xb8], "@€\\")
        && types(
            es,
            &[0x38, 0x02, 0x1a, 0x1b, 0x28, 0x2b, 0x31, 0xb8],
            "|[]{}~",
        )
        && types(es, &[0x38, 0x08, 0x0b, 0x2a, 0x08, 0xaa, 0xb8], "{}\\")
        && types(es, &[0x56, 0x2a, 0x56, 0x34, 0x35, 0xaa], "<>:_")
        && types(es, &[0x38, 0x30, 0xb8, 0x1d, 0x2e, 0x9d], "\x1bb\x03")
        && types(es, &[0x3a, 0xba, 0x27, 0x02, 0x2a, 0x1e, 0xaa], "Ñ1a")
        && types(es, &[0xe0, 0x2a, 0xe0, 0x4b, 0xe0, 0xaa, 0x1e], "\x1b[Da")
        && types(es, &[0x47, 0x45, 0xc5, 0x47, 0x4e], "7\x1b[H+")
        && types(es, &[0xe1, 0x1d, 0x45, 0xe1, 0x9d, 0xc5, 0x3b], "\x1bOP")
        && types(Layout::SPANISH_MAC, &[0x29, 0x56], "<º")
        && types(Layout::US, &[0x1a, 0x2a, 0x2b, 0x35, 0xaa], "[|?")
        // AltGr with Q, the exchanged Z, and Caps Lock with a letter that has no large one.
        && types(de, &[0xe0, 0x38, 0x10, 0xe0, 0xb8, 0x15, 0x3a, 0x0c, 0x27], "@zßÖ")
        && types(fr, &[0x10, 0x03, 0x3a, 0x03, 0x1a, 0x12], "aéÉÊ")
        && types(us_intl, &[0x28, 0x39, 0x28, 0x12, 0x2a, 0x28, 0xaa, 0x39], "'é\"")
        && types(us_intl, &[0x38, 0x30, 0xb8, 0x2a, 0x29, 0xaa, 0x31], "\x1bbñ")
        && types(br, &[0x73, 0x28, 0x1e, 0x27], "/ãç")
        && types(de, &[TAB, LEFT_SHIFT, TAB, LEFT_SHIFT | RELEASED, TAB], "\t\x1b[Z\t")
        && types(tr, &[0x3a, 0x28, 0x17, 0x2a, 0x28, 0xaa], "İIi")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_works_as_in_the_kernel() {
        assert!(self_test());
    }

    #[test]
    fn characters_have_keys() {
        for table in &TABLES {
            let layout = Layout::from_name(table.name).unwrap();
            for character in (' '..='~').chain("éüñ".chars()) {
                let Some((accent, key)) = layout.keys_for(character) else {
                    continue;
                };
                let mut keyboard = Keyboard::new();
                let mut typed = std::vec::Vec::new();
                for (code, level) in accent.into_iter().chain([key]) {
                    keyboard.set_modifiers([0, 1, 128, 129][level], 0);
                    let new = keyboard.press(code, true, layout).unwrap_or_default();
                    typed.extend_from_slice(new.as_bytes());
                    keyboard.press(code, false, layout);
                }
                let wanted = std::string::String::from(character);
                assert_eq!(typed, wanted.as_bytes(), "{} {character}", table.name);
            }
        }
    }

    #[test]
    fn keys_have_the_numbers_of_linux() {
        let mut keyboard = Keyboard::new();
        let layout = Layout::from_name("es").unwrap();
        let mut press = |code, is_pressed| {
            let typed = keyboard.press(code, is_pressed, layout);
            typed.map(|typed| typed.as_bytes().to_vec())
        };
        assert_eq!(press(103, true).as_deref(), Some(&b"\x1b[A"[..]));
        assert_eq!(press(100, true), None);
        assert_eq!(press(18, true).as_deref(), Some("€".as_bytes()));
        assert_eq!((press(100, false), press(500, true)), (None, None));
        keyboard.set_modifiers(4, 16);
        let typed = keyboard.press(46, true, layout).unwrap();
        assert_eq!(typed.as_bytes(), b"\x03");
    }
}
