//! The text memory of VGA, which old computers have when they start: 16 colors, and the
//! characters of code page 437.

use core::ptr;

use crate::{arch::x86_64::port, console, memory::paging::KERNEL_HIGH_BASE};

pub const ROWS: usize = 25;
pub const COLUMNS: usize = 80;

/// The low address itself is only visible until the first program runs.
const MEMORY: *mut u16 = (KERNEL_HIGH_BASE + 0xb8000) as *mut u16;
const CRTC_INDEX: u16 = 0x3d4;
const CRTC_DATA: u16 = 0x3d5;
const CURSOR_START: u8 = 0x0a;
const CURSOR_END: u8 = 0x0b;
const CURSOR_HIGH: u8 = 0x0e;
const CURSOR_LOW: u8 = 0x0f;
const CURSOR_OFF: u8 = 0x20;

/// The characters from 1 to 31, and from 128 on.
const LOW: &str = "☺☻♥♦♣♠•◘○◙♂♀♪♫☼▶◀↕‼¶§▬↨↑↓→←∟↔▲▼";
const HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»\
    ░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀\
    αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

/// The nearest of the 16 colors, with the bits for blue, green, red, and bright.
fn nearest(color: u32) -> u16 {
    let [_, red, green, blue] = color.to_be_bytes();
    let highest = red.max(green).max(blue);
    if highest - red.min(green).min(blue) < 32 {
        return match highest {
            0..43 => 0,
            43..128 => 8,
            128..213 => 7,
            _ => 15,
        };
    }
    let bit = |value: u8, bit: u16| if value > highest / 2 { bit } else { 0 };
    let bright = if highest > 212 { 8 } else { 0 };
    bit(red, 4) | bit(green, 2) | bit(blue, 1) | bright
}

fn code(character: char) -> Option<u8> {
    let find = |text: &str| text.chars().position(|it| it == character);
    match character {
        ' '..='~' => Some(character as u8),
        _ => find(LOW)
            .map(|at| at as u8 + 1)
            .or_else(|| find(HIGH).map(|at| at as u8 + 0x80)),
    }
}

/// The letter below an accent, and other characters that look alike.
fn plain(character: char) -> Option<u8> {
    const LATIN: &[u8; 64] = b"AAAAAAACEEEEIIIIDNOOOOOxOUUUUYPsaaaaaaaceeeeiiiidnooooo/ouuuuypy";
    match u32::from(character) {
        number @ 0xc0..=0xff => Some(LATIN[number as usize - 0xc0]),
        // Thick, dashed, and round lines
        0x2501 | 0x2504 | 0x2505 | 0x2508 | 0x2509 | 0x254c => Some(0xc4),
        0x2503 | 0x2506 | 0x2507 | 0x250a | 0x250b | 0x254e => Some(0xb3),
        0x250f | 0x256d => Some(0xda),
        0x2513 | 0x256e => Some(0xbf),
        0x2517 | 0x2570 => Some(0xc0),
        0x251b | 0x256f => Some(0xd9),
        0x2523 => Some(0xc3),
        0x252b => Some(0xb4),
        0x2533 => Some(0xc2),
        0x253b => Some(0xc1),
        0x254b => Some(0xc5),
        0x2010..=0x2015 | 0x2212 => Some(b'-'),
        0x2018 | 0x2019 => Some(b'\''),
        0x201c | 0x201d => Some(b'"'),
        0x2039 => Some(b'<'),
        0x203a => Some(b'>'),
        0x2026 => Some(b'.'),
        0x20ac => Some(0xee),
        0x25c6 => Some(0x04),
        0x25cf => Some(0x07),
        0x2713 => Some(0xfb),
        0x2800..=0x28ff => Some(0xfa),
        _ => None,
    }
}

pub fn put(index: usize, character: char, (front, back): (u32, u32)) {
    const UNKNOWN: u8 = 0xfe;
    let find = |character: char| code(character).or_else(|| plain(character));
    let code = find(character)
        .or_else(|| console::similar(character).and_then(find))
        .unwrap_or(UNKNOWN);
    if index < ROWS * COLUMNS {
        let value = nearest(back) << 12 | nearest(front) << 8 | u16::from(code);
        // SAFETY: the text memory has this many places.
        unsafe { ptr::write_volatile(MEMORY.add(index), value) };
    }
}

pub fn show_cursor(index: Option<usize>) {
    let place = index.unwrap_or(0) as u16;
    let registers = [
        (CURSOR_START, if index.is_some() { 14 } else { CURSOR_OFF }),
        (CURSOR_END, 15),
        (CURSOR_HIGH, (place >> 8) as u8),
        (CURSOR_LOW, place as u8),
    ];
    for (register, value) in registers {
        // SAFETY: these registers only change the cursor.
        unsafe {
            port::outb(CRTC_INDEX, register);
            port::outb(CRTC_DATA, value);
        }
    }
}

pub fn self_test() -> bool {
    HIGH.chars().count() == 128
        && LOW.chars().count() == 31
        && code('é') == Some(0x82)
        && code('─') == Some(0xc4)
        && code('█') == Some(0xdb)
        && plain('ý') == Some(b'y')
        && console::PALETTE.map(nearest) == [0, 4, 2, 6, 1, 5, 3, 7, 8, 12, 10, 14, 9, 13, 11, 15]
}
