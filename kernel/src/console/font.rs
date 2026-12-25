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
    })
}
