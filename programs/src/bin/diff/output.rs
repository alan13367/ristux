//! The ways to write down what is different.

use std::io::{self, Write};

use ristux_programs::{format::width_of, regex::Regex};

use crate::compare::Change;

#[derive(Clone, Copy, PartialEq)]
pub enum Style {
    Normal,
    Unified(usize),
    Context(usize),
    SideBySide,
    /// Commands for `ed`, from the last change to the first.
    Ed,
    Rcs,
    /// What the user described with formats.
    Own,
}

pub struct Format {
    /// How to write old, new, and unchanged lines.
    pub lines: [Vec<u8>; 3],
    /// The same for groups of lines, and for those that were changed.
    pub groups: [Option<Vec<u8>>; 4],
    pub style: Style,
    pub width: usize,
    pub tab_size: usize,
    pub expands_tabs: bool,
    pub initial_tab: bool,
    pub left_column: bool,
    pub hides_common: bool,
    pub hides_blanks: bool,
    /// Says before each group how many lines it has on both sides, for `sdiff`.
    pub is_for_merging: bool,
    pub has_color: bool,
    /// Says which lines begin a function.
    pub heading: Option<Regex>,
}

/// A file as lines, which keep their ends. Only the last one can be without.
pub struct Text<'a> {
    pub name: Vec<u8>,
    pub lines: Vec<&'a [u8]>,
}

const RED: &str = "31";
const GREEN: &str = "32";
const CYAN: &str = "36";
const BOLD: &str = "1";

pub struct Printer<'a, W> {
    pub out: W,
    pub format: &'a Format,
    pub old: &'a Text<'a>,
    pub new: &'a Text<'a>,
}

