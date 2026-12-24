//! The font of the console: Spleen by Frederic Cambus, in four sizes. Its license is in
//! `kernel/fonts/LICENSE`, and `scripts/make_console_font.py` made the files.

const FILES: [&[u8]; 4] = [
    include_bytes!("../../fonts/spleen-8x16.font"),
    include_bytes!("../../fonts/spleen-12x24.font"),
    include_bytes!("../../fonts/spleen-16x32.font"),
    include_bytes!("../../fonts/spleen-32x64.font"),
];

const HEAD: usize = 8;
/// Stands for everything that the font does not have.
pub const UNKNOWN: char = '□';

/// Characters that are missing, and those that look most like them.
const SIMILAR: [(char, char); 39] = [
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

#[derive(Clone, Copy)]
pub struct Font {
    pub width: usize,
    pub height: usize,
    count: usize,
    data: &'static [u8],
}

impl Font {
    fn new(data: &'static [u8]) -> Self {
        Self {
            width: data[4].into(),
            height: data[5].into(),
            count: u16::from_le_bytes([data[6], data[7]]).into(),
            data,
        }
    }

    /// The largest one that leaves enough room on a screen.
    pub fn for_screen(width: usize, height: usize) -> Self {
        const COLUMNS: usize = 80;
        const ROWS: usize = 40;
        let fonts = FILES.into_iter().rev().map(Self::new);
        let mut fitting =
            fonts.filter(|font| width / font.width >= COLUMNS && height / font.height >= ROWS);
        fitting.next().unwrap_or_else(|| Self::new(FILES[0]))
    }

    fn number(&self, index: usize) -> u16 {
        let at = HEAD + index * 2;
        u16::from_le_bytes([self.data[at], self.data[at + 1]])
    }

    fn find(&self, character: char) -> Option<usize> {
        let wanted = u16::try_from(u32::from(character)).ok()?;
        let (mut low, mut high) = (0, self.count);
        while low < high {
            let middle = (low + high) / 2;
            match self.number(middle).cmp(&wanted) {
                core::cmp::Ordering::Equal => return Some(middle),
                core::cmp::Ordering::Less => low = middle + 1,
                core::cmp::Ordering::Greater => high = middle,
            }
        }
        None
    }

    /// The rows of a character from the top, each with its leftmost pixel in the highest of
    /// `width` bits.
    pub fn rows(&self, character: char) -> impl Iterator<Item = u32> + use<> {
        let similar = || self.find(similar(character)?);
        let index = self.find(character).or_else(similar);
        let index = index.or_else(|| self.find(UNKNOWN)).unwrap_or(0);
        let size = self.width.div_ceil(8);
        let start = HEAD + self.count * 2 + index * size * self.height;
        let unused = size * 8 - self.width;
        self.data[start..start + size * self.height]
            .chunks_exact(size)
            .map(move |row| {
                let bits = row
                    .iter()
                    .fold(0u32, |bits, byte| bits << 8 | u32::from(*byte));
                bits >> unused
            })
    }
}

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

pub fn self_test() -> bool {
    FILES.into_iter().map(Font::new).all(|font| {
        let has = |character: char| font.find(character).is_some();
        let is_drawn = |character: char| font.rows(character).any(|row| row != 0);
        let is_full = font
            .rows('█')
            .all(|row| row == u32::MAX >> (32 - font.width));
        "aZ~é€─│┌╋═█▒⠿√".chars().all(has)
            && SIMILAR
                .iter()
                .all(|(missing, similar)| !has(*missing) && has(*similar))
            && is_drawn('✗')
            && is_drawn('日')
            && !is_drawn(' ')
            && is_full
            && font.rows('a').count() == font.height
    }) && columns('é') == 1
        && columns('日') == 2
        && columns('\u{301}') == 0
}
