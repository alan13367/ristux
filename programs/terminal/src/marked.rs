//! The text that the user has marked with the mouse.

use std::ops::Range;

use ristux_terminal::{Cell, GOES_ON, Terminal};

/// A line, counted from the start of the terminal, and a column.
type Place = (u64, usize);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum By {
    #[default]
    Characters,
    Words,
    Lines,
}

impl By {
    pub fn clicks(count: u32) -> Self {
        match (count - 1) % 3 {
            0 => Self::Characters,
            1 => Self::Words,
            _ => Self::Lines,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Marked {
    /// Where the user started, as the first place and the one after the last.
    start: (Place, Place),
    /// All of it, in the same way.
    range: Option<(Place, Place)>,
    by: By,
}

/// A line that is still there. The first ones may be forgotten.
fn line(terminal: &Terminal, number: u64) -> Option<&[Cell]> {
    match number.checked_sub(terminal.gone) {
        Some(row) => terminal
            .cells()
            .chunks(terminal.columns)
            .nth(usize::try_from(row).ok()?),
        None => {
            let from_end = usize::try_from(terminal.gone - number).ok()?;
            let history = terminal.history();
            let index = history.len().checked_sub(from_end)?;
            history.get(index).map(Vec::as_slice)
        }
    }
}

/// Whether the text of a line goes on in the next one.
fn goes_on(terminal: &Terminal, number: u64) -> bool {
    line(terminal, number)
        .and_then(<[Cell]>::last)
        .is_some_and(|cell| cell.has(GOES_ON))
}

/// Names, paths, and addresses are one word each.
fn is_in_word(cell: Option<&Cell>) -> bool {
    let character = cell.map_or(' ', |cell| cell.character);
    character.is_alphanumeric() || character == '\0' || "_-./~+@%#?&=:".contains(character)
}

impl Marked {
    pub fn is_empty(&self) -> bool {
        self.range.is_none()
    }

    pub fn clear(&mut self) {
        self.range = None;
    }

    /// Starts at a column, or behind it.
    pub fn start(&mut self, terminal: &Terminal, (number, column): Place, is_right: bool, by: By) {
        self.by = by;
        self.start = match by {
            By::Characters => {
                let place = (number, column + usize::from(is_right));
                (place, place)
            }
            _ => self.around(terminal, (number, column)),
        };
        self.range = (self.start.0 != self.start.1).then_some(self.start);
    }

    /// Marks everything from the start to this place.
    pub fn pull(&mut self, terminal: &Terminal, (number, column): Place, is_right: bool) {
        let (first, last) = match self.by {
            By::Characters => {
                let place = (number, column + usize::from(is_right));
                (place, place)
            }
            _ => self.around(terminal, (number, column)),
        };
        let range = (self.start.0.min(first), self.start.1.max(last));
        self.range = (range.0 != range.1).then_some(range);
    }

    /// The word or the line at a place.
    fn around(&self, terminal: &Terminal, (number, column): Place) -> (Place, Place) {
        if self.by == By::Lines {
            let mut first = number;
            while first > 0 && goes_on(terminal, first - 1) {
                first -= 1;
            }
            let mut last = number;
            while goes_on(terminal, last) {
                last += 1;
            }
            return ((first, 0), (last, terminal.columns));
        }
        let cells = line(terminal, number).unwrap_or(&[]);
        let is_word = is_in_word(cells.get(column));
        if !is_word {
            return ((number, column), (number, column + 1));
        }
        let start = (0..column)
            .rev()
            .take_while(|at| is_in_word(cells.get(*at)))
            .last();
        let end = (column..cells.len())
            .take_while(|at| is_in_word(cells.get(*at)))
            .last();
        let end = end.unwrap_or(column) + 1;
        ((number, start.unwrap_or(column)), (number, end))
    }

    /// Which columns of a line are marked.
    pub fn columns(&self, number: u64) -> Range<usize> {
        let Some((first, last)) = self.range else {
            return 0..0;
        };
        if !(first.0..=last.0).contains(&number) {
            return 0..0;
        }
        let start = if number == first.0 { first.1 } else { 0 };
        let end = if number == last.0 { last.1 } else { usize::MAX };
        start..end.max(start)
    }

    pub fn text(&self, terminal: &Terminal) -> String {
        let mut text = String::new();
        let Some((first, last)) = self.range else {
            return text;
        };
        for number in first.0..=last.0 {
            let cells = line(terminal, number).unwrap_or(&[]);
            let columns = self.columns(number);
            let end = columns.end.min(cells.len());
            let start = columns.start.min(end);
            let characters = cells[start..end].iter().map(|cell| cell.character);
            let characters = characters.filter(|character| *character != '\0');
            let part: String = characters.collect();
            if goes_on(terminal, number) && end == cells.len() {
                text.push_str(&part);
                continue;
            }
            text.push_str(part.trim_end());
            if number < last.0 {
                text.push('\n');
            }
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use super::*;

    fn terminal() -> Terminal {
        let mut terminal = Terminal::new(3, 10);
        terminal.most_history = 10;
        write!(terminal, "one two\nsee /a/b.rs:12\nlast").unwrap();
        terminal
    }

    #[test]
    fn words_and_lines_are_found() {
        let terminal = terminal();
        // The first line has left the screen.
        assert_eq!(terminal.gone, 1);
        let mut marked = Marked::default();
        marked.start(&terminal, (0, 5), false, By::Words);
        assert_eq!(marked.text(&terminal), "two");
        marked.pull(&terminal, (0, 1), false);
        assert_eq!(marked.text(&terminal), "one two");
        // A long line is one, although the screen has two.
        marked.start(&terminal, (2, 1), false, By::Lines);
        assert_eq!(marked.text(&terminal), "see /a/b.rs:12");
        assert_eq!(marked.columns(1), 0..usize::MAX);
        assert_eq!(marked.columns(0), 0..0);
    }

    #[test]
    fn text_is_marked_in_both_directions() {
        let terminal = terminal();
        let mut marked = Marked::default();
        marked.start(&terminal, (3, 1), true, By::Characters);
        assert!(marked.is_empty());
        marked.pull(&terminal, (0, 4), false);
        assert_eq!(marked.text(&terminal), "two\nsee /a/b.rs:12\nla");
        marked.pull(&terminal, (3, 2), true);
        assert_eq!(marked.text(&terminal), "s");
        // Lines that are gone are empty.
        marked.pull(&terminal, (90, 0), false);
        assert!(marked.text(&terminal).starts_with("st\n"));
    }
}
