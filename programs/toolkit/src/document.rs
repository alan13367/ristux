//! Text with many lines that somebody edits: where the cursor is, what is marked, what can be
//! undone, and which part can be seen.
//!
//! All characters are as wide as each other, and long lines go on in the next row. Only the rows
//! that can be seen are ever laid out, so the length of a text does not matter.

use std::ops::Range;

use ristux_highlight::{Highlighter, Kind};
use ristux_window::{Held, Key};

use crate::{
    fields::{Cursor, Step, next},
    keys,
};

/// Between two places where a tab ends.
const TAB: usize = 4;
/// Older changes cannot be undone.
const MOST_EDITS: usize = 10_000;
/// Longer lines have no colors.
const LONGEST_WITH_COLORS: usize = 10_000;

/// The number of a line, and a byte in it.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct Place {
    pub line: usize,
    pub at: usize,
}

impl Place {
    pub fn new(line: usize, at: usize) -> Self {
        Self { line, at }
    }
}

/// Something that was replaced.
#[derive(Clone, Debug)]
struct Edit {
    start: Place,
    old: String,
    new: String,
    /// Where the cursor and the other end of the marked part were.
    before: (Place, Place),
}

/// What is on one row of the window.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Row {
    pub line: usize,
    pub part: Range<usize>,
}

/// What an editor has to do for its text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Wish {
    Copy(String),
    Paste,
}

pub struct Document {
    lines: Vec<String>,
    cursor: Place,
    /// The other end of what is marked.
    from: Place,
    /// The column that the cursor keeps when it goes through shorter rows.
    column: Option<usize>,
    done: Vec<Edit>,
    undone: Vec<Edit>,
    /// How many edits there were when it was saved, unless that cannot come back.
    saved: Option<usize>,
    /// The next character belongs to the last edit.
    is_typing: bool,
    colors: Option<Highlighter>,
    /// Whether a comment goes on at the start of each line, as far as that is known.
    comments: Vec<bool>,
    /// What is looked for, and marked wherever it can be seen.
    wanted: String,
    /// The line at the top, and which of its rows.
    top: (usize, usize),
    /// How many columns and rows can be seen.
    size: (usize, usize),
    must_show_cursor: bool,
}

/// How many columns a character needs.
fn width(character: char, column: usize) -> usize {
    match character {
        '\t' => TAB - column % TAB,
        '\u{300}'..='\u{36f}' | '\u{200b}'..='\u{200f}' | '\u{fe00}'..='\u{fe0f}' => 0,
        '\u{1100}'..='\u{115f}'
        | '\u{2e80}'..='\u{a4cf}'
        | '\u{ac00}'..='\u{d7a3}'
        | '\u{f900}'..='\u{faff}'
        | '\u{fe30}'..='\u{fe6f}'
        | '\u{ff00}'..='\u{ff60}'
        | '\u{ffe0}'..='\u{ffe6}'
        | '\u{1f300}'..='\u{1f64f}'
        | '\u{1f900}'..='\u{1f9ff}'
        | '\u{20000}'..='\u{3fffd}' => 2,
        _ => 1,
    }
}

/// How many columns a piece of text needs, if it starts at one.
pub fn width_from(text: &str, column: usize) -> usize {
    let end = text
        .chars()
        .fold(column, |column, it| column + width(it, column));
    end - column
}

/// Breaks a line where it is too long, between words if that is possible.
fn rows_of(line: &str, columns: usize) -> Vec<Range<usize>> {
    let columns = columns.max(2);
    let mut rows = Vec::new();
    let (mut start, mut column) = (0, 0);
    // Where the last word starts.
    let mut word = 0;
    let mut before = ' ';
    for (at, character) in line.char_indices() {
        if before == ' ' && character != ' ' {
            word = at;
        }
        before = character;
        // A space at the end may stay outside.
        if column + width(character, column) > columns && character != ' ' {
            let end = if word > start { word } else { at };
            rows.push(start..end);
            start = end;
            column = width_from(&line[start..at], 0);
            word = start;
        }
        column += width(character, column);
    }
    rows.push(start..line.len());
    rows
}

impl Default for Document {
    fn default() -> Self {
        Self::new("")
    }
}

