//! Turns scancodes (set 1) into the bytes that a terminal sends to programs.

use core::sync::atomic::{AtomicU8, Ordering};

const NONE: char = '\0';
// Accents that wait for the next key, written as combining characters.
const GRAVE: char = '\u{300}';
const ACUTE: char = '\u{301}';
const CIRCUMFLEX: char = '\u{302}';
const DIAERESIS: char = '\u{308}';

const EXTENDED: u8 = 0xe0;
const PAUSE: u8 = 0xe1;
const RELEASED: u8 = 0x80;
const LEFT_SHIFT: u8 = 0x2a;
const RIGHT_SHIFT: u8 = 0x36;
const CTRL: u8 = 0x1d;
const ALT: u8 = 0x38;
const CAPS_LOCK: u8 = 0x3a;
const NUM_LOCK: u8 = 0x45;
const SPACE: u8 = 0x39;

/// What a key types alone, with Shift, with AltGr, and with both.
type Key = (u8, [char; 4]);

static LAYOUT: AtomicU8 = AtomicU8::new(Layout::Spanish as u8);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Layout {
    Us,
    Spanish,
    /// Apple's Spanish keyboard, which reports the keys `º` and `<` swapped.
    SpanishMac,
}

impl Layout {
    const ALL: [Self; 3] = [Self::Us, Self::Spanish, Self::SpanishMac];

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|layout| layout.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Us => "us",
            Self::Spanish => "es",
            Self::SpanishMac => "es-mac",
        }
    }

    pub fn current() -> Self {
        let number = LAYOUT.load(Ordering::Relaxed);
        Self::ALL
            .into_iter()
            .find(|layout| *layout as u8 == number)
            .unwrap_or(Self::Spanish)
    }

    pub fn select(self) {
        LAYOUT.store(self as u8, Ordering::Relaxed);
    }

    fn key(self, scancode: u8) -> [char; 4] {
        let scancode = match (self, scancode) {
            (Self::SpanishMac, 0x29) => 0x56,
            (Self::SpanishMac, 0x56) => 0x29,
            _ => scancode,
        };
        let own = match self {
            Self::Us => US,
            Self::Spanish | Self::SpanishMac => SPANISH,
        };
        let find = |keys: &[Key]| keys.iter().find(|key| key.0 == scancode).map(|key| key.1);
        find(own).or_else(|| find(LETTERS)).unwrap_or([NONE; 4])
    }
}

const fn letter(scancode: u8, small: char, large: char) -> Key {
    (scancode, [small, large, NONE, NONE])
}

/// The letters that are in the same place in all layouts.
static LETTERS: &[Key] = &[
    letter(0x10, 'q', 'Q'),
    letter(0x11, 'w', 'W'),
    letter(0x12, 'e', 'E'),
    letter(0x13, 'r', 'R'),
    letter(0x14, 't', 'T'),
    letter(0x15, 'y', 'Y'),
    letter(0x16, 'u', 'U'),
    letter(0x17, 'i', 'I'),
    letter(0x18, 'o', 'O'),
    letter(0x19, 'p', 'P'),
    letter(0x1e, 'a', 'A'),
    letter(0x1f, 's', 'S'),
    letter(0x20, 'd', 'D'),
    letter(0x21, 'f', 'F'),
    letter(0x22, 'g', 'G'),
    letter(0x23, 'h', 'H'),
    letter(0x24, 'j', 'J'),
    letter(0x25, 'k', 'K'),
    letter(0x26, 'l', 'L'),
    letter(0x2c, 'z', 'Z'),
    letter(0x2d, 'x', 'X'),
    letter(0x2e, 'c', 'C'),
    letter(0x2f, 'v', 'V'),
    letter(0x30, 'b', 'B'),
    letter(0x31, 'n', 'N'),
    letter(0x32, 'm', 'M'),
];

static US: &[Key] = &[
    (0x02, ['1', '!', NONE, NONE]),
    (0x03, ['2', '@', NONE, NONE]),
    (0x04, ['3', '#', NONE, NONE]),
    (0x05, ['4', '$', NONE, NONE]),
    (0x06, ['5', '%', NONE, NONE]),
    (0x07, ['6', '^', NONE, NONE]),
    (0x08, ['7', '&', NONE, NONE]),
    (0x09, ['8', '*', NONE, NONE]),
    (0x0a, ['9', '(', NONE, NONE]),
    (0x0b, ['0', ')', NONE, NONE]),
    (0x0c, ['-', '_', NONE, NONE]),
    (0x0d, ['=', '+', NONE, NONE]),
    (0x1a, ['[', '{', NONE, NONE]),
    (0x1b, [']', '}', NONE, NONE]),
    (0x27, [';', ':', NONE, NONE]),
    (0x28, ['\'', '"', NONE, NONE]),
    (0x29, ['`', '~', NONE, NONE]),
    (0x2b, ['\\', '|', NONE, NONE]),
    (0x33, [',', '<', NONE, NONE]),
    (0x34, ['.', '>', NONE, NONE]),
    (0x35, ['/', '?', NONE, NONE]),
    (0x56, ['\\', '|', NONE, NONE]),
];

