//! A terminal as programs know it from xterm: a grid of characters, and the sequences that move,
//! color, and erase them. It draws nothing itself.

use alloc::{vec, vec::Vec};
use core::fmt::{self, Write};

use super::font;

/// A color of a character: 0 for the usual one, `INDEXED` with a number up to 255, or `DIRECT`
/// with red, green, and blue.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Color(u32);

const INDEXED: u32 = 1 << 24;
const DIRECT: u32 = 2 << 24;

/// The first 16 colors: black, red, green, yellow, blue, magenta, cyan, and white, and then brighter
/// ones. All can be read on black, and `vga` finds the color with the same name for each.
pub const PALETTE: [u32; 16] = [
    0x000000, 0xcd3131, 0x1fb254, 0xc9a227, 0x3d62d2, 0xb05fc4, 0x17a2b8, 0xc8c8c8, 0x767676,
    0xf14c4c, 0x4be068, 0xf5e14b, 0x6f7bff, 0xe074f0, 0x4dd6e8, 0xffffff,
];
const FOREGROUND: u32 = 0xc8c8c8;
const BACKGROUND: u32 = 0x000000;

impl Color {
    const USUAL: Self = Self(0);

    fn indexed(number: usize) -> Self {
        Self(INDEXED | number.min(255) as u32)
    }

    fn direct([red, green, blue]: [usize; 3]) -> Self {
        let part = |value: usize| value.min(255) as u32;
        Self(DIRECT | part(red) << 16 | part(green) << 8 | part(blue))
    }

    fn resolve(self, usual: u32) -> u32 {
        let value = self.0 & 0xff_ffff;
        match self.0 & !0xff_ffff {
            INDEXED => match value {
                0..16 => PALETTE[value as usize],
                // A cube with six steps for each part, and 24 grays
                16..232 => {
                    let step = |step: u32| if step == 0 { 0 } else { 55 + step * 40 };
                    let value = value - 16;
                    step(value / 36) << 16 | step(value / 6 % 6) << 8 | step(value % 6)
                }
                _ => (8 + (value - 232) * 10) * 0x01_01_01,
            },
            DIRECT => value,
            _ => usual,
        }
    }
}

const BOLD: u8 = 1 << 0;
const DIM: u8 = 1 << 1;
pub const UNDERLINED: u8 = 1 << 2;
const REVERSED: u8 = 1 << 3;
const HIDDEN: u8 = 1 << 4;
pub const CROSSED: u8 = 1 << 5;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Style {
    foreground: Color,
    background: Color,
    flags: u8,
}

impl Style {
    /// Erased places keep only the background.
    fn erased(self) -> Self {
        Self {
            background: self.background,
            ..Self::default()
        }
    }
}

/// One place in the grid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cell {
    pub character: char,
    style: Style,
}

/// The right half of a wide character.
const TAIL: char = '\0';

impl Cell {
    fn blank(style: Style) -> Self {
        Self {
            character: ' ',
            style: style.erased(),
        }
    }

    /// The colors of the character and behind it, as red, green, and blue.
    pub fn colors(&self) -> (u32, u32) {
        let Style {
            mut foreground,
            background,
            flags,
        } = self.style;
        // The dark colors get lighter, as on most terminals.
        if flags & BOLD != 0 && (INDEXED..INDEXED + 8).contains(&foreground.0) {
            foreground.0 += 8;
        }
        let is_white = flags & BOLD != 0 && foreground == Color::USUAL;
        let mut front = foreground.resolve(if is_white { 0xffffff } else { FOREGROUND });
        let back = background.resolve(BACKGROUND);
        if flags & DIM != 0 {
            // Halfway to the background
            front = (front >> 1 & 0x7f7f7f) + (back >> 1 & 0x7f7f7f);
        }
        let (front, back) = match flags & REVERSED {
            0 => (front, back),
            _ => (back, front),
        };
        if flags & HIDDEN != 0 {
            (back, back)
        } else {
            (front, back)
        }
    }