impl Document {
    pub fn new(text: &str) -> Self {
        Self {
            lines: text.split('\n').map(String::from).collect(),
            cursor: Place::default(),
            from: Place::default(),
            column: None,
            done: Vec::new(),
            undone: Vec::new(),
            saved: Some(0),
            is_typing: false,
            colors: None,
            comments: Vec::new(),
            wanted: String::new(),
            top: (0, 0),
            size: (80, 25),
            must_show_cursor: true,
        }
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn cursor(&self) -> Place {
        self.cursor
    }

    /// The column of the cursor, as people count it.
    pub fn column(&self) -> usize {
        self.lines[self.cursor.line][..self.cursor.at]
            .chars()
            .count()
            + 1
    }

    pub fn set_colors(&mut self, colors: Option<Highlighter>) {
        self.colors = colors;
        self.comments.clear();
    }

    /// Whether it is not as it was saved.
    pub fn is_changed(&self) -> bool {
        self.saved != Some(self.done.len())
    }

    pub fn set_saved(&mut self) {
        self.saved = Some(self.done.len());
        self.is_typing = false;
    }

    /// It is not what is in the file, whatever happens here.
    pub fn set_unsaved(&mut self) {
        self.saved = None;
    }

    pub fn can_undo(&self) -> bool {
        !self.done.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.undone.is_empty()
    }

    pub fn marked(&self) -> Range<Place> {
        self.cursor.min(self.from)..self.cursor.max(self.from)
    }

    pub fn has_marked(&self) -> bool {
        self.cursor != self.from
    }

    fn end(&self) -> Place {
        let line = self.lines.len() - 1;
        Place::new(line, self.lines[line].len())
    }

    /// A place that is there, whatever a program has asked for.
    fn within(&self, place: Place) -> Place {
        let line = place.line.min(self.lines.len() - 1);
        let text = &self.lines[line];
        let mut at = place.at.min(text.len());
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        Place::new(line, at)
    }

    pub fn text_of(&self, part: Range<Place>) -> String {
        let (start, end) = (self.within(part.start), self.within(part.end));
        if start.line == end.line {
            return self.lines[start.line][start.at..end.at.max(start.at)].into();
        }
        let mut text = String::from(&self.lines[start.line][start.at..]);
        for line in &self.lines[start.line + 1..end.line] {
            text.push('\n');
            text += line;
        }
        text.push('\n');
        text += &self.lines[end.line][..end.at];
        text
    }

    pub fn marked_text(&self) -> String {
        self.text_of(self.marked())
    }

    /// Puts the cursor somewhere, and marks what is between if `keeps` is set.
    pub fn go(&mut self, place: Place, keeps: bool) {
        self.cursor = self.within(place);
        if !keeps {
            self.from = self.cursor;
        }
        self.column = None;
        self.is_typing = false;
        self.must_show_cursor = true;
    }

    pub fn mark(&mut self, part: Range<Place>) {
        self.go(part.start, false);
        self.go(part.end, true);
    }

    pub fn mark_all(&mut self) {
        self.from = Place::default();
        // The view stays where it is.
        self.cursor = self.end();
        self.column = None;
        self.is_typing = false;
    }

    /// Changes the text, and returns where the new part ends.
    fn put(&mut self, part: Range<Place>, new: &str) -> Place {
        let Range { start, end } = part;
        let rest = self.lines[end.line].split_off(end.at);
        self.lines[start.line].truncate(start.at);
        let mut pieces = new.split('\n');
        self.lines[start.line] += pieces.next().unwrap_or("");
        let more: Vec<String> = pieces.map(String::from).collect();
        let last = start.line + more.len();
        self.lines
            .splice(start.line + 1..=end.line.max(start.line), more);
        let at = self.lines[last].len();
        self.lines[last] += &rest;
        self.comments.truncate(start.line + 1);
        Place::new(last, at)
    }

    /// Replaces a part, so that it can be undone.
    pub fn replace(&mut self, part: Range<Place>, new: &str) {
        let part = self.within(part.start)..self.within(part.end);
        let old = self.text_of(part.clone());
        if old == new {
            self.go(part.end, false);
            return;
        }
        let before = (self.cursor, self.from);
        let start = part.start;
        let end = self.put(part, new);
        self.undone.clear();
        if self.saved.is_some_and(|saved| saved > self.done.len()) {
            self.saved = None;
        }
        self.done.push(Edit {
            start,
            old,
            new: new.into(),
            before,
        });
        if self.done.len() > MOST_EDITS {
            let count = MOST_EDITS / 10;
            self.done.drain(..count);
            self.saved = self.saved.and_then(|saved| saved.checked_sub(count));
        }
        self.go(end, false);
    }

    /// Takes another version of the whole text, which can be undone. The cursor stays about where
    /// it is.
    pub fn renew(&mut self, text: &str) {
        let (cursor, top) = (self.cursor, self.top);
        self.replace(Place::default()..self.end(), text);
        self.go(cursor, false);
        self.top = top;
    }

    /// Puts text in the place of what is marked.
    pub fn insert(&mut self, new: &str) {
        self.replace(self.marked(), new);
    }

    /// The same for what comes from the keyboard. A word is undone at once.
    fn type_text(&mut self, new: &str) {
        let goes_on = self.is_typing && !self.has_marked() && self.saved != Some(self.done.len());
        let was_space = self.done.last().is_some_and(|it| it.new.ends_with(' '));
        if goes_on && (!was_space || new == " ") {
            let end = self.put(self.cursor..self.cursor, new);
            if let Some(last) = self.done.last_mut() {
                last.new += new;
            }
            self.go(end, false);
        } else {
            self.insert(new);
        }
        self.is_typing = true;
    }

    pub fn undo(&mut self) -> bool {
        let Some(edit) = self.done.pop() else {
            return false;
        };
        let end = end_of(edit.start, &edit.new);
        self.put(edit.start..end, &edit.old);
        let (cursor, from) = edit.before;
        self.go(from, false);
        self.go(cursor, true);
        self.undone.push(edit);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(edit) = self.undone.pop() else {
            return false;
        };
        let end = end_of(edit.start, &edit.old);
        let end = self.put(edit.start..end, &edit.new);
        self.go(end, false);
        self.done.push(edit);
        true
    }

    /// What one step of the keyboard goes to.
    fn step(&self, from: Place, is_forward: bool, step: Step) -> Place {
        let text = &self.lines[from.line];
        let is_at_end = from.at == if is_forward { text.len() } else { 0 };
        match (is_at_end && step != Step::All, is_forward) {
            (true, true) if from.line + 1 < self.lines.len() => Place::new(from.line + 1, 0),
            (true, false) if from.line > 0 => {
                Place::new(from.line - 1, self.lines[from.line - 1].len())
            }
            _ => Place::new(from.line, next(text, from.at, is_forward, step)),
        }
    }

    fn walk(&mut self, is_forward: bool, step: Step, keeps: bool) {
        let marked = self.marked();
        let place = match !keeps && self.has_marked() && step == Step::Character {
            true if is_forward => marked.end,
            true => marked.start,
            false => self.step(self.cursor, is_forward, step),
        };
        self.go(place, keeps);
    }

    fn delete(&mut self, is_forward: bool, step: Step) {
        if !self.has_marked() {
            self.from = self.step(self.cursor, is_forward, step);
        }
        self.insert("");
    }

    /// The first character of a line that is no space, or its start if the cursor is there.
    fn home(&self) -> Place {
        let text = &self.lines[self.cursor.line];
        let first = text.len() - text.trim_start().len();
        let at = if self.cursor.at == first { 0 } else { first };
        Place::new(self.cursor.line, at)
    }

    /// The line with the cursor, and the row in it.
    fn cursor_row(&self) -> ((usize, usize), Range<usize>) {
        let rows = rows_of(&self.lines[self.cursor.line], self.size.0);
        let number = rows.iter().rposition(|row| row.start <= self.cursor.at);
        let number = number.unwrap_or(0);
        ((self.cursor.line, number), rows[number].clone())
    }

    fn rows_in(&self, line: usize) -> usize {
        rows_of(&self.lines[line], self.size.0).len()
    }

    /// The row that is so many rows further down, or up.
    fn row_after(&self, (mut line, row): (usize, usize), by: isize) -> (usize, usize) {
        let mut row = row as isize + by;
        while row < 0 && line > 0 {
            line -= 1;
            row += self.rows_in(line) as isize;
        }
        loop {
            let count = self.rows_in(line) as isize;
            if row < count {
                return (line, row.max(0) as usize);
            }
            if line + 1 == self.lines.len() {
                return (line, (count - 1) as usize);
            }
            row -= count;
            line += 1;
        }
    }

    /// The place in a row that is closest to a column.
    fn place_in(&self, (line, row): (usize, usize), wanted: f32) -> Place {
        let rows = rows_of(&self.lines[line], self.size.0);
        let part = rows[row.min(rows.len() - 1)].clone();
        let mut column = 0;
        for (at, character) in self.lines[line][part.clone()].char_indices() {
            let width = width(character, column);
            if wanted < column as f32 + width as f32 / 2.0 {
                return Place::new(line, part.start + at);
            }
            column += width;
        }
        // The end of a row that goes on is the start of the next one.
        let text = &self.lines[line];
        let at = match part.end < text.len() {
            true => next(text, part.end, false, Step::Character).max(part.start),
            false => part.end,
        };
        Place::new(line, at)
    }

    fn go_rows(&mut self, by: isize, keeps: bool) {
        let (row, part) = self.cursor_row();
        let before = &self.lines[row.0][part.start..self.cursor.at.min(part.end)];
        let column = self.column.unwrap_or_else(|| width_from(before, 0));
        let new = self.row_after(row, by);
        let place = match new == row {
            // There is nothing further up or down.
            true if by < 0 => Place::default(),
            true => self.end(),
            false => self.place_in(new, column as f32),
        };
        self.go(place, keeps);
        self.column = Some(column);
    }

    /// The row at the top when the end of the text is at the bottom.
    pub(crate) fn last_top(&self) -> (usize, usize) {
        let line = self.lines.len() - 1;
        let last = (line, self.rows_in(line) - 1);
        self.row_after(last, 1 - self.size.1 as isize)
    }

    pub fn scroll(&mut self, rows: isize) {
        self.top = self.row_after(self.top, rows).min(self.last_top());
        self.must_show_cursor = false;
    }

    /// The line at the top.
    pub(crate) fn top_line(&self) -> usize {
        self.top.0
    }

    pub(crate) fn scroll_to(&mut self, line: usize) {
        self.top = (line, 0).min(self.last_top());
        self.must_show_cursor = false;
    }

    /// Finds the rows for a window of some size, and brings the cursor there if it has moved. There
    /// is one more, because the window may have room for a part of it.
    pub fn rows(&mut self, columns: usize, rows: usize) -> Vec<Row> {
        self.size = (columns.max(2), rows.max(1));
        self.top = self.top.min(self.last_top());
        self.top.1 = self.top.1.min(self.rows_in(self.top.0) - 1);
        if std::mem::take(&mut self.must_show_cursor) {
            let (cursor, _) = self.cursor_row();
            // Whoever jumps far sees what is around.
            let lowest = self.row_after(self.top, self.size.1 as isize - 1);
            if cursor < self.top || cursor > lowest {
                let is_near = cursor < self.top && self.row_after(cursor, 3) >= self.top
                    || cursor > lowest && self.row_after(lowest, 3) >= cursor;
                let above = match is_near {
                    true if cursor < self.top => 0,
                    true => self.size.1 - 1,
                    false => self.size.1 / 3,
                };
                self.top = self.row_after(cursor, -(above as isize));
            }
        }
        let mut found = Vec::new();
        let (mut line, mut skipped) = self.top;
        while found.len() <= self.size.1 && line < self.lines.len() {
            let parts = rows_of(&self.lines[line], self.size.0);
            let parts = parts.into_iter().skip(std::mem::take(&mut skipped));
            found.extend(parts.map(|part| Row { line, part }));
            line += 1;
        }
        found.truncate(self.size.1 + 1);
        found
    }

    /// The place for a click, in rows and columns from the top.
    pub(crate) fn place_at(&self, row: isize, column: f32) -> Place {
        let first = self.row_after(self.top, row);
        // Below the last line is its end.
        let has_it = row < 0 || self.row_after(self.top, row - 1) != first || row == 0;
        match has_it {
            true => self.place_in(first, column.max(0.0)),
            false => self.end(),
        }
    }

    /// Marks a word or a line there.
    pub(crate) fn mark_around(&mut self, place: Place, is_line: bool) {
        let place = self.within(place);
        let text = &self.lines[place.line];
        let part = match is_line {
            true => 0..text.len(),
            false => Cursor::word(text, place.at).marked(),
        };
        let end = match is_line && place.line + 1 < self.lines.len() {
            true => Place::new(place.line + 1, 0),
            false => Place::new(place.line, part.end),
        };
        self.from = Place::new(place.line, part.start);
        self.cursor = end;
        self.column = None;
        self.is_typing = false;
    }

    /// The colors of a line.
    pub fn colors(&mut self, line: usize) -> Vec<(usize, Kind)> {
        let plain = |text: &str| vec![(text.len(), Kind::Plain)];
        let Some(colors) = self.colors else {
            return plain(&self.lines[line]);
        };
        let of_line = |text: &str, is_in_comment: &mut bool| {
            if text.len() > LONGEST_WITH_COLORS {
                return plain(text);
            }
            colors.line(text, is_in_comment)
        };
        if self.comments.is_empty() {
            self.comments.push(false);
        }
        while self.comments.len() <= line {
            let mut goes_on = self.comments[self.comments.len() - 1];
            of_line(&self.lines[self.comments.len() - 1], &mut goes_on);
            self.comments.push(goes_on);
        }
        let mut goes_on = self.comments[line];
        of_line(&self.lines[line], &mut goes_on)
    }

    pub fn wanted(&self) -> &str {
        &self.wanted
    }

    /// Marks this wherever it can be seen. Capital letters matter only if it has some.
    pub fn set_wanted(&mut self, wanted: &str) {
        self.wanted = wanted.into();
    }

    /// Where a line has what is looked for.
    pub fn found_in(&self, line: usize) -> Vec<Range<usize>> {
        find(&self.lines[line], &self.wanted)
    }

    /// How often it is there, and the number of the one that is marked.
    pub fn count(&self) -> (usize, Option<usize>) {
        let (mut count, mut current) = (0, None);
        let marked = self.marked();
        for line in 0..self.lines.len() {
            for part in self.found_in(line) {
                count += 1;
                let place = Place::new(line, part.start)..Place::new(line, part.end);
                if place == marked {
                    current = Some(count);
                }
            }
        }
        (count, current)
    }

    /// Marks the next place after the marked one, or before it. At the end it starts again.
    /// With `stays`, what is marked may be it.
    pub fn find(&mut self, is_forward: bool, stays: bool) -> bool {
        let marked = self.marked();
        let count = self.lines.len();
        let start = if is_forward && !stays {
            marked.end
        } else {
            marked.start
        };
        // The line with the cursor comes twice, for what is on its other side.
        for step in 0..=count {
            let line = match is_forward {
                true => (start.line + step) % count,
                false => (start.line + count - step % count) % count,
            };
            let mut parts = self.found_in(line).into_iter();
            let is_first = step == 0;
            let found = match is_forward {
                true => parts.find(|part| !is_first || part.start >= start.at),
                false => parts.rfind(|part| !is_first || part.end <= start.at),
            };
            if let Some(part) = found {
                self.mark(Place::new(line, part.start)..Place::new(line, part.end));
                return true;
            }
        }
        false
    }

    /// Replaces what is marked if it is what was looked for, and goes to the next one.
    pub fn replace_next(&mut self, new: &str) {
        let marked = self.marked();
        let is_it = marked.start.line == marked.end.line
            && self
                .found_in(marked.start.line)
                .contains(&(marked.start.at..marked.end.at));
        if is_it {
            self.insert(new);
        }
        self.find(true, true);
    }

    /// Replaces all, as one edit. Returns how many there were.
    pub fn replace_all(&mut self, new: &str) -> usize {
        let mut count = 0;
        let mut around: Option<(usize, usize)> = None;
        let mut lines = Vec::new();
        for line in 0..self.lines.len() {
            let found = self.found_in(line);
            if found.is_empty() {
                continue;
            }
            count += found.len();
            let mut text = self.lines[line].clone();
            for part in found.into_iter().rev() {
                text.replace_range(part, new);
            }
            around = Some((around.map_or(line, |it| it.0), line));
            lines.push((line, text));
        }
        let Some((first, last)) = around else {
            return 0;
        };
        let mut new_lines = self.lines[first..=last].to_vec();
        for (line, text) in lines {
            new_lines[line - first] = text;
        }
        let end = Place::new(last, self.lines[last].len());
        let (cursor, top) = (self.cursor, self.top);
        self.replace(Place::new(first, 0)..end, &new_lines.join("\n"));
        self.go(cursor, false);
        self.top = top;
        count
    }

    /// What one step to the right is in this text.
    fn indent(&self) -> String {
        let lines = self.lines.iter().take(1000);
        let mut starts = lines.filter_map(|line| {
            let len = line.len() - line.trim_start().len();
            (len > 0 && len < line.len()).then(|| &line[..len])
        });
        match starts.next() {
            Some(start) if start.starts_with('\t') => "\t".into(),
            Some(start) if start.len() == 2 => "  ".into(),
            _ => "    ".into(),
        }
    }

    /// Moves the marked lines to the right, or to the left.
    fn shift(&mut self, is_back: bool) {
        let marked = self.marked();
        let indent = self.indent();
        // The line after the last break is not marked yet.
        let is_open = marked.end.at == 0 && marked.end.line > marked.start.line;
        let last = marked.end.line - usize::from(is_open);
        let lines = &self.lines[marked.start.line..=last];
        let new = lines.iter().map(|line| {
            if !is_back {
                return match line.is_empty() {
                    true => String::new(),
                    false => format!("{indent}{line}"),
                };
            }
            let rest = line.strip_prefix(&*indent);
            rest.unwrap_or(line.trim_start_matches(' ')).into()
        });
        let new: Vec<String> = new.collect();
        let end = Place::new(last, self.lines[last].len());
        let start = Place::new(marked.start.line, 0);
        self.replace(start..end, &new.join("\n"));
        if marked.start == marked.end {
            return;
        }
        let end = match is_open {
            true => Place::new(marked.end.line, 0),
            false => self.cursor,
        };
        self.mark(start..end);
    }

    /// Does what a key is for. Returns whether the text is another one.
    pub fn key(&mut self, key: &Key, wishes: &mut Vec<Wish>) -> bool {
        let Held {
            shift, ctrl, alt, ..
        } = key.held;
        let step = if ctrl { Step::Word } else { Step::Character };
        let page = self.size.1.saturating_sub(2).max(1) as isize;
        let sign = key.sign.to_ascii_lowercase();
        match key.code {
            keys::LEFT | keys::RIGHT => self.walk(key.code == keys::RIGHT, step, shift),
            keys::UP if ctrl => self.scroll(-1),
            keys::DOWN if ctrl => self.scroll(1),
            keys::UP => self.go_rows(-1, shift),
            keys::DOWN => self.go_rows(1, shift),
            keys::PAGE_UP => self.go_rows(-page, shift),
            keys::PAGE_DOWN => self.go_rows(page, shift),
            keys::HOME if ctrl => self.go(Place::default(), shift),
            keys::END if ctrl => self.go(self.end(), shift),
            keys::HOME => self.go(self.home(), shift),
            keys::END => {
                let end = self.lines[self.cursor.line].len();
                self.go(Place::new(self.cursor.line, end), shift);
            }
            keys::BACKSPACE => {
                self.delete(false, step);
                return true;
            }
            keys::DELETE if !shift => {
                self.delete(true, step);
                return true;
            }
            keys::DELETE => return self.cut(wishes),
            keys::INSERT if shift => wishes.push(Wish::Paste),
            keys::ENTER | keys::KEYPAD_ENTER => {
                let start = self.marked().start;
                let line = &self.lines[start.line][..start.at];
                let indent = &line[..line.len() - line.trim_start().len()];
                self.insert(&format!("\n{indent}"));
                return true;
            }
            keys::TAB => {
                let marked = self.marked();
                match shift || marked.start.line != marked.end.line {
                    true => self.shift(shift),
                    false => {
                        let mut indent = self.indent();
                        if indent != "\t" {
                            let before = &self.lines[marked.start.line][..marked.start.at];
                            let column = width_from(before, 0);
                            indent.truncate(indent.len() - column % indent.len());
                        }
                        self.insert(&indent);
                    }
                }
                return true;
            }
            _ if ctrl && !alt => match sign {
                'a' => self.mark_all(),
                'c' if self.has_marked() => wishes.push(Wish::Copy(self.marked_text())),
                'x' => return self.cut(wishes),
                'v' => wishes.push(Wish::Paste),
                'z' if shift => return self.redo(),
                'z' => return self.undo(),
                'y' => return self.redo(),
                _ => {}
            },
            _ if alt || key.held.logo => {}
            _ => {
                let typed = std::str::from_utf8(key.typed.as_bytes()).unwrap_or("");
                // Other keys send what terminals expect of them.
                if !typed.is_empty() && !typed.contains(char::is_control) {
                    self.type_text(typed);
                    return true;
                }
            }
        }
        false
    }

    fn cut(&mut self, wishes: &mut Vec<Wish>) -> bool {
        if !self.has_marked() {
            return false;
        }
        wishes.push(Wish::Copy(self.marked_text()));
        self.insert("");
        true
    }
}

fn end_of(start: Place, text: &str) -> Place {
    match text.rsplit_once('\n') {
        Some((before, last)) => {
            let lines = before.matches('\n').count() + 1;
            Place::new(start.line + lines, last.len())
        }
        None => Place::new(start.line, start.at + text.len()),
    }
}

/// Where a line has some text. Capital letters matter only if the text has some.
fn find(line: &str, wanted: &str) -> Vec<Range<usize>> {
    if wanted.is_empty() {
        return Vec::new();
    }
    let is_exact = wanted.contains(char::is_uppercase);
    let mut found = Vec::new();
    let mut from = 0;
    let len_at = |at: usize| {
        let rest = &line[at..];
        if is_exact {
            return rest.starts_with(wanted).then_some(wanted.len());
        }
        let mut rest = rest.char_indices();
        for one in wanted.chars() {
            let (_, other) = rest.next()?;
            if one != other && !one.to_lowercase().eq(other.to_lowercase()) {
                return None;
            }
        }
        Some(rest.next().map_or(line.len() - at, |(end, _)| end))
    };
    for (at, _) in line.char_indices() {
        if at >= from
            && let Some(len) = len_at(at)
        {
            found.push(at..at + len);
            from = at + len;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(line: usize, at: usize) -> Place {
        Place::new(line, at)
    }

    fn press(document: &mut Document, code: u16, held: Held) -> Vec<Wish> {
        press_sign(document, code, ' ', held)
    }

    fn press_sign(document: &mut Document, code: u16, sign: char, held: Held) -> Vec<Wish> {
        let mut wishes = Vec::new();
        let key = Key {
            code,
            sign,
            typed: Default::default(),
            held,
            is_repeated: false,
        };
        document.key(&key, &mut wishes);
        wishes
    }

    const NONE: Held = Held {
        shift: false,
        ctrl: false,
        alt: false,
        logo: false,
    };
    const SHIFT: Held = Held {
        shift: true,
        ..NONE
    };
    const CTRL: Held = Held { ctrl: true, ..NONE };

    #[test]
    fn parts_are_replaced_and_come_back() {
        let mut document = Document::new("one\ntwo\nthree\n");
        document.replace(place(0, 1)..place(2, 2), "X\nY\nZ\nñ");
        assert_eq!(document.text(), "oX\nY\nZ\nñree\n");
        assert_eq!(document.cursor(), place(3, 2));
        document.replace(place(1, 0)..place(2, 1), "");
        assert_eq!(document.text(), "oX\n\nñree\n");
        assert!(document.undo() && document.undo() && !document.undo());
        assert_eq!(document.text(), "one\ntwo\nthree\n");
        assert!(document.redo() && document.redo() && !document.redo());
        assert_eq!(document.text(), "oX\n\nñree\n");
        // Whatever a program asks for is there.
        document.replace(place(2, 1)..place(90, 90), "end");
        assert_eq!(document.text(), "oX\n\nend");
    }

    #[test]
    fn words_are_undone_at_once() {
        let mut document = Document::new("");
        for part in ["a", "b", " ", "c", "d"] {
            document.type_text(part);
        }
        assert_eq!(document.text(), "ab cd");
        document.undo();
        assert_eq!(document.text(), "ab ");
        document.undo();
        assert_eq!(document.text(), "");
    }

    #[test]
    fn it_knows_whether_it_is_saved() {
        let mut document = Document::new("a");
        assert!(!document.is_changed());
        document.type_text("b");
        document.type_text("c");
        assert!(document.is_changed());
        document.undo();
        assert!(!document.is_changed());
        document.redo();
        document.set_saved();
        // What comes now is a new edit, and undoing it leads to what was saved.
        document.type_text("d");
        assert!(document.is_changed());
        document.undo();
        assert!(!document.is_changed());
        document.undo();
        document.type_text("x");
        document.type_text("y");
        document.undo();
        // What was saved cannot come back.
        assert!(document.is_changed());
    }

    #[test]
    fn long_lines_go_on_in_the_next_row() {
        assert_eq!(rows_of("", 10), [0..0]);
        assert_eq!(rows_of("one two three", 8), [0..8, 8..13]);
        assert_eq!(rows_of("abcdefghij", 4), [0..4, 4..8, 8..10]);
        assert_eq!(rows_of("ab       cd", 4), [0..9, 9..11]);
        assert_eq!(rows_of("a\tb", 4), [0..2, 2..3]);
        assert_eq!(rows_of("ññññ", 2), [0..4, 4..8]);
        let mut document = Document::new("one two three\nx\none two three");
        let rows = document.rows(8, 2);
        let shown: Vec<_> = rows.iter().map(|row| (row.line, row.part.start)).collect();
        assert_eq!(shown, [(0, 0), (0, 8), (1, 0)]);
        // The cursor goes through rows, and keeps its column.
        document.go(place(0, 11), false);
        press(&mut document, keys::DOWN, NONE);
        assert_eq!(document.cursor(), place(1, 1));
        press(&mut document, keys::DOWN, NONE);
        assert_eq!(document.cursor(), place(2, 3));
        press(&mut document, keys::DOWN, SHIFT);
        assert_eq!(document.marked(), place(2, 3)..place(2, 11));
        press(&mut document, keys::DOWN, NONE);
        assert_eq!(document.cursor(), place(2, 13));
    }

    #[test]
    fn the_cursor_can_be_seen() {
        let text = vec!["line"; 100].join("\n");
        let mut document = Document::new(&text);
        let top = |document: &mut Document| document.rows(20, 10)[0].line;
        assert_eq!(top(&mut document), 0);
        document.go(place(10, 0), false);
        assert_eq!(top(&mut document), 1);
        document.go(place(60, 0), false);
        assert_eq!(top(&mut document), 57);
        document.scroll(-30);
        assert_eq!(top(&mut document), 27);
        document.scroll(1000);
        assert_eq!(top(&mut document), 90);
        press(&mut document, keys::HOME, CTRL);
        assert_eq!(top(&mut document), 0);
        // A click finds what is there, and the end below the last line.
        assert_eq!(document.place_at(3, 2.4), place(3, 2));
        assert_eq!(document.place_at(3, 90.0), place(3, 4));
        document.scroll_to(98);
        assert_eq!(document.place_at(0, 0.0), place(90, 0));
        assert_eq!(document.place_at(12, 0.0), place(99, 4));
    }

    #[test]
    fn keys_do_what_people_expect() {
        let mut document = Document::new("fn a() {\n    b;\n}");
        document.go(place(1, 6), false);
        press(&mut document, keys::ENTER, NONE);
        assert_eq!(document.lines()[2], "    ");
        press(&mut document, keys::TAB, NONE);
        assert_eq!(document.lines()[2], "        ");
        press(&mut document, keys::TAB, SHIFT);
        assert_eq!(document.lines()[2], "    ");
        press(&mut document, keys::HOME, NONE);
        press(&mut document, keys::BACKSPACE, NONE);
        assert_eq!(document.text(), "fn a() {\n    b;    \n}");
        document.go(place(1, 5), false);
        press(&mut document, keys::HOME, NONE);
        assert_eq!(document.cursor(), place(1, 4));
        press(&mut document, keys::HOME, NONE);
        assert_eq!(document.cursor(), place(1, 0));
        press(&mut document, keys::LEFT, NONE);
        assert_eq!(document.cursor(), place(0, 8));
        press_sign(&mut document, 30, 'a', CTRL);
        press(&mut document, keys::TAB, NONE);
        assert_eq!(document.text(), "    fn a() {\n        b;    \n    }");
        let copied = press_sign(&mut document, 45, 'x', CTRL);
        assert_eq!(copied.len(), 1);
        assert_eq!(document.text(), "");
        press_sign(&mut document, 44, 'z', CTRL);
        press_sign(&mut document, 44, 'z', CTRL);
        assert_eq!(document.text(), "fn a() {\n    b;    \n}");
    }

    #[test]
    fn text_is_found_and_replaced() {
        let mut document = Document::new("Año año\nx ano\nAÑO");
        document.set_wanted("año");
        assert_eq!(document.found_in(0), [0..4, 5..9]);
        assert_eq!(document.count(), (3, None));
        assert!(document.find(true, true));
        assert_eq!(document.count(), (3, Some(1)));
        assert!(document.find(true, false) && document.find(true, false));
        assert_eq!(document.marked(), place(2, 0)..place(2, 4));
        assert!(document.find(true, false));
        assert_eq!(document.marked().start, place(0, 0));
        assert!(document.find(false, false));
        assert_eq!(document.marked().start, place(2, 0));
        document.replace_next("y");
        assert_eq!(document.text(), "Año año\nx ano\ny");
        assert_eq!(document.marked().start, place(0, 0));
        assert_eq!(document.replace_all("año-año"), 2);
        assert_eq!(document.text(), "año-año año-año\nx ano\ny");
        document.undo();
        assert_eq!(document.text(), "Año año\nx ano\ny");
        document.set_wanted("Año");
        assert_eq!(document.count().0, 1);
        document.set_wanted("nothing");
        assert!(!document.find(true, false));
        assert_eq!(document.replace_all("x"), 0);
    }

    #[test]
    fn colors_follow_the_text() {
        let mut document = Document::new("/* a\nb */ let\nlet");
        document.set_colors(Highlighter::new("rs"));
        assert_eq!(document.colors(2), [(3, Kind::Keyword)]);
        assert_eq!(document.colors(1)[0], (4, Kind::Comment));
        document.replace(place(1, 0)..place(1, 4), "");
        assert_eq!(document.colors(2), [(3, Kind::Comment)]);
        document.undo();
        assert_eq!(document.colors(2), [(3, Kind::Keyword)]);
    }

    #[test]
    fn anything_can_be_typed() {
        // Keys in an order that nobody would choose, with a check after each.
        let mut document = Document::new("añb\tc  d\n\nxx yy zz 漢字 end\n");
        let codes = [
            keys::LEFT,
            keys::RIGHT,
            keys::UP,
            keys::DOWN,
            keys::HOME,
            keys::END,
            keys::BACKSPACE,
            keys::DELETE,
            keys::ENTER,
            keys::TAB,
            keys::PAGE_UP,
            keys::PAGE_DOWN,
        ];
        let mut random = 7_u64;
        for step in 0..20_000 {
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let value = (random >> 33) as usize;
            let held = Held {
                shift: value & 1 != 0,
                ctrl: value & 6 == 6,
                ..NONE
            };
            match value >> 3 & 15 {
                12 => document.type_text("ñ "),
                13 => drop(document.undo()),
                14 => drop(document.redo()),
                15 => document.insert("a\n\tb"),
                code => drop(press(&mut document, codes[code], held)),
            }
            let rows = document.rows(2 + value % 9, 1 + value % 7);
            assert!(!rows.is_empty(), "step {step}");
            let cursor = document.cursor();
            assert_eq!(document.within(cursor), cursor, "step {step}");
        }
        while document.undo() {}
        assert_eq!(document.text(), "añb\tc  d\n\nxx yy zz 漢字 end\n");
    }
}
