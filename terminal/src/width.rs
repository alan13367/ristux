//! How wide characters are in a grid, and what can stand for those that a font does not have.

/// Characters that fonts often do not have, and those that look most like them.
pub const SIMILAR: [(char, char); 39] = [
    ('\u{fffd}', '□'),
    ('−', '–'),
    ('‑', '-'),
    ('―', '—'),
    ('⚠', '‼'),
    ('✗', '×'),
    ('✘', '×'),
    ('✕', '×'),
    ('✖', '×'),
    ('✔', '✓'),
    ('✅', '✓'),
    ('☑', '✓'),
    ('☐', '□'),
    ('☒', '×'),
    ('◦', '○'),
    ('◯', '○'),
    ('⬤', '●'),
    ('◉', '●'),
    ('⏺', '●'),
    ('⏹', '■'),
    ('◼', '■'),
    ('◻', '□'),
    ('❯', '›'),
    ('❮', '‹'),
    ('▶', '\u{e0b0}'),
    ('▸', '›'),
    ('►', '\u{e0b0}'),
    ('◀', '\u{e0b2}'),
    ('▾', '▼'),
    ('▴', '▲'),
    ('⋯', '…'),
    ('✦', '◆'),
    ('↩', '←'),
    // With a comma below in Romanian, where the font has a cedilla.
    ('Ș', 'Ş'),
    ('ș', 'ş'),
    ('Ț', 'Ţ'),
    ('ț', 'ţ'),
    ('‚', ','),
    ('„', '"'),
];

/// The character that looks most like one that the font does not have.
pub fn similar(character: char) -> Option<char> {
    let mut known = SIMILAR.iter();
    known
        .find(|(missing, _)| *missing == character)
        .map(|(_, similar)| *similar)
}

/// How many columns a character takes: 0 for those that change the one before, and 2 for those
/// of East Asia and pictures.
pub fn columns(character: char) -> usize {
    const NONE: [(u32, u32); 12] = [
        (0x0300, 0x036f),
        (0x0483, 0x0489),
        (0x0591, 0x05bd),
        (0x0610, 0x061a),
        (0x064b, 0x065f),
        (0x1ab0, 0x1aff),
        (0x1dc0, 0x1dff),
        (0x200b, 0x200f),
        (0x202a, 0x202e),
        (0x2060, 0x206f),
        (0x20d0, 0x20ff),
        (0xfe00, 0xfe0f),
    ];
    const TWO: [(u32, u32); 23] = [
        (0x1100, 0x115f),
        (0x231a, 0x231b),
        (0x23e9, 0x23ec),
        (0x25fd, 0x25fe),
        (0x2614, 0x2615),
        (0x2648, 0x2653),
        (0x26aa, 0x26ab),
        (0x26bd, 0x26be),
        (0x2705, 0x2705),
        (0x270a, 0x270b),
        (0x2728, 0x2728),
        (0x274c, 0x274c),
        (0x2753, 0x2757),
        (0x2795, 0x2797),
        (0x2e80, 0x303e),
        (0x3041, 0xa4cf),
        (0xa960, 0xa97f),
        (0xac00, 0xd7a3),
        (0xf900, 0xfaff),
        (0xfe30, 0xfe6f),
        (0xff00, 0xff60),
        (0x1f300, 0x1faff),
        (0x20000, 0x3fffd),
    ];
    let number = u32::from(character);
    let is_in = |ranges: &[(u32, u32)]| {
        ranges
            .iter()
            .any(|(from, to)| (*from..=*to).contains(&number))
    };
    match number {
        ..0x300 => 1,
        _ if is_in(&NONE) => 0,
        _ if is_in(&TWO) => 2,
        _ => 1,
    }
}
