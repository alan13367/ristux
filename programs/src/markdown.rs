//! Shows Markdown in a terminal.

use std::mem;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use ristux_highlight as highlight;

use crate::format::width_of;

/// How something looks, as numbers for the terminal.
pub const PLAIN: &str = "";
const BOLD: &str = "1";
const ITALIC: &str = "3";
const STRUCK: &str = "9";
const CODE: &str = "36";
const LINK: &str = "4;34";
const DIM: &str = "2";
const FIRST_HEADING: &str = "1;4;35";
const HEADING: &str = "1;35";
const LOWER_HEADING: &str = "1";

/// Columns get no narrower than this.
const NARROWEST: usize = 6;

/// A piece of a line that looks the same everywhere.
#[derive(Clone, Debug, PartialEq)]
struct Piece {
    text: String,
    /// Several can hold at the same time.
    style: String,
}

type Line = Vec<Piece>;

pub struct Settings {
    pub width: usize,
    pub has_colors: bool,
}

/// What comes before the lines of a block that is in others.
struct Outer {
    /// For its first line. Nothing after that.
    first: Option<String>,
    rest: String,
}

#[derive(Default)]
struct Table {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<Line>>,
}

struct Writer {
    settings: Settings,
    output: String,
    outer: Vec<Outer>,
    /// The next numbers of the lists around, or none for those with dots.
    lists: Vec<Option<u64>>,
    /// Text that waits for its paragraph to end.
    line: Line,
    styles: Vec<&'static str>,
    link: Option<(String, String)>,
    code: Option<(String, String)>,
    table: Option<Table>,
    needs_gap: bool,
}

/// The text as it goes to a terminal, with a line feed after each line.
pub fn show(text: &str, settings: Settings) -> String {
    let mut writer = Writer {
        settings,
        output: String::new(),
        outer: Vec::new(),
        lists: Vec::new(),
        line: Line::new(),
        styles: Vec::new(),
        link: None,
        code: None,
        table: None,
        needs_gap: false,
    };
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for event in Parser::new_ext(text, options) {
        writer.take(event);
    }
    writer.output
}

/// Text with a style, if there are any colours.
pub fn paint(text: &str, style: &str, has_colors: bool) -> String {
    match has_colors && !style.is_empty() && !text.is_empty() {
        true => format!("\x1b[{style}m{text}\x1b[m"),
        false => text.into(),
    }
}

