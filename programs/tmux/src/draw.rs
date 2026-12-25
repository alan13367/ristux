//! What a client sees: the panes, the lines between them, and the last line.

use ristux_pty::Decoder;
use ristux_terminal::{Cell, Cursor, Modes, Mouse, Shape, Terminal, columns};

use crate::layout::{Area, Pane};

/// The sequence for a style such as `fg=black,bg=green,bold`.
pub fn style(text: &str) -> String {
    let color = |name: &str, is_front: bool| {
        const NAMES: [&str; 8] = [
            "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
        ];
        let (base, more) = if is_front { (30, 38) } else { (40, 48) };
        let known = |name: &str| NAMES.iter().position(|known| *known == name);
        if let Some(number) = known(name) {
            return Some(format!("{}", base + number));
        }
        if let Some(number) = name.strip_prefix("bright").and_then(known) {
            return Some(format!("{}", base + 60 + number));
        }
        let number = name.strip_prefix("colour").or(name.strip_prefix("color"));
        if let Some(number) = number.and_then(|number| number.parse::<u8>().ok()) {
            return Some(format!("{more};5;{number}"));
        }
        let number = name.strip_prefix('#').filter(|digits| digits.len() == 6);
        if let Some(number) = number.and_then(|digits| u32::from_str_radix(digits, 16).ok()) {
            let [blue, green, red, _] = number.to_le_bytes();
            return Some(format!("{more};2;{red};{green};{blue}"));
        }
        (name == "default").then(|| format!("{}", base + 9))
    };
    let parts = text.split([',', ' ']).filter_map(|part| {
        if let Some(name) = part.strip_prefix("fg=") {
            return color(name, true);
        }
        if let Some(name) = part.strip_prefix("bg=") {
            return color(name, false);
        }
        let number = match part {
            "default" | "none" => "0",
            "bold" | "bright" => "1",
            "dim" => "2",
            "italics" => "3",
            "underscore" => "4",
            "reverse" => "7",
            "nobold" => "22",
            "noreverse" => "27",
            _ => return None,
        };
        Some(number.to_owned())
    });
    let numbers: Vec<_> = parts.collect();
    match numbers.is_empty() {
        true => String::new(),
        false => format!("\x1b[{}m", numbers.join(";")),
    }
}

/// Text with `#[...]` as places in a line. Programs cannot add sequences of their own.
pub fn line(text: &str, usual: &str, width: usize) -> Vec<Cell> {
    let usual = style(usual);
    let mut terminal = Terminal::new(1, width.max(2));
    let mut write = |text: &str| text.chars().for_each(|letter| terminal.write(letter));
    // Wrapping stays off, so what is too long is lost.
    write(&format!("\x1b[?7l{usual}\x1b[K"));
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("#[")
        && let Some((wanted, after)) = after.split_once(']')
    {
        write(&before.replace(char::is_control, " "));
        // The default is that of the line.
        write(&style(wanted).replace("\x1b[0m", &format!("\x1b[0m{usual}")));
        rest = after;
    }
    write(&rest.replace(char::is_control, " "));
    terminal.cells()[..width].to_vec()
}

/// The width of a text without its styles.
pub fn width(text: &str) -> usize {
    let mut rest = text;
    let mut width = 0;
    let of = |text: &str| text.chars().map(columns).sum::<usize>();
    while let Some((before, after)) = rest.split_once("#[")
        && let Some((_, after)) = after.split_once(']')
    {
        width += of(before);
        rest = after;
    }
    width + of(rest)
}

/// Everything that a client shows.
#[derive(Clone)]
pub struct Picture {
    pub rows: usize,
    pub columns: usize,
    pub cells: Vec<Cell>,
    pub cursor: Option<Cursor>,
    pub modes: Modes,
}

impl Picture {
    pub fn new(rows: usize, columns: usize) -> Self {
        Self {
            rows,
            columns,
            cells: vec![Cell::default(); rows * columns],
            cursor: None,
            modes: Modes::default(),
        }
    }

    /// Copies a part into its place.
    pub fn put(&mut self, area: Area, lines: impl Iterator<Item = Vec<Cell>>) {
        let columns = area.columns.min(self.columns.saturating_sub(area.column));
        for (row, line) in (area.row..self.rows.min(area.row + area.rows)).zip(lines) {
            let start = row * self.columns + area.column;
            let len = columns.min(line.len());
            self.cells[start..start + len].copy_from_slice(&line[..len]);
        }
    }

