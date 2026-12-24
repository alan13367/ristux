//! Draws text in colors, and reads keys.

use std::{
    fmt::Write as _,
    io::{self, Write},
};

use ristux_programs::terminal::{self, Keys};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub front: u32,
    pub back: u32,
    pub is_bold: bool,
}

/// The colors, from the outside to the inside.
pub const GROUND: u32 = 0x10131a;
pub const PANEL: u32 = 0x1a1f2a;
pub const FIELD: u32 = 0x272e3d;
pub const ACCENT: u32 = 0xff8a4c;
pub const TEXT: u32 = 0xe6e9ef;
pub const QUIET: u32 = 0x8b94a5;
pub const GOOD: u32 = 0x5fd38d;
pub const WARNING: u32 = 0xf2c14e;
pub const BAD: u32 = 0xff6b6b;

pub const fn style(front: u32, back: u32) -> Style {
    Style {
        front,
        back,
        is_bold: false,
    }
}

pub const fn bold(front: u32, back: u32) -> Style {
    Style {
        front,
        back,
        is_bold: true,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    BackTab,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Backspace,
    Delete,
    Escape,
    /// For keys that do nothing here.
    Other,
}

type Cell = (char, Style);

pub struct Screen {
    keys: Keys,
    pub rows: usize,
    pub columns: usize,
    cells: Vec<Cell>,
    /// What the terminal shows.
    shown: Vec<Cell>,
    cursor: Option<(usize, usize)>,
}

const EMPTY: Cell = (' ', style(TEXT, GROUND));

impl Screen {
    pub fn open() -> io::Result<Self> {
        let keys = Keys::new()?;
        let (rows, columns) = terminal::size(1).unwrap_or((24, 80));
        // A screen of its own, without a cursor and without lines that go on in the next.
        print!("\x1b[?1049h\x1b[?25l\x1b[?7l");
        Ok(Self {
            keys,
            rows,
            columns,
            cells: vec![EMPTY; rows * columns],
            shown: Vec::new(),
            cursor: None,
        })
    }

    pub fn clear(&mut self) {
        self.cells.fill(EMPTY);
        self.cursor = None;
    }

    /// Writes a text that ends at the edge at the latest.
    pub fn text(&mut self, row: usize, column: usize, text: &str, style: Style) {
        for (index, character) in text.chars().enumerate() {
            if row < self.rows && column + index < self.columns {
                self.cells[row * self.columns + column + index] = (character, style);
            }
        }
    }

    pub fn fill(&mut self, row: usize, column: usize, rows: usize, columns: usize, style: Style) {
        let line = " ".repeat(columns);
        for row in row..row + rows {
            self.text(row, column, &line, style);
        }
    }

    pub fn put_cursor(&mut self, row: usize, column: usize) {
        self.cursor = Some((row, column));
    }

    /// Sends the lines that have changed to the terminal.
    pub fn show(&mut self) {
        let mut output = String::from("\x1b[?25l");
        let is_new = self.shown.len() != self.cells.len();
        let mut last = None;
        for row in 0..self.rows {
            let range = row * self.columns..(row + 1) * self.columns;
            let line = &self.cells[range.clone()];
            if !is_new && self.shown[range] == *line {
                continue;
            }
            let _ = write!(output, "\x1b[{};1H", row + 1);
            for (character, style) in line {
                if last != Some(*style) {
                    let [_, r, g, b] = style.front.to_be_bytes();
                    let [_, back_r, back_g, back_b] = style.back.to_be_bytes();
                    let weight = if style.is_bold { ";1" } else { "" };
                    let _ = write!(
                        output,
                        "\x1b[0{weight};38;2;{r};{g};{b};48;2;{back_r};{back_g};{back_b}m"
                    );
                    last = Some(*style);
                }
                output.push(*character);
            }
        }
        if let Some((row, column)) = self.cursor {
            let _ = write!(output, "\x1b[{};{}H\x1b[?25h", row + 1, column + 1);
        }
        self.shown.clone_from(&self.cells);
        let mut terminal = io::stdout().lock();
        let _ = terminal.write_all(output.as_bytes());
        let _ = terminal.flush();
    }

    /// The next key, if one is pressed within this time.
    pub fn key(&self, milliseconds: u64) -> Option<Key> {
        /// The bytes of one key come together.
        const SOON: u64 = 30;
        let first = self.keys.next(milliseconds)?;
        let next = || self.keys.next(SOON);
        Some(match first {
            b'\r' | b'\n' => Key::Enter,
            b'\t' => Key::Tab,
            0x08 | 0x7f => Key::Backspace,
            0x1b => match next() {
                None => Key::Escape,
                Some(b'[' | b'O') => {
                    let mut number = 0;
                    loop {
                        match next() {
                            Some(digit @ b'0'..=b'9') => {
                                number = number * 10 % 1000 + u32::from(digit - b'0');
                            }
                            Some(b';') => number = 0,
                            Some(end) => break sequence_key(number, end),
                            None => break Key::Other,
                        }
                    }
                }
                Some(_) => Key::Other,
            },
            0..0x20 => Key::Other,
            0x20..0x80 => Key::Char(first.into()),
            _ => {
                let len = first.leading_ones() as usize;
                let mut bytes = vec![first];
                bytes.extend((1..len.min(4)).map_while(|_| next()));
                let text = String::from_utf8(bytes).ok();
                let character = text.and_then(|text| text.chars().next());
                character.map_or(Key::Other, Key::Char)
            }
        })
    }
}

fn sequence_key(number: u32, end: u8) -> Key {
    match (end, number) {
        (b'A', _) => Key::Up,
        (b'B', _) => Key::Down,
        (b'C', _) => Key::Right,
        (b'D', _) => Key::Left,
        (b'H', _) | (b'~', 1 | 7) => Key::Home,
        (b'F', _) | (b'~', 4 | 8) => Key::End,
        (b'Z', _) => Key::BackTab,
        (b'~', 3) => Key::Delete,
        (b'~', 5) => Key::PageUp,
        (b'~', 6) => Key::PageDown,
        _ => Key::Other,
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        print!("\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().flush();
    }
}