impl Writer {
    fn take(&mut self, event: Event) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => match &mut self.code {
                Some((_, code)) => code.push_str(&text),
                None => self.add(&text, PLAIN),
            },
            Event::Code(text) => self.add(&text, CODE),
            Event::SoftBreak => self.add(" ", PLAIN),
            Event::HardBreak => self.add("\n", PLAIN),
            Event::Rule => {
                self.gap();
                let line = "─".repeat(self.room().min(72));
                self.write(vec![piece(&line, DIM)]);
                self.needs_gap = true;
            }
            Event::TaskListMarker(is_done) => {
                self.add(if is_done { "☑ " } else { "☐ " }, PLAIN);
            }
            Event::InlineHtml(html) if html.starts_with("<br") => self.add("\n", PLAIN),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => self.gap(),
            Tag::Heading { level, .. } => {
                self.gap();
                self.styles.push(match level {
                    HeadingLevel::H1 => FIRST_HEADING,
                    HeadingLevel::H2 => HEADING,
                    _ => LOWER_HEADING,
                });
            }
            Tag::BlockQuote(_) => {
                self.gap();
                let mark = paint("│ ", DIM, self.settings.has_colors);
                self.outer.push(Outer {
                    first: None,
                    rest: mark,
                });
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                self.gap();
                let language = match kind {
                    CodeBlockKind::Fenced(info) => info.split([' ', ',']).next().map(String::from),
                    CodeBlockKind::Indented => None,
                };
                self.code = Some((language.unwrap_or_default(), String::new()));
            }
            Tag::List(first) => {
                self.flush();
                if self.lists.is_empty() {
                    self.gap();
                }
                self.lists.push(first);
            }
            Tag::Item => {
                let mark = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        *number += 1;
                        format!("{:>2}. ", *number - 1)
                    }
                    _ => String::from("  • "),
                };
                let rest = " ".repeat(width_of(&mark));
                self.outer.push(Outer {
                    first: Some(mark),
                    rest,
                });
            }
            Tag::Emphasis => self.styles.push(ITALIC),
            Tag::Strong => self.styles.push(BOLD),
            Tag::Strikethrough => self.styles.push(STRUCK),
            Tag::Link { dest_url, .. } => self.link = Some((dest_url.into(), String::new())),
            Tag::Image { .. } => self.add("[", PLAIN),
            Tag::Table(alignments) => {
                self.gap();
                self.table = Some(Table {
                    alignments,
                    rows: Vec::new(),
                });
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.rows.push(Vec::new());
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                self.needs_gap = true;
            }
            TagEnd::Heading(_) => {
                self.flush();
                self.styles.pop();
                self.needs_gap = true;
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.outer.pop();
                self.needs_gap = true;
            }
            TagEnd::CodeBlock => {
                let (language, code) = self.code.take().unwrap_or_default();
                for line in highlight::lines(&language, &code) {
                    let mut pieces = vec![piece("    ", PLAIN)];
                    pieces.extend(line.iter().map(|(text, style)| piece(text, style)));
                    self.write(pieces);
                }
                self.needs_gap = true;
            }
            TagEnd::List(_) => {
                self.lists.pop();
                self.needs_gap = self.lists.is_empty();
            }
            TagEnd::Item => {
                self.flush();
                // One without text still has its mark.
                if self.outer.last().is_some_and(|outer| outer.first.is_some()) {
                    self.write(Line::new());
                }
                self.outer.pop();
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link => {
                if let Some((address, text)) = self.link.take()
                    && address.contains("://")
                    && address != text
                {
                    self.add(&format!(" ({address})"), DIM);
                }
            }
            TagEnd::Image => self.add("]", PLAIN),
            TagEnd::TableCell => {
                let cell = mem::take(&mut self.line);
                let rows = self.table.as_mut().and_then(|table| table.rows.last_mut());
                if let Some(row) = rows {
                    row.push(cell);
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.write_table(table);
                }
                self.needs_gap = true;
            }
            _ => {}
        }
    }

    fn add(&mut self, text: &str, style: &str) {
        let is_link = self.link.is_some();
        if let Some((_, shown)) = &mut self.link {
            shown.push_str(text);
        }
        let link = if is_link { LINK } else { PLAIN };
        let styles = self.styles.iter().copied().chain([link, style]);
        let styles: Vec<_> = styles.filter(|style| !style.is_empty()).collect();
        self.line.push(piece(text, &styles.join(";")));
    }

    /// An empty line between two blocks.
    fn gap(&mut self) {
        // The first block of an item begins next to its mark.
        let is_first = self.outer.last().is_some_and(|outer| outer.first.is_some());
        if mem::take(&mut self.needs_gap) && !is_first {
            self.write(Line::new());
        }
    }

    fn room(&self) -> usize {
        let outer = self.outer.iter();
        let used: usize = outer.map(|outer| visible_width(&outer.rest)).sum();
        self.settings.width.saturating_sub(used).max(20)
    }

    /// Ends a paragraph.
    fn flush(&mut self) {
        let line = mem::take(&mut self.line);
        if line.iter().all(|piece| piece.text.is_empty()) {
            return;
        }
        for line in wrap(&line, self.room()) {
            self.write(line);
        }
    }

    fn write(&mut self, line: Line) {
        for outer in &mut self.outer {
            let mark = outer.first.take();
            self.output += mark.as_ref().unwrap_or(&outer.rest);
        }
        for piece in line {
            self.output += &paint(&piece.text, &piece.style, self.settings.has_colors);
        }
        let end = self.output.trim_end_matches(' ').len();
        self.output.truncate(end);
        self.output.push('\n');
    }

    fn write_table(&mut self, table: Table) {
        let columns = table.rows.iter().map(Vec::len).max().unwrap_or(0);
        if columns == 0 {
            return;
        }
        let mut widths = vec![0; columns];
        for row in &table.rows {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(line_width(cell));
            }
        }
        // Three characters are between two columns.
        shrink(&mut widths, self.room().saturating_sub(3 * (columns - 1)));
        for (index, row) in table.rows.iter().enumerate() {
            let cells: Vec<Vec<Line>> = widths
                .iter()
                .enumerate()
                .map(|(column, width)| {
                    row.get(column)
                        .map_or(Vec::new(), |cell| wrap(cell, *width))
                })
                .collect();
            let height = cells.iter().map(Vec::len).max().unwrap_or(0).max(1);
            for part in 0..height {
                let mut line = Line::new();
                for (column, width) in widths.iter().enumerate() {
                    if column > 0 {
                        line.push(piece(" │ ", DIM));
                    }
                    let mut cell = cells[column].get(part).cloned().unwrap_or_default();
                    if index == 0 {
                        cell.iter_mut()
                            .for_each(|piece| piece.style = join(BOLD, &piece.style));
                    }
                    let gap = width.saturating_sub(line_width(&cell));
                    let left = match table.alignments.get(column) {
                        Some(Alignment::Right) => gap,
                        Some(Alignment::Center) => gap / 2,
                        _ => 0,
                    };
                    line.push(piece(&" ".repeat(left), PLAIN));
                    line.extend(cell);
                    line.push(piece(&" ".repeat(gap - left), PLAIN));
                }
                self.write(line);
            }
            if index == 0 {
                let parts: Vec<_> = widths.iter().map(|width| "─".repeat(*width)).collect();
                self.write(vec![piece(&parts.join("─┼─"), DIM)]);
            }
        }
    }
}