    pub fn has(&self, flag: u8) -> bool {
        self.style.flags & flag != 0
    }

    pub fn is_tail(&self) -> bool {
        self.character == TAIL
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shape {
    Block,
    Underline,
    Bar,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cursor {
    pub row: usize,
    pub column: usize,
    pub shape: Shape,
}

#[derive(Clone, Copy, Debug, Default)]
struct Position {
    row: usize,
    column: usize,
    /// The last column is full, and the next character goes to the next row.
    is_past_end: bool,
    style: Style,
    draws_lines: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Ground,
    Escape,
    Sequence,
    /// After `ESC (` and the like, with whether it changes the set in use.
    CharacterSet(bool),
    /// A title or something else that ends with `BEL` or `ESC \`.
    Text,
}

const MOST_PARAMETERS: usize = 32;

/// The numbers of a sequence, and what stands around them.
#[derive(Default)]
struct Sequence {
    numbers: [u16; MOST_PARAMETERS],
    count: usize,
    has_digit: bool,
    /// `?`, `>`, and so on at the start.
    prefix: u8,
    /// A space or the like at the end.
    middle: u8,
}

impl Sequence {
    fn digit(&mut self, digit: u8) {
        if let Some(number) = self.numbers.get_mut(self.count) {
            *number = number.saturating_mul(10).saturating_add(digit.into());
        }
        self.has_digit = true;
    }

    fn next(&mut self) {
        self.count = (self.count + 1).min(MOST_PARAMETERS);
        self.has_digit = false;
    }

    fn numbers(&self) -> &[u16] {
        &self.numbers[..self.count]
    }

    fn get(&self, index: usize) -> usize {
        self.numbers().get(index).copied().unwrap_or(0).into()
    }

    /// Where 0 stands for 1.
    fn count(&self, index: usize) -> usize {
        self.get(index).max(1)
    }
}

pub struct Terminal {
    pub rows: usize,
    pub columns: usize,
    cells: Vec<Cell>,
    /// The other screen, which programs such as editors use.
    other: Vec<Cell>,
    is_alternate: bool,
    /// Where the cursor was on the main screen.
    main_position: Position,
    position: Position,
    saved: Position,
    /// The first line that scrolls, and the one after the last.
    region: (usize, usize),
    is_cursor_hidden: bool,
    shape: Shape,
    keeps_to_line: bool,
    /// Whether cursor keys send `ESC O` instead of `ESC [`.
    pub has_application_keys: bool,
    /// Whether a new line also starts at the left.
    pub returns_at_line_end: bool,
    state: State,
    sequence: Sequence,
    last: char,
    replies: Vec<u8>,
}

impl Terminal {
    pub fn new(rows: usize, columns: usize) -> Self {
        let (rows, columns) = (rows.max(1), columns.max(2));
        let blank = Cell::blank(Style::default());
        Self {
            rows,
            columns,
            cells: vec![blank; rows * columns],
            other: vec![blank; rows * columns],
            is_alternate: false,
            main_position: Position::default(),
            position: Position::default(),
            saved: Position::default(),
            region: (0, rows),
            is_cursor_hidden: false,
            shape: Shape::Block,
            keeps_to_line: false,
            has_application_keys: false,
            returns_at_line_end: true,
            state: State::Ground,
            sequence: Sequence::default(),
            last: ' ',
            replies: Vec::new(),
        }
    }

    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    pub fn cursor(&self) -> Option<Cursor> {
        (!self.is_cursor_hidden).then_some(Cursor {
            row: self.position.row,
            column: self.position.column,
            shape: self.shape,
        })
    }

    /// What the terminal answers to questions of programs.
    pub fn take_replies(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.replies)
    }

    /// Writes a message of the kernel. While a program shows something on the other screen, the
    /// message goes to the main one, where it does not disturb the picture.
    pub fn write_message(&mut self, message: fmt::Arguments<'_>) -> fmt::Result {
        if !self.is_alternate {
            return self.write_fmt(message);
        }
        let (position, region) = (self.position, self.region);
        let state = core::mem::replace(&mut self.state, State::Ground);
        self.show_alternate(false);
        (self.position, self.region) = (self.main_position, (0, self.rows));
        let result = self.write_fmt(message);
        self.main_position = self.position;
        (self.position, self.region, self.state) = (position, region, state);
        self.show_alternate(true);
        result
    }

    pub fn write(&mut self, character: char) {
        match self.state {
            State::Ground => self.write_ground(character),
            State::Escape => self.write_escape(character),
            State::Sequence => self.write_sequence(character),
            State::CharacterSet(is_used) => {
                if is_used {
                    self.position.draws_lines = character == '0';
                }
                self.state = State::Ground;
            }
            State::Text => match character {
                '\x07' => self.state = State::Ground,
                '\x1b' => self.state = State::Escape,
                _ => {}
            },
        }
    }

    fn write_ground(&mut self, character: char) {
        match character {
            '\x1b' => self.state = State::Escape,
            '\n' | '\x0b' | '\x0c' => {
                self.next_row();
                if self.returns_at_line_end {
                    self.move_to(self.position.row, 0);
                }
            }
            '\r' => self.move_to(self.position.row, 0),
            '\x08' => self.move_to(self.position.row, self.position.column.saturating_sub(1)),
            '\t' => {
                let next = (self.position.column / 8 + 1) * 8;
                self.move_to(self.position.row, next);
            }
            '\0'..' ' | '\x7f'..='\u{9f}' => {}
            character => self.print(character),
        }
    }

    fn print(&mut self, character: char) {
        let character = match character {
            '`'..='~' if self.position.draws_lines => line_drawing(character),
            character => character,
        };
        let width = font::columns(character);
        if width == 0 {
            return;
        }
        let is_too_wide = self.position.column + width > self.columns;
        if self.position.is_past_end || is_too_wide {
            if self.keeps_to_line {
                self.position.column = self.columns - width;
            } else {
                self.next_row();
                self.position.column = 0;
            }
            self.position.is_past_end = false;
        }
        let Position {
            row, column, style, ..
        } = self.position;
        self.put(row, column, Cell { character, style });
        if width == 2 {
            let character = TAIL;
            self.put(row, column + 1, Cell { character, style });
        }
        self.last = character;
        let next = column + width;
        self.position.is_past_end = next == self.columns;
        self.position.column = next.min(self.columns - 1);
    }

    /// Changes a place. Half of a wide character does not stay.
    fn put(&mut self, row: usize, column: usize, cell: Cell) {
        let at = row * self.columns + column;
        if self.cells[at].is_tail() && column > 0 && !cell.is_tail() {
            self.cells[at - 1].character = ' ';
        }
        if column + 1 < self.columns && self.cells[at + 1].is_tail() {
            self.cells[at + 1].character = ' ';
        }
        self.cells[at] = cell;
    }

    fn move_to(&mut self, row: usize, column: usize) {
        self.position.row = row.min(self.rows - 1);
        self.position.column = column.min(self.columns - 1);
        self.position.is_past_end = false;
    }

    /// Moves up or down, but not out of the lines that scroll.
    fn move_rows(&mut self, down: isize) {
        let (top, bottom) = self.region;
        let row = self.position.row;
        let wanted = row.saturating_add_signed(down);
        let row = match row {
            row if row < top => wanted.min(bottom - 1),
            row if row >= bottom => wanted.max(if down < 0 { top } else { 0 }),
            _ => wanted.clamp(top, bottom - 1),
        };
        self.move_to(row, self.position.column);
    }

    fn next_row(&mut self) {
        if self.position.row + 1 == self.region.1 {
            self.scroll_up(self.region.0, 1);
        } else {
            self.move_to(self.position.row + 1, self.position.column);
        }
        self.position.is_past_end = false;
    }

    /// Moves the lines from `top` to the end of the region.
    fn scroll_up(&mut self, top: usize, count: usize) {
        let (columns, bottom) = (self.columns, self.region.1);
        let count = count.min(bottom - top);
        let lines = &mut self.cells[top * columns..bottom * columns];
        lines.copy_within(count * columns.., 0);
        let kept = lines.len() - count * columns;
        lines[kept..].fill(Cell::blank(self.position.style));
    }

    fn scroll_down(&mut self, top: usize, count: usize) {
        let (columns, bottom) = (self.columns, self.region.1);
        let count = count.min(bottom - top);
        let lines = &mut self.cells[top * columns..bottom * columns];
        let kept = lines.len() - count * columns;
        lines.copy_within(..kept, count * columns);
        lines[..count * columns].fill(Cell::blank(self.position.style));
    }

    fn erase(&mut self, start: usize, end: usize) {
        let end = end.min(self.cells.len());
        if start >= end {
            return;
        }
        // Half of a wide character does not stay.
        if self.cells[start].is_tail() && start > 0 {
            self.cells[start - 1].character = ' ';
        }
        if self.cells.get(end).is_some_and(Cell::is_tail) {
            self.cells[end].character = ' ';
        }
        self.cells[start..end].fill(Cell::blank(self.position.style));
    }

    fn write_escape(&mut self, character: char) {
        self.state = State::Ground;
        match character {
            '[' => {
                self.sequence = Sequence::default();
                self.state = State::Sequence;
            }
            '(' => self.state = State::CharacterSet(true),
            ')' | '*' | '+' | '#' | '%' | ' ' => self.state = State::CharacterSet(false),
            ']' | 'P' | '^' | '_' | 'X' => self.state = State::Text,
            '7' => self.saved = self.position,
            '8' => self.restore(),
            'D' => self.next_row(),
            'E' => {
                self.next_row();
                self.move_to(self.position.row, 0);
            }
            'M' if self.position.row == self.region.0 => self.scroll_down(self.region.0, 1),
            'M' => self.move_rows(-1),
            'c' => self.reset(),
            '\x1b' => self.state = State::Escape,
            _ => {}
        }
    }

    fn restore(&mut self) {
        let Position { row, column, .. } = self.saved;
        self.position = self.saved;
        self.move_to(row, column);
    }

    pub fn reset(&mut self) {
        let returns_at_line_end = self.returns_at_line_end;
        let replies = core::mem::take(&mut self.replies);
        *self = Self {
            returns_at_line_end,
            replies,
            ..Self::new(self.rows, self.columns)
        };
    }

    fn write_sequence(&mut self, character: char) {
        let sequence = &mut self.sequence;
        match character {
            '0'..='9' => sequence.digit(character as u8 - b'0'),
            ';' | ':' => sequence.next(),
            '<'..='?' => sequence.prefix = character as u8,
            ' '..='/' => sequence.middle = character as u8,
            '@'..='~' => {
                self.state = State::Ground;
                if sequence.has_digit || sequence.count > 0 {
                    sequence.next();
                }
                self.finish(character);
            }
            '\x1b' => self.state = State::Escape,
            // These work in the middle of a sequence.
            '\x08' | '\n' | '\r' | '\t' => self.write_ground(character),
            '\x18' | '\x1a' => self.state = State::Ground,
            _ => {}
        }
    }

    fn finish(&mut self, last: char) {
        let sequence = core::mem::take(&mut self.sequence);
        let Position { row, column, .. } = self.position;
        let columns = self.columns;
        let line = row * columns;
        let count = sequence.count(0);
        let is_in_region = (self.region.0..self.region.1).contains(&row);
        match (sequence.prefix, sequence.middle, last) {
            (0, 0, 'A') => self.move_rows(-(count as isize)),
            (0, 0, 'B' | 'e') => self.move_rows(count as isize),
            (0, 0, 'C' | 'a') => self.move_to(row, column + count),
            (0, 0, 'D') => self.move_to(row, column.saturating_sub(count)),
            (0, 0, 'E') => {
                self.move_rows(count as isize);
                self.move_to(self.position.row, 0);
            }
            (0, 0, 'F') => {
                self.move_rows(-(count as isize));
                self.move_to(self.position.row, 0);
            }
            (0, 0, 'G' | '`') => self.move_to(row, count - 1),
            (0, 0, 'H' | 'f') => self.move_to(count - 1, sequence.count(1) - 1),
            (0, 0, 'd') => self.move_to(count - 1, column),
            (0, 0, 'L') if is_in_region => self.scroll_down(row, count),
            (0, 0, 'M') if is_in_region => self.scroll_up(row, count),
            (0, 0, 'S') => self.scroll_up(self.region.0, count),
            (0, 0, 'T') => self.scroll_down(self.region.0, count),
            (0, 0, '@') => {
                let count = count.min(columns - column);
                self.cells[line + column..line + columns].rotate_right(count);
                self.erase(line + column, line + column + count);
            }
            (0, 0, 'P') => {
                let count = count.min(columns - column);
                self.cells[line + column..line + columns].rotate_left(count);
                self.erase(line + columns - count, line + columns);
            }
            (0, 0, 'X') => self.erase(line + column, line + (column + count).min(columns)),
            (0, 0, 'b') => (0..count.min(columns * self.rows)).for_each(|_| self.print(self.last)),
            (0, 0, 'r') => {
                let bottom = match sequence.get(1) {
                    0 => self.rows,
                    bottom => bottom.min(self.rows),
                };
                if count < bottom {
                    self.region = (count - 1, bottom);
                    self.move_to(0, 0);
                }
            }
            (0 | b'?', 0, 'J') => match sequence.get(0) {
                0 => self.erase(line + column, self.cells.len()),
                1 => self.erase(0, line + column + 1),
                2 => self.erase(0, self.cells.len()),
                // 3 is for the lines that have left the screen, which nobody keeps.
                _ => {}
            },
            (0 | b'?', 0, 'K') => match sequence.get(0) {
                0 => self.erase(line + column, line + columns),
                1 => self.erase(line, line + column + 1),
                2 => self.erase(line, line + columns),
                _ => {}
            },
            (0, 0, 'm') => self.set_style(&sequence),
            (0, 0, 's') => self.saved = self.position,
            (0, 0, 'u') => self.restore(),
            (b'?', 0, 'h' | 'l') => {
                for number in sequence.numbers() {
                    self.set_mode(*number, last == 'h');
                }
            }
            (0, b' ', 'q') => {
                self.shape = match sequence.get(0) {
                    3 | 4 => Shape::Underline,
                    5 | 6 => Shape::Bar,
                    _ => Shape::Block,
                };
            }
            (0, b'!', 'p') => self.reset_modes(),
            // Questions: whether it works, where the cursor is, and what it can do
            (0, 0, 'n') if sequence.get(0) == 5 => self.reply(format_args!("\x1b[0n")),
            (0, 0, 'n') if sequence.get(0) == 6 => {
                self.reply(format_args!("\x1b[{};{}R", row + 1, column + 1));
            }
            (0, 0, 'c') => self.reply(format_args!("\x1b[?62;22c")),
            (b'>', 0, 'c') => self.reply(format_args!("\x1b[>1;0;0c")),
            (0, 0, 't') if sequence.get(0) == 18 => {
                let (rows, columns) = (self.rows, self.columns);
                self.reply(format_args!("\x1b[8;{rows};{columns}t"));
            }
            _ => {}
        }
    }

    fn reply(&mut self, text: fmt::Arguments) {
        // Whoever asks without reading gets no more.
        if self.replies.len() < 256 {
            self.replies.extend(alloc::fmt::format(text).bytes());
        }
    }

    fn reset_modes(&mut self) {
        self.region = (0, self.rows);
        self.is_cursor_hidden = false;
        self.keeps_to_line = false;
        self.has_application_keys = false;
        self.position.style = Style::default();
        self.position.draws_lines = false;
        self.saved = Position::default();
    }

    fn set_mode(&mut self, mode: u16, is_on: bool) {
        match mode {
            1 => self.has_application_keys = is_on,
            7 => self.keeps_to_line = !is_on,
            25 => self.is_cursor_hidden = !is_on,
            47 | 1047 => self.show_alternate(is_on),
            1048 if is_on => self.saved = self.position,
            1048 => self.restore(),
            1049 => {
                if is_on && !self.is_alternate {
                    self.main_position = self.position;
                }
                let was_alternate = self.is_alternate;
                self.show_alternate(is_on);
                if is_on {
                    self.erase(0, self.cells.len());
                } else if was_alternate {
                    self.position = self.main_position;
                    self.region = (0, self.rows);
                }
            }
            _ => {}
        }
    }

    fn show_alternate(&mut self, is_alternate: bool) {
        if self.is_alternate != is_alternate {
            core::mem::swap(&mut self.cells, &mut self.other);
            self.is_alternate = is_alternate;
        }
    }

    fn set_style(&mut self, sequence: &Sequence) {
        let style = &mut self.position.style;
        let mut numbers = sequence.numbers().iter().map(|number| usize::from(*number));
        if sequence.count == 0 {
            *style = Style::default();
        }
        while let Some(number) = numbers.next() {
            match number {
                0 => *style = Style::default(),
                1 => style.flags |= BOLD,
                2 => style.flags |= DIM,
                4 => style.flags |= UNDERLINED,
                7 => style.flags |= REVERSED,
                8 => style.flags |= HIDDEN,
                9 => style.flags |= CROSSED,
                21 => style.flags |= UNDERLINED,
                22 => style.flags &= !(BOLD | DIM),
                24 => style.flags &= !UNDERLINED,
                27 => style.flags &= !REVERSED,
                28 => style.flags &= !HIDDEN,
                29 => style.flags &= !CROSSED,
                30..=37 => style.foreground = Color::indexed(number - 30),
                39 => style.foreground = Color::USUAL,
                40..=47 => style.background = Color::indexed(number - 40),
                49 => style.background = Color::USUAL,
                90..=97 => style.foreground = Color::indexed(number - 90 + 8),
                100..=107 => style.background = Color::indexed(number - 100 + 8),
                38 | 48 | 58 => {
                    let mut next = || numbers.next().unwrap_or(0);
                    let color = match next() {
                        5 => Color::indexed(next()),
                        2 => Color::direct([next(), next(), next()]),
                        _ => return,
                    };
                    match number {
                        38 => style.foreground = color,
                        48 => style.background = color,
                        // The color of an underline follows the text.
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
}

/// The characters for lines that old terminals had instead of small letters.
fn line_drawing(character: char) -> char {
    const FROM_GRAVE: [char; 31] = [
        '◆', '▒', '→', '↓', '←', '↑', '°', '±', '↓', '§', '┘', '┐', '┌', '└', '┼', '─', '─', '─',
        '─', '─', '├', '┤', '┴', '┬', '│', '≤', '≥', 'π', '≠', '£', '·',
    ];
    FROM_GRAVE[character as usize - '`' as usize]
}

impl fmt::Write for Terminal {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        text.chars().for_each(|character| self.write(character));
        Ok(())
    }
}

pub fn self_test() -> Result<(), &'static str> {
    /// The start of the first lines after some text.
    fn looks(text: &str, expected: &[&str]) -> bool {
        let mut terminal = Terminal::new(5, 10);
        let _ = terminal.write_str(text);
        expected.iter().enumerate().all(|(row, line)| {
            let cells = &terminal.cells[row * 10..];
            line.chars()
                .zip(cells)
                .all(|(it, cell)| cell.character == it)
        })
    }
    fn starts(terminal: &Terminal, text: &str) -> bool {
        let mut pairs = text.chars().zip(&terminal.cells);
        pairs.all(|(it, cell)| cell.character == it)
    }
    fn colors(text: &str) -> (u32, u32) {
        let mut terminal = Terminal::new(2, 10);
        let _ = terminal.write_str(text);
        terminal.cells[0].colors()
    }
    fn answers(text: &str) -> Vec<u8> {
        let mut terminal = Terminal::new(5, 10);
        let _ = terminal.write_str(text);
        terminal.take_replies()
    }
    let check = |name, is_right: bool| if is_right { Ok(()) } else { Err(name) };

    let mut terminal = Terminal::new(2, 10);
    let _ = terminal.write_str("main\r\n\x1b[?1049h\x1b[Hother");
    let _ = terminal.write_message(format_args!("message"));
    let _ = terminal.write_str("!");
    let is_hidden = starts(&terminal, "other!");
    let _ = terminal.write_str("\x1b[?1049l\x1b[1A");
    check(
        "a message behind a program",
        is_hidden && starts(&terminal, "main"),
    )?;
    let _ = terminal.write_str("\x1b[2J\x1b[H\x1b[?1049h");
    let _ = terminal.write_message(format_args!("message"));
    let _ = terminal.write_str("\x1b[?1049l");
    check("the message", starts(&terminal, "message"))?;

    check("moving", looks("ab\x1b[2;4Hc\x1b[Dd", &["ab  ", "   d "]))?;
    check("lines", looks("one\r\ntwo\n", &["one ", "two "]))?;
    check(
        "the end of a line",
        looks("0123456789", &["0123456789", "     "])
            && looks("0123456789\rx", &["x123456789", "     "])
            && looks("0123456789x", &["0123456789", "x    "])
            && looks("\x1b[?7l0123456789x", &["012345678x", "     "]),
    )?;
    check(
        "the end of the screen",
        looks("1\n2\n3\n4\n5\n6", &["2", "3", "4", "5", "6"]),
    )?;
    check(
        "erasing",
        looks("abcdef\x1b[3D\x1b[K", &["abc  "])
            && looks("abc\n\x1b[1Jdef\x1b[2J", &["     ", "    "])
            && looks("abc\x1b[2X\x1b[1;2H\x1b[X", &["a c "]),
    )?;
    check(
        "inserting and deleting",
        looks("abcdef\x1b[1;3H\x1b[2P\x1b[1;2H\x1b[@X", &["aXbef "])
            && looks("one\ntwo\x1b[H\x1b[M", &["two", "   "])
            && looks(
                "one\x1b[H\x1b[L\x1b[2;1H\x1bM\x1bMzero",
                &["zero", "     ", "one"],
            ),
    )?;
    check(
        "a region",
        looks(
            "top\x1b[2;4r\x1b[4;1Ha\nb\nc\nd",
            &["top", "b", "c", "d", " "],
        ),
    )?;
    check(
        "the other screen",
        looks("p\x1b[?1049hALT\x1b[?1049lq", &["pq  "]) && looks("p\x1b[?1049hq", &[" q  "]),
    )?;
    // Titles, character sets, and sequences that are not known leave nothing behind.
    check(
        "silence",
        looks(
            "\x1b]0;title\x07\x1b(B\x1b[>4;2m\x1b[2 q\x1b]8;;x\x1b\\ok",
            &["ok "],
        ),
    )?;
    check("old lines", looks("\x1b(0lqk\x1b(Bq", &["┌─┐q"]))?;
    check(
        "wide characters",
        looks("日x\x1b[1;2Hy", &[" yx "])
            && looks("012345678日", &["012345678 ", "日"])
            && looks("e\u{301}x", &["ex"]),
    )?;
    check(
        "colors",
        colors("\x1b[31mx") == (PALETTE[1], 0)
            && colors("\x1b[1;7;32mx") == (0, PALETTE[10])
            && colors("\x1b[38;5;196;48;2;1;2;3mx") == (0xff0000, 0x010203)
            && colors("\x1b[38:5:244mx") == (0x808080, 0)
            && colors("\x1b[31m\x1b[mx") == (FOREGROUND, BACKGROUND)
            && colors("\x1b[44m\x1b[K") == (FOREGROUND, PALETTE[4]),
    )?;
    check(
        "answers",
        answers("ab\n\x1b[6n") == b"\x1b[2;1R"
            && answers("\x1b[18t\x1b[5n") == b"\x1b[8;5;10t\x1b[0n",
    )
}