    /// Draws the lines between the panes. Those around the active one have another color.
    pub fn add_lines(&mut self, places: &[(Pane, Area)], active: Pane, styles: [&str; 2]) {
        /// One for each combination of directions: up is 1, down 2, left 4, and right 8.
        const LETTERS: &str = " │││─┘┐┤─└┌├─┴┬┼";
        let letters = |usual: &str| line(LETTERS, usual, 16);
        let [usual, special] = styles.map(letters);
        let is_inside = |row: usize, column: usize| {
            places.iter().any(|(_, area)| {
                (area.row..area.row + area.rows).contains(&row)
                    && (area.column..area.column + area.columns).contains(&column)
            })
        };
        let rows = places
            .iter()
            .map(|(_, area)| area.row + area.rows)
            .max()
            .unwrap_or(0);
        let columns = places
            .iter()
            .map(|(_, area)| area.column + area.columns)
            .max()
            .unwrap_or(0);
        let is_line =
            |row: usize, column: usize| row < rows && column < columns && !is_inside(row, column);
        let own = places
            .iter()
            .find(|(pane, _)| *pane == active)
            .map(|(_, area)| *area);
        for row in 0..rows.min(self.rows) {
            for column in 0..columns.min(self.columns) {
                if !is_line(row, column) {
                    continue;
                }
                let is_there = [
                    row > 0 && is_line(row - 1, column),
                    is_line(row + 1, column),
                    column > 0 && is_line(row, column - 1),
                    is_line(row, column + 1),
                ];
                let bits = is_there
                    .iter()
                    .enumerate()
                    .map(|(bit, is)| usize::from(*is) << bit);
                let index: usize = bits.sum();
                let is_near = own.is_some_and(|own| {
                    row + 1 >= own.row
                        && row <= own.row + own.rows
                        && column + 1 >= own.column
                        && column <= own.column + own.columns
                });
                let from = if is_near { &special } else { &usual };
                self.cells[row * self.columns + column] = from[index];
            }
        }
    }

    /// The bytes that turn what a terminal shows into this. Without anything before, it is
    /// erased first.
    pub fn changes(&self, before: Option<&Self>) -> Vec<u8> {
        let mut text = String::from("\x1b[?2026h\x1b[?25l");
        let start = text.len();
        let blank;
        let before = match before {
            Some(before) if (before.rows, before.columns) == (self.rows, self.columns) => before,
            _ => {
                text += "\x1b[0m\x1b[?1l\x1b[?2004l\x1b[?1000l\x1b[?1004l\x1b[H\x1b[2J";
                blank = Self::new(self.rows, self.columns);
                &blank
            }
        };
        let mut style: Option<Cell> = None;
        let lines = self
            .cells
            .chunks(self.columns)
            .zip(before.cells.chunks(self.columns));
        for (row, (new, old)) in lines.enumerate() {
            let is_same =
                |one: &Cell, other: &Cell| one.character == other.character && one.is_like(other);
            let differs = |at: &usize| !is_same(&new[*at], &old[*at]);
            let Some(mut first) = (0..new.len()).find(differs) else {
                continue;
            };
            let last = (0..new.len()).rfind(differs).unwrap_or(first);
            // Half of a wide character cannot be written.
            while first > 0 && (new[first].is_tail() || old[first].is_tail()) {
                first -= 1;
            }
            text += &format!("\x1b[{};{}H", row + 1, first + 1);
            for cell in &new[first..=last] {
                if cell.is_tail() {
                    continue;
                }
                if !style.is_some_and(|style| style.is_like(cell)) {
                    cell.write_style(&mut text);
                    style = Some(*cell);
                }
                text.push(cell.character);
            }
        }
        if style.is_some() {
            text += "\x1b[0m";
        }
        let (new, old) = (self.modes, before.modes);
        let mut set = |is_new: bool, was: bool, number: u16| {
            if is_new != was {
                text += &format!("\x1b[?{number}{}", if is_new { 'h' } else { 'l' });
            }
        };
        set(new.has_application_keys, old.has_application_keys, 1);
        set(new.marks_pasting, old.marks_pasting, 2004);
        set(new.tells_focus, old.tells_focus, 1004);
        set(new.has_mouse_text, old.has_mouse_text, 1006);
        for (mouse, number) in [
            (Mouse::Clicks, 1000),
            (Mouse::Pulling, 1002),
            (Mouse::Everything, 1003),
        ] {
            set(new.mouse == mouse, old.mouse == mouse, number);
        }
        if text.len() == start && self.cursor == before.cursor {
            return Vec::new();
        }
        if let Some(Cursor { row, column, shape }) = self.cursor {
            let shape = match shape {
                Shape::Block => 2,
                Shape::Underline => 4,
                Shape::Bar => 6,
            };
            text += &format!("\x1b[{shape} q\x1b[{};{}H\x1b[?25h", row + 1, column + 1);
        }
        text += "\x1b[?2026l";
        text.into_bytes()
    }
}