/// The Spanish layout, and on free combinations the brackets of Apple's.
static SPANISH: &[Key] = &[
    (0x02, ['1', '!', '|', NONE]),
    (0x03, ['2', '"', '@', NONE]),
    (0x04, ['3', '·', '#', NONE]),
    (0x05, ['4', '$', '~', NONE]),
    (0x06, ['5', '%', '€', NONE]),
    (0x07, ['6', '&', '¬', NONE]),
    (0x08, ['7', '/', '{', '\\']),
    (0x09, ['8', '(', '[', NONE]),
    (0x0a, ['9', ')', ']', NONE]),
    (0x0b, ['0', '=', '}', NONE]),
    (0x0c, ['\'', '?', '\\', NONE]),
    (0x0d, ['¡', '¿', NONE, NONE]),
    (0x12, ['e', 'E', '€', NONE]),
    (0x1a, [GRAVE, CIRCUMFLEX, '[', '{']),
    (0x1b, ['+', '*', ']', '}']),
    (0x27, ['ñ', 'Ñ', '~', NONE]),
    (0x28, [ACUTE, DIAERESIS, '{', NONE]),
    (0x29, ['º', 'ª', '\\', NONE]),
    (0x2b, ['ç', 'Ç', '}', NONE]),
    (0x31, ['n', 'N', '~', NONE]),
    (0x33, [',', ';', NONE, NONE]),
    (0x34, ['.', ':', NONE, NONE]),
    (0x35, ['-', '_', NONE, NONE]),
    (0x56, ['<', '>', '|', NONE]),
];

/// Letters with each accent, and last the accent alone.
fn accented(accent: char) -> (&'static str, &'static str, char) {
    match accent {
        GRAVE => ("aeiouAEIOU", "àèìòùÀÈÌÒÙ", '`'),
        ACUTE => ("aeiouyAEIOUY", "áéíóúýÁÉÍÓÚÝ", '´'),
        CIRCUMFLEX => ("aeiouAEIOU", "âêîôûÂÊÎÔÛ", '^'),
        _ => ("aeiouyAEIOU", "äëïöüÿÄËÏÖÜ", '¨'),
    }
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
    accent: Option<char>,
    extended: bool,
    /// Scancodes to ignore, which follow the one of the Pause key.
    skip: u8,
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

    pub fn scancode(&mut self, scancode: u8, layout: Layout) -> Option<Typed> {
        if self.skip > 0 {
            self.skip -= 1;
            return None;
        }
        match scancode {
            EXTENDED => {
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
        if let Some(bytes) = plain_key(code).or_else(|| self.keypad(code)) {
            self.accent = None;
            return Some(self.with_meta(bytes, self.left_alt));
        }
        let shift = self.left_shift || self.right_shift;
        let key = layout.key(code);
        let base = match code {
            SPACE => ' ',
            _ => key[usize::from(shift)],
        };
        // On an Apple keyboard, the left Option key works like AltGr.
        let special = if self.alt_gr || self.left_alt {
            key[2 + usize::from(shift)]
        } else {
            NONE
        };
        let is_meta = self.left_alt && special == NONE;
        let mut character = if special != NONE { special } else { base };
        if character == NONE {
            return None;
        }
        if self.caps_lock && character.is_alphabetic() && !matches!(character, 'º' | 'ª') {
            character = swap_case(character);
        }
        if self.left_ctrl || self.right_ctrl {
            self.accent = None;
            let control = control_code(character)?;
            return Some(self.with_meta(&[control], is_meta));
        }
        if matches!(character, GRAVE | ACUTE | CIRCUMFLEX | DIAERESIS) {
            // The same accent twice types it alone.
            return match self.accent.replace(character) {
                Some(before) => {
                    if before == character {
                        self.accent = None;
                    }
                    let mut typed = Typed::default();
                    typed.push_char(accented(before).2);
                    Some(typed)
                }
                None => None,
            };
        }
        let mut typed = Typed::default();
        if let Some(accent) = self.accent.take() {
            let (letters, results, alone) = accented(accent);
            let position = letters.chars().position(|letter| letter == character);
            match position.and_then(|index| results.chars().nth(index)) {
                Some(result) => typed.push_char(result),
                None => {
                    typed.push_char(alone);
                    if character != ' ' {
                        typed.push_char(character);
                    }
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
        0x0f => b"\t",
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
    let swapped = |mut other: core::char::ToUppercase| other.next().unwrap_or(character);
    if character.is_lowercase() {
        swapped(character.to_uppercase())
    } else {
        character.to_lowercase().next().unwrap_or(character)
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
    let es = Layout::Spanish;
    // Shift is 0x2a and 0xaa, AltGr is 0xe0 0x38 and 0xe0 0xb8.
    types(es, &[0x27, 0x2a, 0x27, 0xaa, 0x2b, 0x0d], "ñÑç¡")
        && types(es, &[0x28, 0x1e, 0x2a, 0x28, 0xaa, 0x16], "áü")
        && types(es, &[0x1a, 0x39, 0x1a, 0x1a, 0x28, 0x2e], "``´c")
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
        && types(Layout::SpanishMac, &[0x29, 0x56], "<º")
        && types(Layout::Us, &[0x1a, 0x2a, 0x2b, 0x35, 0xaa], "[|?")
}