fn piece(text: &str, style: &str) -> Piece {
    Piece {
        text: text.into(),
        style: style.into(),
    }
}

fn join(first: &str, second: &str) -> String {
    match second.is_empty() {
        true => first.into(),
        false => format!("{first};{second}"),
    }
}

fn line_width(line: &[Piece]) -> usize {
    line.iter().map(|piece| width_of(&piece.text)).sum()
}

/// Without what sets colours.
fn visible_width(text: &str) -> usize {
    let mut parts = text.split('\x1b');
    let first = parts.next().map_or(0, width_of);
    first
        + parts
            .map(|part| width_of(part.split_once('m').map_or("", |part| part.1)))
            .sum::<usize>()
}

/// Makes the widest columns narrower until all fit.
fn shrink(widths: &mut [usize], room: usize) {
    loop {
        let total: usize = widths.iter().sum();
        let widest = widths.iter().copied().max().unwrap_or(0);
        if total <= room || widest <= NARROWEST {
            return;
        }
        let next = widths.iter().copied().filter(|width| *width < widest).max();
        let count = widths.iter().filter(|width| **width == widest).count();
        // Down to the next one, or as far as is needed.
        let target = widest.saturating_sub((total - room).div_ceil(count));
        let target = target.max(next.unwrap_or(0)).max(NARROWEST);
        for width in widths.iter_mut().filter(|width| **width == widest) {
            *width = target;
        }
    }
}