/// The text in a row of places.
pub fn text_of(cells: &[Cell], has_styles: bool) -> String {
    let mut text = String::new();
    let mut last = Cell::default();
    for cell in cells.iter().filter(|cell| !cell.is_tail()) {
        if has_styles && !cell.is_like(&last) {
            cell.write_style(&mut text);
            last = *cell;
        }
        text.push(cell.character);
    }
    if has_styles && !last.is_like(&Cell::default()) {
        text += "\x1b[0m";
    }
    text
}

/// Gives a terminal what a program has written.
pub fn feed(terminal: &mut Terminal, decoder: &mut Decoder, bytes: &[u8]) {
    decoder.decode(bytes, |letter| terminal.write(letter));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(terminal: &mut Terminal, bytes: &[u8]) {
        feed(terminal, &mut Decoder::default(), bytes);
    }

    fn picture(terminal: &Terminal) -> Picture {
        Picture {
            cells: terminal.cells().to_vec(),
            cursor: terminal.cursor(),
            ..Picture::new(terminal.rows, terminal.columns)
        }
    }

    #[test]
    fn a_terminal_can_be_copied() {
        let mut one = Terminal::new(5, 20);
        let mut other = Terminal::new(5, 20);
        let mut before = None;
        for part in [
            "plain \x1b[1;31mred\x1b[0m\r\n\x1b[48;5;200;38;2;1;2;3mx\x1b[0m",
            "\x1b[3;1H漢字 wide\x1b[4;18Hend",
            "\x1b[3;2Hx\x1b[7mreversed\x1b[0m\x1b[5;20Hz",
            "\x1b[2J\x1b[Hafter\x1b[94mblue\x1b[?25l",
        ] {
            show(&mut one, part.as_bytes());
            let now = picture(&one);
            show(&mut other, &now.changes(before.as_ref()));
            let copy = picture(&other);
            let is_same = copy
                .cells
                .iter()
                .zip(&now.cells)
                .all(|(copy, cell)| copy.character == cell.character && copy.is_like(cell));
            assert!(is_same, "{part:?}");
            assert_eq!(copy.cursor, now.cursor);
            assert!(now.changes(Some(&now)).is_empty());
            before = Some(now);
        }
    }

    #[test]
    fn lines_have_styles() {
        let cells = line("ab#[fg=red]c#[default]d\x1b[1m", "bg=green,fg=black", 8);
        assert_eq!(text_of(&cells, false), "abcd [1m");
        assert!(cells[0].is_like(&cells[3]) && !cells[0].is_like(&cells[2]));
        assert!(cells[0].colors().1 == cells[7].colors().1);
        assert_eq!(width("ab#[fg=red]c"), 3);
        assert_eq!(
            style("fg=colour4,bg=#102030,bold"),
            "\x1b[38;5;4;48;2;16;32;48;1m"
        );
    }

    #[test]
    fn lines_between_panes_meet() {
        let area = |row, column, rows, columns| Area {
            row,
            column,
            rows,
            columns,
        };
        let places = [
            (1, area(0, 0, 5, 3)),
            (2, area(0, 4, 2, 3)),
            (3, area(3, 4, 2, 3)),
        ];
        let mut picture = Picture::new(5, 7);
        picture.add_lines(&places, 1, ["", "fg=green"]);
        let rows: Vec<_> = picture
            .cells
            .chunks(7)
            .map(|row| text_of(row, false))
            .collect();
        assert_eq!(
            rows,
            ["   │   ", "   │   ", "   ├───", "   │   ", "   │   "]
        );
        assert!(!picture.cells[2 * 7 + 6].is_like(&picture.cells[3]));
    }
}