impl<W: Write> Printer<'_, W> {
    /// Writes the changes. The flag of each one says whether it can be left out.
    pub fn print(&mut self, changes: &[(Change, bool)]) -> io::Result<()> {
        match self.format.style {
            Style::Normal => changes
                .iter()
                .filter(|(_, is_ignored)| !is_ignored)
                .try_for_each(|(change, _)| self.normal(change)),
            Style::SideBySide => self.side_by_side(changes),
            Style::Ed => {
                let wanted = changes.iter().rev().filter(|(_, is_ignored)| !is_ignored);
                wanted
                    .into_iter()
                    .try_for_each(|(change, _)| self.ed(change))
            }
            Style::Rcs => {
                for (change, _) in changes.iter().filter(|(_, is_ignored)| !is_ignored) {
                    if change.removed > 0 {
                        writeln!(self.out, "d{} {}", change.old + 1, change.removed)?;
                    }
                    if change.added > 0 {
                        let after = change.old + change.removed;
                        writeln!(self.out, "a{after} {}", change.added)?;
                        for line in &self.new.lines[change.new..change.new + change.added] {
                            self.out.write_all(line)?;
                        }
                    }
                }
                Ok(())
            }
            Style::Own => self.own(changes),
            Style::Unified(context) | Style::Context(context) => {
                let is_unified = matches!(self.format.style, Style::Unified(_));
                let (old, new) = match is_unified {
                    true => ("--- ", "+++ "),
                    false => ("*** ", "--- "),
                };
                for (sign, name) in [(old, &self.old.name), (new, &self.new.name)] {
                    self.colored(BOLD, &[sign.as_bytes(), name].concat())?;
                }
                for hunk in hunks(changes, context) {
                    match is_unified {
                        true => self.unified(hunk, context)?,
                        false => self.context(hunk, context)?,
                    }
                }
                Ok(())
            }
        }
    }

    /// Writes a line of its own, with a color if there should be some.
    fn colored(&mut self, color: &str, text: &[u8]) -> io::Result<()> {
        if self.format.has_color {
            write!(self.out, "\x1b[{color}m")?;
            self.out.write_all(text)?;
            return self.out.write_all(b"\x1b[0m\n");
        }
        self.out.write_all(text)?;
        self.out.write_all(b"\n")
    }

    /// Writes a line of a file after a sign.
    fn line(&mut self, color: &str, sign: &str, line: &[u8]) -> io::Result<()> {
        let (text, is_whole) = match line.strip_suffix(b"\n") {
            Some(text) => (text, true),
            None => (line, false),
        };
        let has_color = self.format.has_color && !color.is_empty();
        if has_color {
            write!(self.out, "\x1b[{color}m")?;
        }
        if self.format.hides_blanks && text.is_empty() {
            self.out.write_all(sign.trim_end().as_bytes())?;
        } else if self.format.initial_tab && !sign.is_empty() {
            self.out.write_all(sign.trim_end().as_bytes())?;
            self.out.write_all(b"\t")?;
        } else {
            self.out.write_all(sign.as_bytes())?;
        }
        if self.format.expands_tabs {
            let mut column = 0;
            for byte in text {
                match byte {
                    b'\t' => {
                        let count = self.format.tab_size - column % self.format.tab_size;
                        write!(self.out, "{:count$}", "")?;
                        column += count;
                    }
                    byte => {
                        self.out.write_all(&[*byte])?;
                        column += usize::from(*byte & 0xc0 != 0x80);
                    }
                }
            }
        } else {
            self.out.write_all(text)?;
        }
        if has_color {
            self.out.write_all(b"\x1b[0m")?;
        }
        self.out.write_all(match is_whole {
            true => b"\n".as_slice(),
            false => b"\n\\ No newline at end of file\n",
        })
    }

    fn ed(&mut self, change: &Change) -> io::Result<()> {
        let last = change.old + change.removed;
        let range = match change.removed {
            0 | 1 => last.to_string(),
            _ => format!("{},{last}", change.old + 1),
        };
        let letter = match (change.removed, change.added) {
            (0, _) => 'a',
            (_, 0) => 'd',
            _ => 'c',
        };
        writeln!(self.out, "{range}{letter}")?;
        let mut is_open = change.added > 0;
        for line in &self.new.lines[change.new..change.new + change.added] {
            if !is_open {
                writeln!(self.out, "a")?;
                is_open = true;
            }
            let text = line.strip_suffix(b"\n").unwrap_or(line);
            // A dot alone would end the text.
            if text == b"." {
                self.out.write_all(b"..\n.\ns/.//\n")?;
                is_open = false;
                continue;
            }
            self.out.write_all(text)?;
            self.out.write_all(b"\n")?;
        }
        if is_open {
            writeln!(self.out, ".")?;
        }
        Ok(())
    }

    fn own(&mut self, changes: &[(Change, bool)]) -> io::Result<()> {
        let (mut old, mut new) = (0, 0);
        for (change, _) in changes {
            let common = change.old - old;
            self.group(2, (old, common), (new, common))?;
            let kind = match (change.removed, change.added) {
                (_, 0) => 0,
                (0, _) => 1,
                _ => 3,
            };
            self.group(
                kind,
                (change.old, change.removed),
                (change.new, change.added),
            )?;
            (old, new) = (change.old + change.removed, change.new + change.added);
        }
        let (old_len, new_len) = (self.old.lines.len() - old, self.new.lines.len() - new);
        self.group(2, (old, old_len), (new, new_len))
    }

    /// Writes one group, whose lines are given by their start and their number.
    fn group(&mut self, kind: usize, old: (usize, usize), new: (usize, usize)) -> io::Result<()> {
        if old.1 == 0 && new.1 == 0 {
            return Ok(());
        }
        let format = self.format;
        let usual = |kind| -> &[u8] {
            match (&format.groups[kind], kind) {
                (Some(group), _) => group,
                (None, 0) => b"%<",
                (None, 1) => b"%>",
                (None, _) => b"%=",
            }
        };
        let group = match (kind, &format.groups[3]) {
            (3, None) => [usual(0), usual(1)].concat(),
            _ => usual(kind).to_vec(),
        };
        let mut rest = group.as_slice();
        while let Some((byte, after)) = rest.split_first() {
            rest = after;
            if *byte != b'%' {
                self.out.write_all(&[*byte])?;
                continue;
            }
            let (kind, start, len) = match rest.first() {
                Some(b'<') => (0, old.0, old.1),
                Some(b'>') => (1, new.0, new.1),
                Some(b'=') => (2, old.0, old.1),
                _ => {
                    let number = |letter: u8| {
                        let (start, len) = match letter.is_ascii_uppercase() {
                            true => new,
                            false => old,
                        };
                        Some(match letter.to_ascii_lowercase() {
                            b'e' => start,
                            b'f' => start + 1,
                            b'l' => start + len,
                            b'm' => start + len + 1,
                            b'n' => len,
                            _ => return None,
                        })
                    };
                    rest = self.directive(rest, number)?;
                    continue;
                }
            };
            rest = &rest[1..];
            let lines = match kind {
                1 => &self.new.lines,
                _ => &self.old.lines,
            };
            for (index, line) in lines[start..start + len].iter().enumerate() {
                let text = line.strip_suffix(b"\n").unwrap_or(line);
                let mut rest = format.lines[kind].as_slice();
                while let Some((byte, after)) = rest.split_first() {
                    rest = after;
                    match (byte, rest.first()) {
                        (b'%', Some(b'l')) => self.out.write_all(text)?,
                        (b'%', Some(b'L')) => self.out.write_all(line)?,
                        (b'%', _) => {
                            let number = |letter| (letter == b'n').then_some(start + index + 1);
                            rest = self.directive(rest, number)?;
                            continue;
                        }
                        _ => {
                            self.out.write_all(&[*byte])?;
                            continue;
                        }
                    }
                    rest = &rest[1..];
                }
            }
        }
        Ok(())
    }

    /// Writes what `%%`, `%c'x'`, or a number such as `%5dn` stands for. Gives the rest.
    fn directive<'f>(
        &mut self,
        text: &'f [u8],
        number: impl Fn(u8) -> Option<usize>,
    ) -> io::Result<&'f [u8]> {
        match text {
            [b'%', rest @ ..] => {
                self.out.write_all(b"%")?;
                return Ok(rest);
            }
            [b'c', b'\'', b'\\', rest @ ..] => {
                let end = rest.iter().position(|byte| *byte == b'\'').unwrap_or(0);
                let digits = String::from_utf8_lossy(&rest[..end]);
                let byte = u8::from_str_radix(&digits, 8).unwrap_or(b'\\');
                self.out.write_all(&[byte])?;
                return Ok(rest.get(end + 1..).unwrap_or_default());
            }
            [b'c', b'\'', byte, b'\'', rest @ ..] => {
                self.out.write_all(&[*byte])?;
                return Ok(rest);
            }
            _ => {}
        }
        let is_left = text.starts_with(b"-");
        let has_zeros = text.starts_with(b"0");
        let digits = text
            .iter()
            .position(|byte| !b"-'0123456789".contains(byte))
            .unwrap_or(text.len());
        let width: usize = String::from_utf8_lossy(&text[usize::from(is_left)..digits])
            .parse()
            .unwrap_or(0);
        let found = match &text[digits..] {
            [base @ (b'd' | b'o' | b'x' | b'X'), letter, rest @ ..] => {
                number(*letter).map(|number| (*base, number, rest))
            }
            _ => None,
        };
        let Some((base, number, rest)) = found else {
            self.out.write_all(b"%")?;
            return Ok(text);
        };
        let number = match base {
            b'o' => format!("{number:o}"),
            b'x' => format!("{number:x}"),
            b'X' => format!("{number:X}"),
            _ => number.to_string(),
        };
        match (is_left, has_zeros) {
            (true, _) => write!(self.out, "{number:<width$}")?,
            (_, true) => write!(self.out, "{number:0>width$}")?,
            _ => write!(self.out, "{number:>width$}")?,
        }
        Ok(rest)
    }

    fn normal(&mut self, change: &Change) -> io::Result<()> {
        let range = |start: usize, len: usize| match len {
            0 => start.to_string(),
            1 => (start + 1).to_string(),
            _ => format!("{},{}", start + 1, start + len),
        };
        let letter = match (change.removed, change.added) {
            (0, _) => 'a',
            (_, 0) => 'd',
            _ => 'c',
        };
        let old = range(change.old, change.removed);
        let head = format!("{old}{letter}{}", range(change.new, change.added));
        self.colored(CYAN, head.as_bytes())?;
        for line in &self.old.lines[change.old..change.old + change.removed] {
            self.line(RED, "< ", line)?;
        }
        if letter == 'c' {
            self.out.write_all(b"---\n")?;
        }
        for line in &self.new.lines[change.new..change.new + change.added] {
            self.line(GREEN, "> ", line)?;
        }
        Ok(())
    }

    /// The last line before a place that begins a function.
    fn heading(&self, start: usize) -> Vec<u8> {
        let Some(regex) = &self.format.heading else {
            return Vec::new();
        };
        let mut lines = self.old.lines[..start].iter().rev();
        let is_heading = |line: &&&[u8]| {
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            regex.find_at(line, 0).is_some()
        };
        let Some(line) = lines.find(is_heading) else {
            return Vec::new();
        };
        let line = line.trim_ascii_start();
        let line = &line[..line.len().min(40)];
        [b" ", line.trim_ascii_end()].concat()
    }

    fn unified(&mut self, hunk: &[(Change, bool)], context: usize) -> io::Result<()> {
        let (old, new) = self.ranges(hunk, context);
        let range = |range: &std::ops::Range<usize>| match range.len() {
            0 => format!("{},0", range.start),
            1 => (range.start + 1).to_string(),
            len => format!("{},{len}", range.start + 1),
        };
        let place = format!("@@ -{} +{} @@", range(&old), range(&new));
        let heading = self.heading(old.start);
        if self.format.has_color {
            write!(self.out, "\x1b[{CYAN}m{place}\x1b[0m")?;
        } else {
            self.out.write_all(place.as_bytes())?;
        }
        self.out.write_all(&heading)?;
        self.out.write_all(b"\n")?;
        let mut at = old.start;
        for (change, _) in hunk {
            for line in &self.old.lines[at..change.old] {
                self.line("", " ", line)?;
            }
            at = change.old + change.removed;
            for line in &self.old.lines[change.old..at] {
                self.line(RED, "-", line)?;
            }
            for line in &self.new.lines[change.new..change.new + change.added] {
                self.line(GREEN, "+", line)?;
            }
        }
        for line in &self.old.lines[at..old.end] {
            self.line("", " ", line)?;
        }
        Ok(())
    }

    fn context(&mut self, hunk: &[(Change, bool)], context: usize) -> io::Result<()> {
        let (old, new) = self.ranges(hunk, context);
        let range = |range: &std::ops::Range<usize>| match range.len() {
            0 | 1 => range.end.to_string(),
            _ => format!("{},{}", range.start + 1, range.end),
        };
        self.out.write_all(b"***************")?;
        let heading = self.heading(old.start);
        self.out.write_all(&heading)?;
        self.out.write_all(b"\n")?;
        let sides = [
            (format!("*** {} ****", range(&old)), old, self.old, true),
            (format!("--- {} ----", range(&new)), new, self.new, false),
        ];
        for (head, range, text, is_old) in sides {
            self.colored(CYAN, head.as_bytes())?;
            let own = |change: &Change| match is_old {
                true => (change.old, change.removed),
                false => (change.new, change.added),
            };
            // A side without changes would only repeat the other one.
            if hunk.iter().all(|(change, _)| own(change).1 == 0) {
                continue;
            }
            let color = if is_old { RED } else { GREEN };
            let mut at = range.start;
            for (change, _) in hunk {
                let (start, len) = own(change);
                for line in &text.lines[at..start] {
                    self.line(color, "  ", line)?;
                }
                let sign = match (change.removed, change.added, is_old) {
                    (0, ..) => "+ ",
                    (_, 0, _) => "- ",
                    _ => "! ",
                };
                at = start + len;
                for line in &text.lines[start..at] {
                    self.line(color, sign, line)?;
                }
            }
            for line in &text.lines[at..range.end] {
                self.line(color, "  ", line)?;
            }
        }
        Ok(())
    }

    /// The lines of both files that a group of changes is shown with.
    fn ranges(
        &self,
        hunk: &[(Change, bool)],
        context: usize,
    ) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
        let (first, last) = (&hunk[0].0, &hunk[hunk.len() - 1].0);
        let before = first.old.min(context);
        let after = (self.old.lines.len() - last.old - last.removed).min(context);
        (
            first.old - before..last.old + last.removed + after,
            first.new - before..last.new + last.added + after,
        )
    }

    fn side_by_side(&mut self, changes: &[(Change, bool)]) -> io::Result<()> {
        let tab = if self.format.expands_tabs {
            1
        } else {
            self.format.tab_size
        };
        let width = self.format.width;
        // Both sides have the same width, and the right one begins at a tab.
        let gap = tab + 3;
        let middle = (width >> 1) + (gap >> 1) + (width & gap & 1);
        let middle = middle - middle % tab;
        let half = middle.saturating_sub(3).min(width.saturating_sub(middle));
        let columns = Columns {
            half,
            right: if half > 0 { middle } else { width },
        };
        let (mut old, mut new) = (0, 0);
        let end = Change {
            old: self.old.lines.len(),
            new: self.new.lines.len(),
            removed: 0,
            added: 0,
        };
        // Changes that do not count are shown as if both sides were the same there.
        let changes = changes.iter().filter(|(_, is_ignored)| !is_ignored);
        for (change, _) in changes.chain([&(end, false)]) {
            if self.format.is_for_merging && (old < change.old || new < change.new) {
                writeln!(self.out, "i{},{}", change.old - old, change.new - new)?;
            }
            if !self.format.hides_common {
                while old < change.old || new < change.new {
                    let left = (old < change.old).then(|| self.old.lines[old]);
                    let right = (new < change.new).then(|| self.new.lines[new]);
                    match (left, right) {
                        (Some(_), Some(_)) if !self.format.left_column => {
                            self.pair(left, ' ', right, &columns)?;
                        }
                        (Some(_), _) => self.pair(left, '(', None, &columns)?,
                        _ => self.pair(None, ')', right, &columns)?,
                    }
                    old += 1;
                    new += 1;
                }
            }
            (old, new) = (change.old + change.removed, change.new + change.added);
            if self.format.is_for_merging && change.removed + change.added > 0 {
                writeln!(self.out, "c{},{}", change.removed, change.added)?;
            }
            for at in 0..change.removed.max(change.added) {
                let left = (at < change.removed).then(|| self.old.lines[change.old + at]);
                let right = (at < change.added).then(|| self.new.lines[change.new + at]);
                let sign = match (left, right) {
                    (Some(_), Some(_)) => '|',
                    (Some(_), None) => '<',
                    _ => '>',
                };
                self.pair(left, sign, right, &columns)?;
            }
        }
        Ok(())
    }

    fn pair(
        &mut self,
        left: Option<&[u8]>,
        mut sign: char,
        right: Option<&[u8]>,
        columns: &Columns,
    ) -> io::Result<()> {
        let is_whole = |line: Option<&[u8]>| line.is_some_and(|line| line.ends_with(b"\n"));
        let mut column = 0;
        if let Some(left) = left {
            column = self.half(left, 0, columns.half)?;
        }
        if sign != ' ' {
            column = self.fill(column, (columns.half + columns.right - 1) / 2)? + 1;
            if sign == '|' && is_whole(left) != is_whole(right) {
                sign = if is_whole(left) { '/' } else { '\\' };
            }
            write!(self.out, "{sign}")?;
        }
        if let Some(right) = right
            && right != b"\n"
        {
            column = self.fill(column, columns.right)?;
            self.half(right, column, columns.half)?;
        }
        if is_whole(left) || is_whole(right) {
            self.out.write_all(b"\n")?;
        }
        Ok(())
    }

    /// Moves from one column to another, with tabs where they fit.
    fn fill(&mut self, mut from: usize, to: usize) -> io::Result<usize> {
        if !self.format.expands_tabs {
            loop {
                let next = from + self.format.tab_size - from % self.format.tab_size;
                if next > to {
                    break;
                }
                self.out.write_all(b"\t")?;
                from = next;
            }
        }
        write!(self.out, "{:1$}", "", to.saturating_sub(from))?;
        Ok(to.max(from))
    }

    /// Writes as much of a line as fits, and gives the column where it ends.
    fn half(&mut self, line: &[u8], start: usize, width: usize) -> io::Result<usize> {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        // Where the line is, and how far it was written.
        let (mut column, mut written) = (0, 0);
        let mut rest = line;
        while let Some(first) = rest.first() {
            // All bytes of a character stay together.
            let is_more = |byte: &&u8| **byte & 0xc0 == 0x80;
            let len = 1 + rest[1..].iter().take_while(is_more).count();
            let (char, others) = rest.split_at(len);
            rest = others;
            match first {
                b'\t' => {
                    column += self.format.tab_size - column % self.format.tab_size;
                    if column < width {
                        self.fill(start + written, start + column)?;
                        written = column;
                    }
                }
                b'\r' => {
                    // What follows is written over the line.
                    self.out.write_all(b"\r")?;
                    self.fill(0, start)?;
                    (column, written) = (0, 0);
                }
                _ => {
                    let char_width = str::from_utf8(char).map_or(1, width_of);
                    column += char_width;
                    if column <= width {
                        self.out.write_all(char)?;
                        written = column;
                    }
                }
            }
        }
        Ok(start + written)
    }
}

struct Columns {
    half: usize,
    right: usize,
}

/// Groups changes whose surroundings touch, and leaves out groups that nobody wants to see.
fn hunks(changes: &[(Change, bool)], context: usize) -> impl Iterator<Item = &[(Change, bool)]> {
    let is_near = move |left: &(Change, bool), right: &(Change, bool)| {
        let distance = right.0.old - left.0.old - left.0.removed;
        match right.1 {
            true => distance < context,
            false => distance <= context.saturating_mul(2),
        }
    };
    let groups = changes.chunk_by(is_near);
    groups.filter(|group| group.iter().any(|(_, is_ignored)| !is_ignored))
}