/// Breaks a line at spaces, and words that are too long anywhere.
fn wrap(line: &[Piece], room: usize) -> Vec<Line> {
    let mut lines = vec![Line::new()];
    let mut used = 0;
    // A word can have several pieces.
    let mut word = Line::new();
    let mut space = None;
    let mut finish = |word: &mut Line, space: &mut Option<Piece>, lines: &mut Vec<Line>| {
        if word.is_empty() {
            return;
        }
        let width = line_width(word);
        let gap = usize::from(space.is_some() && used > 0);
        if used > 0 && used + gap + width > room {
            lines.push(Line::new());
            used = 0;
        } else if gap > 0 {
            lines
                .last_mut()
                .into_iter()
                .for_each(|line| line.extend(space.clone()));
            used += 1;
        }
        *space = None;
        for piece in word.drain(..) {
            let mut rest = piece.text.as_str();
            while used + width_of(rest) > room {
                let mut end = 0;
                for (at, char) in rest.char_indices() {
                    if used + width_of(&rest[..at + char.len_utf8()]) > room {
                        break;
                    }
                    end = at + char.len_utf8();
                }
                if end == 0 && used == 0 {
                    break;
                }
                let start = self::piece(&rest[..end], &piece.style);
                lines
                    .last_mut()
                    .into_iter()
                    .for_each(|line| line.push(start.clone()));
                lines.push(Line::new());
                used = 0;
                rest = &rest[end..];
            }
            used += width_of(rest);
            let rest = self::piece(rest, &piece.style);
            lines
                .last_mut()
                .into_iter()
                .for_each(|line| line.push(rest.clone()));
        }
        if width == 0 {
            used = 0;
        }
    };
    for part in line {
        for text in part.text.split_inclusive([' ', '\n']) {
            let (text, end) = match text.strip_suffix([' ', '\n']) {
                Some(start) => (start, text.chars().last()),
                None => (text, None),
            };
            if !text.is_empty() {
                word.push(piece(text, &part.style));
            }
            match end {
                Some(' ') => {
                    finish(&mut word, &mut space, &mut lines);
                    space.get_or_insert_with(|| piece(" ", &part.style));
                }
                Some(_) => {
                    finish(&mut word, &mut space, &mut lines);
                    // This makes the next word begin a new line.
                    word.push(piece("", PLAIN));
                    lines.push(Line::new());
                    finish(&mut word, &mut None, &mut lines);
                }
                None => {}
            }
        }
    }
    finish(&mut word, &mut space, &mut lines);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str, width: usize) -> String {
        let has_colors = false;
        show(text, Settings { width, has_colors })
    }

    #[test]
    fn paragraphs_and_lists() {
        let text = "# Title\n\nSome *words* that\nare `long` enough.\n\n- one\n- two\n  more of it\n  \
                    1. inner\n\n> quoted text\n\n---\n[a](http://b.c) <http://d.e> [here](x.md)\n";
        let expected = "Title\n\nSome words that are\nlong enough.\n\n  • one\n  • two more of it\n     \
                        1. inner\n\n│ quoted text\n\n────────────────────\n\na (http://b.c)\nhttp://d.e here\n";
        assert_eq!(plain(text, 20), expected);
    }

    #[test]
    fn code_and_tables() {
        let text = "```sh\nls  -l\n\n  x\n```\n\n| a | number |\n| --- | ---: |\n| `x y` | 1 |\n| long text here | 22 |\n";
        let expected = "    ls  -l\n\n      x\n\na              │ number\n───────────────┼───────\nx y            │      1\nlong text here │     22\n";
        assert_eq!(plain(text, 40), expected);
        let narrow = plain(text, 22);
        assert!(narrow.lines().all(|line| width_of(line) <= 22), "{narrow}");
        assert!(narrow.contains("long text"), "{narrow}");
    }

    #[test]
    fn long_words_and_breaks() {
        assert_eq!(
            plain("abcdefghijklmnopqrstuvwxyz", 20),
            "abcdefghijklmnopqrst\nuvwxyz\n"
        );
        assert_eq!(plain("one  \ntwo\\\nthree", 20), "one\ntwo\nthree\n");
        assert_eq!(plain("- \n- x\n", 20), "  •\n  • x\n");
    }

    #[test]
    fn colors() {
        let has_colors = true;
        let shown = show(
            "a **b `c`**\n",
            Settings {
                width: 80,
                has_colors,
            },
        );
        assert_eq!(shown, "a \x1b[1mb\x1b[m\x1b[1m \x1b[m\x1b[1;36mc\x1b[m\n");
    }
}
