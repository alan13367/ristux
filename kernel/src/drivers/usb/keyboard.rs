//! Turns reports of a USB keyboard into the scancodes of a PS/2 keyboard, which
//! the rest of the kernel understands.

use alloc::vec::Vec;

const REPEAT_DELAY_MS: u64 = 500;
const REPEAT_INTERVAL_MS: u64 = 40;
/// The keyboard reports this for every key when too many are held.
const TOO_MANY_KEYS: u8 = 1;
const EXTENDED: u16 = 0xe000;
const RELEASED: u8 = 0x80;

/// Scancodes of the modifier bits in the first report byte.
const MODIFIERS: [u16; 8] = [0x1d, 0x2a, 0x38, 0xe05b, 0xe01d, 0x36, 0xe038, 0xe05c];

/// Scancodes of HID usages from 4 (the A key) onwards; 0 means none.
const KEYS: [u16; 98] = [
    // a to z
    0x1e, 0x30, 0x2e, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18, 0x19,
    0x10, 0x13, 0x1f, 0x14, 0x16, 0x2f, 0x11, 0x2d, 0x15, 0x2c, //
    // 1 to 0
    0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, //
    // Enter, Escape, Backspace, Tab, Space
    0x1c, 0x01, 0x0e, 0x0f, 0x39, //
    // Punctuation, then Caps Lock
    0x0c, 0x0d, 0x1a, 0x1b, 0x2b, 0x2b, 0x27, 0x28, 0x29, 0x33, 0x34, 0x35, 0x3a, //
    // F1 to F12
    0x3b, 0x3c, 0x3d, 0x3e, 0x3f, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58, //
    // Print Screen, Scroll Lock, Pause, Insert, Home, Page Up, Delete, End, Page Down
    0xe037, 0x46, 0, 0xe052, 0xe047, 0xe049, 0xe053, 0xe04f, 0xe051, //
    // Right, Left, Down, Up
    0xe04d, 0xe04b, 0xe050, 0xe048, //
    // Keypad: Num Lock / * - + Enter, 1 to 9, 0 and the decimal key
    0x45, 0xe035, 0x37, 0x4a, 0x4e, 0xe01c, 0x4f, 0x50, 0x51, 0x4b, 0x4c, 0x4d, 0x47, 0x48, 0x49,
    0x52, 0x53, //
    // The key next to the left Shift key on ISO keyboards, and Menu
    0x56, 0xe05d,
];

#[derive(Default)]
pub struct Keyboard {
    modifiers: u8,
    keys: [u8; 6],
    /// The key that repeats and when it does so next.
    repeat: Option<(u8, u64)>,
}

impl Keyboard {
    pub fn is_repeating(&self) -> bool {
        self.repeat.is_some()
    }

    /// Handles a report in the boot protocol: modifiers, a reserved byte, and up
    /// to six pressed keys.
    pub fn report(&mut self, report: &[u8; 8], now_ms: u64, output: &mut Vec<u8>) {
        let mut keys = [0; 6];
        keys.copy_from_slice(&report[2..]);
        if keys.contains(&TOO_MANY_KEYS) {
            return;
        }
        for (bit, code) in MODIFIERS.into_iter().enumerate() {
            let pressed = report[0] >> bit & 1 != 0;
            if pressed != (self.modifiers >> bit & 1 != 0) {
                emit(code, pressed, output);
            }
        }
        for key in self.keys {
            if key != 0 && !keys.contains(&key) {
                emit(scancode(key), false, output);
                if self.repeat.is_some_and(|(repeating, _)| repeating == key) {
                    self.repeat = None;
                }
            }
        }
        for key in keys {
            if key != 0 && !self.keys.contains(&key) {
                emit(scancode(key), true, output);
                self.repeat = Some((key, now_ms + REPEAT_DELAY_MS));
            }
        }
        self.modifiers = report[0];
        self.keys = keys;
    }

    pub fn repeat(&mut self, now_ms: u64, output: &mut Vec<u8>) {
        if let Some((key, next_ms)) = &mut self.repeat
            && now_ms >= *next_ms
        {
            *next_ms = now_ms + REPEAT_INTERVAL_MS;
            emit(scancode(*key), true, output);
        }
    }

    /// Releases every key, for when the keyboard is unplugged.
    pub fn release_all(&mut self, output: &mut Vec<u8>) {
        self.report(&[0; 8], 0, output);
    }
}

fn scancode(usage: u8) -> u16 {
    usage
        .checked_sub(4)
        .and_then(|index| KEYS.get(usize::from(index)))
        .copied()
        .unwrap_or(0)
}

fn emit(code: u16, pressed: bool, output: &mut Vec<u8>) {
    if code == 0 {
        return;
    }
    if code & 0xff00 == EXTENDED {
        output.push(0xe0);
    }
    output.push(code as u8 | if pressed { 0 } else { RELEASED });
}

pub fn self_test() -> bool {
    let mut keyboard = Keyboard::default();
    let mut codes = Vec::new();
    // Shift+A, then also Up, then everything released.
    keyboard.report(&[0x02, 0, 0x04, 0, 0, 0, 0, 0], 0, &mut codes);
    keyboard.report(&[0x02, 0, 0x04, 0x52, 0, 0, 0, 0], 0, &mut codes);
    keyboard.repeat(REPEAT_DELAY_MS - 1, &mut codes);
    keyboard.repeat(REPEAT_DELAY_MS, &mut codes);
    keyboard.report(&[TOO_MANY_KEYS; 8], 0, &mut codes);
    keyboard.release_all(&mut codes);
    keyboard.repeat(u64::MAX / 2, &mut codes);
    codes == [0x2a, 0x1e, 0xe0, 0x48, 0xe0, 0x48, 0xaa, 0x9e, 0xe0, 0xc8]
        && scancode(0x65) == 0xe05d
        && scancode(0x66) == 0
}
