//! Pages: a title, a text, and fields. One loop draws all of them and handles their keys.

use crate::screen::{
    ACCENT, BAD, FIELD, GOOD, GROUND, Key, PANEL, QUIET, Screen, Style, TEXT, WARNING, bold, style,
};
use ristux_language::{later, tr, translate};

/// The steps at the side.
pub const STEPS: [&str; 9] = [
    later!("Language"),
    later!("Keyboard"),
    later!("Time zone"),
    later!("This computer"),
    later!("Network"),
    later!("Disk"),
    later!("You"),
    later!("Summary"),
    later!("Installation"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mark {
    Good,
    Warning,
    Bad,
    None,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub mark: Mark,
    pub name: String,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub name: String,
    pub detail: String,
    /// Why it cannot be chosen.
    pub problem: Option<String>,
}

#[derive(Clone, Debug)]
pub enum Field {
    /// Something to read.
    Table(Vec<Row>),
    Choice {
        label: String,
        items: Vec<Item>,
        chosen: usize,
    },
    Text {
        label: String,
        value: String,
        /// Shown while nothing is typed.
        hint: String,
        is_secret: bool,
    },
}

impl Field {
    pub fn text(label: &str, value: &str, hint: &str) -> Self {
        Self::Text {
            label: label.to_owned(),
            value: value.to_owned(),
            hint: hint.to_owned(),
            is_secret: false,
        }
    }

    pub fn secret(label: &str, value: &str) -> Self {
        Self::Text {
            label: label.to_owned(),
            value: value.to_owned(),
            hint: String::new(),
            is_secret: true,
        }
    }

    fn can_have_focus(&self) -> bool {
        !matches!(self, Self::Table(_))
    }

    fn rows(&self) -> usize {
        match self {
            Self::Table(rows) => rows.len(),
            Self::Choice { label, items, .. } => {
                let details = items.iter().filter(|item| has_line(item)).count();
                items.len() + details + usize::from(!label.is_empty())
            }
            Self::Text { .. } => 2,
        }
    }
}

/// Whether something is written below the name of an item.
fn has_line(item: &Item) -> bool {
    !item.detail.is_empty() || item.problem.is_some()
}

#[derive(Default)]
pub struct Page {
    /// The place in `STEPS`.
    pub step: Option<usize>,
    pub title: String,
    pub text: String,
    pub fields: Vec<Field>,
    /// What the button to go on says.
    pub next: String,
    pub has_back: bool,
    /// What is wrong with the answers.
    pub problem: Option<String>,
}

impl Page {
    /// The text in a field.
    pub fn typed(&self, field: usize) -> &str {
        match self.fields.get(field) {
            Some(Field::Text { value, .. }) => value,
            _ => "",
        }
    }

    pub fn chosen(&self, field: usize) -> usize {
        match self.fields.get(field) {
            Some(Field::Choice { chosen, .. }) => *chosen,
            _ => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    /// The user has changed this field.
    Changed(usize),
    /// The user wants to go on. An answer sets `problem` to prevent it.
    Next,
    /// Some time has passed.
    Tick,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Direction {
    Next,
    Back,
}

/// What has the focus: a field, or a button.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Focus {
    Field(usize),
    Back,
    Next,
}

/// Shows a page until the user goes on or back. `react` hears of what happens, and may change
/// the page.
pub fn ask(
    screen: &mut Screen,
    page: &mut Page,
    mut react: impl FnMut(&mut Page, Event),
) -> Direction {
    const TICK_MS: u64 = 1000;
    let mut focus = first_focus(page);
    loop {
        draw(screen, page, focus);
        let Some(key) = screen.key(TICK_MS) else {
            react(page, Event::Tick);
            continue;
        };
        match handle(page, &mut focus, key) {
            Outcome::Nothing => {}
            Outcome::Changed(field) => {
                page.problem = None;
                react(page, Event::Changed(field));
            }
            Outcome::Back => return Direction::Back,
            Outcome::Next => {
                page.problem = None;
                react(page, Event::Next);
                if page.problem.is_none() {
                    return Direction::Next;
                }
            }
        }
    }
}

fn first_focus(page: &Page) -> Focus {
    let field = page.fields.iter().position(Field::can_have_focus);
    field.map_or(Focus::Next, Focus::Field)
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Nothing,
    Changed(usize),
    Next,
    Back,
}

fn handle(page: &mut Page, focus: &mut Focus, key: Key) -> Outcome {
    let mut order: Vec<Focus> = (0..page.fields.len())
        .filter(|field| page.fields[*field].can_have_focus())
        .map(Focus::Field)
        .collect();
    let last_field = order.last().copied();
    if page.has_back {
        order.push(Focus::Back);
    }
    order.push(Focus::Next);
    let at = order.iter().position(|it| it == focus).unwrap_or(0);
    let after = order[(at + 1) % order.len()];
    let before = order[(at + order.len() - 1) % order.len()];
    let is_button = matches!(focus, Focus::Back | Focus::Next);
    match key {
        Key::Escape if page.has_back => return Outcome::Back,
        Key::Tab => *focus = after,
        Key::BackTab => *focus = before,
        Key::Enter => match *focus {
            Focus::Back => return Outcome::Back,
            Focus::Next => return Outcome::Next,
            // Enter alone accepts one answer after the other.
            Focus::Field(_) if Some(*focus) == last_field => return Outcome::Next,
            Focus::Field(_) => *focus = after,
        },
        Key::Left | Key::Right if is_button => {
            let other = if *focus == Focus::Next && page.has_back {
                Focus::Back
            } else {
                Focus::Next
            };
            *focus = other;
        }
        Key::Up if is_button => {
            if let Some(field) = last_field {
                *focus = field;
            }
        }
        _ => {
            if let Focus::Field(field) = *focus {
                return edit(page, focus, field, key, (before, after));
            }
        }
    }
    Outcome::Nothing
}

fn edit(
    page: &mut Page,
    focus: &mut Focus,
    field: usize,
    key: Key,
    (before, after): (Focus, Focus),
) -> Outcome {
    match &mut page.fields[field] {
        Field::Choice { items, chosen, .. } => {
            /// How far the keys for pages go.
            const PAGE: usize = 10;
            let is_free = |index: &usize| items[*index].problem.is_none();
            let starts_with = |index: &usize, letter: char| {
                let first = items[*index].name.chars().next();
                first.is_some_and(|first| first.to_lowercase().eq(letter.to_lowercase()))
            };
            let new = match key {
                Key::Up => (0..*chosen).rev().find(is_free),
                Key::Down => (*chosen + 1..items.len()).find(is_free),
                Key::Home => (0..items.len()).find(is_free),
                Key::End => (0..items.len()).rev().find(is_free),
                Key::PageUp => {
                    let end = chosen.saturating_sub(PAGE);
                    let above = (0..=end).rev().find(is_free);
                    above.or_else(|| (0..items.len()).find(is_free))
                }
                Key::PageDown => {
                    let below = (*chosen + PAGE..items.len()).find(is_free);
                    below.or_else(|| (0..items.len()).rev().find(is_free))
                }
                // The next one with this letter, and after the last one the first again.
                Key::Char(letter) => {
                    let after = (*chosen + 1..items.len()).chain(0..*chosen);
                    let mut fitting = after.filter(is_free);
                    match fitting.find(|index| starts_with(index, letter)) {
                        Some(new) => Some(new),
                        None => return Outcome::Nothing,
                    }
                }
                _ => return Outcome::Nothing,
            };
            match new {
                Some(new) if new != *chosen => {
                    *chosen = new;
                    Outcome::Changed(field)
                }
                Some(_) => Outcome::Nothing,
                // At the ends, the arrows go on to what is above or below.
                None => {
                    if key == Key::Up && matches!(before, Focus::Field(_)) {
                        *focus = before;
                    } else if key == Key::Down {
                        *focus = after;
                    }
                    Outcome::Nothing
                }
            }
        }
        Field::Text { value, .. } => {
            match key {
                Key::Char(character) if value.chars().count() < 200 => value.push(character),
                Key::Backspace if !value.is_empty() => {
                    value.pop();
                }
                Key::Up if matches!(before, Focus::Field(_)) => {
                    *focus = before;
                    return Outcome::Nothing;
                }
                Key::Down => {
                    *focus = after;
                    return Outcome::Nothing;
                }
                _ => return Outcome::Nothing,
            }
            Outcome::Changed(field)
        }
        Field::Table(_) => Outcome::Nothing,
    }
}

/// Where the content of a page goes.
struct Area {
    top: usize,
    left: usize,
    width: usize,
    bottom: usize,
}

/// The frame around each page, with the steps at the side if there is room for them.
fn frame(screen: &mut Screen, step: Option<usize>) -> Area {
    const SIDE: usize = 26;
    const MOST: usize = 86;
    screen.clear();
    let has_side = step.is_some() && screen.columns >= SIDE + 74;
    let side = if has_side { SIDE } else { 0 };
    let width = (screen.columns - side).min(MOST);
    let height = screen.rows.min(40);
    let (top, left) = (
        (screen.rows - height) / 2,
        (screen.columns - side - width) / 2,
    );
    let ground = style(QUIET, GROUND);
    if has_side {
        screen.fill(top, left, height, side, ground);
        screen.text(top + 1, left + 2, "Ristux", bold(ACCENT, GROUND));
        for (index, name) in STEPS.iter().enumerate() {
            let (mark, look) = match step {
                Some(step) if index < step => ("✓", style(GOOD, GROUND)),
                Some(step) if index == step => ("▸", bold(TEXT, GROUND)),
                _ => (" ", ground),
            };
            screen.text(top + 4 + index * 2, left + 2, mark, look);
            screen.text(top + 4 + index * 2, left + 4, translate(name), look);
        }
    }
    let left = left + side;
    screen.fill(top, left, height, width, style(TEXT, PANEL));
    if !has_side && let Some(step) = step {
        let place = tr!("{} of {}", step + 1, STEPS.len());
        let column = left + width - place.len() - 3;
        screen.text(top + 1, column, &place, style(QUIET, PANEL));
    }
    Area {
        top: top + 1,
        left: left + 3,
        width: width - 6,
        bottom: top + height - 2,
    }
}

/// Breaks a text into lines at its spaces.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        lines.push(line);
    }
    lines
}

fn shorten(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let start: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{start}…")
}

fn draw(screen: &mut Screen, page: &Page, focus: Focus) {
    let area = frame(screen, page.step);
    let mut row = area.top;
    screen.text(row, area.left, &page.title, bold(ACCENT, PANEL));
    row += 2;
    for line in wrap(&page.text, area.width) {
        screen.text(row, area.left, &line, style(TEXT, PANEL));
        row += 1;
    }
    row += 1;

    // Small screens have no room for empty lines between the fields.
    let needed: usize = page.fields.iter().map(|field| field.rows() + 1).sum();
    let end = area.bottom - 3;
    let gap = usize::from(row + needed <= end + 1);
    for (index, field) in page.fields.iter().enumerate() {
        let has_focus = focus == Focus::Field(index);
        let later: usize = page.fields[index + 1..]
            .iter()
            .map(|field| field.rows() + gap)
            .sum();
        let room = end.saturating_sub(row + later);
        row = draw_field(screen, field, has_focus, row, &area, room) + gap;
    }

    if let Some(problem) = &page.problem {
        let lines = wrap(problem, area.width);
        let first = (area.bottom - 1).saturating_sub(lines.len());
        for (index, line) in lines.iter().enumerate() {
            screen.text(first + index, area.left, line, bold(BAD, PANEL));
        }
    }
    let mut column = area.left;
    let mut button = |text: &str, has_focus: bool| {
        let look = if has_focus {
            bold(GROUND, ACCENT)
        } else {
            style(TEXT, FIELD)
        };
        screen.text(area.bottom, column, &format!("  {text}  "), look);
        column += text.chars().count() + 6;
    };
    if page.has_back {
        button(tr!("Back"), focus == Focus::Back);
    }
    button(&page.next, focus == Focus::Next);
    let help = tr!("Tab ↑ ↓ move   Enter goes on");
    let help = match page.has_back {
        true => tr!("{}   Esc goes back", help),
        false => help.to_owned(),
    };
    let start = area.left + area.width - help.chars().count();
    if start > column {
        screen.text(area.bottom, start, &help, style(QUIET, PANEL));
    }
    screen.show();
}

fn draw_field(
    screen: &mut Screen,
    field: &Field,
    has_focus: bool,
    mut row: usize,
    area: &Area,
    room: usize,
) -> usize {
    let label_look = match has_focus {
        true => bold(TEXT, PANEL),
        false => style(QUIET, PANEL),
    };
    match field {
        Field::Table(rows) => {
            let hidden = rows.len().saturating_sub(room);
            let shown = rows.len() - if hidden > 0 { hidden + 1 } else { 0 };
            for line in &rows[..shown] {
                draw_row(screen, line, row, area);
                row += 1;
            }
            if hidden > 0 {
                let more = tr!("and {} more", hidden + 1);
                screen.text(row, area.left + 2, &more, style(QUIET, PANEL));
                row += 1;
            }
        }
        Field::Choice {
            label,
            items,
            chosen,
        } => {
            if !label.is_empty() {
                screen.text(row, area.left, label, label_look);
                row += 1;
            }
            let end = row + room.max(3) - usize::from(!label.is_empty());
            let height = |item: &Item| 1 + usize::from(has_line(item));
            // The first one shown is such that the chosen one still fits.
            let mut first = 0;
            while items[first..=*chosen].iter().map(height).sum::<usize>() > end - row {
                first += 1;
            }
            let top = row;
            let mut next = first;
            while let Some(item) = items.get(next)
                && row + height(item) <= end
            {
                draw_item(screen, item, next == *chosen, has_focus, row, area);
                row += height(item);
                next += 1;
            }
            // At the edge, whether there are others above and below.
            let mut arrow = |row: usize, arrow: &str, is_chosen: bool| {
                let back = if is_chosen && has_focus { FIELD } else { PANEL };
                screen.text(row, area.left + area.width - 2, arrow, bold(ACCENT, back));
            };
            if first > 0 {
                arrow(top, "↑", first == *chosen);
            }
            if next < items.len() {
                arrow(row - 1, "↓", next == *chosen + 1);
            }
        }
        Field::Text {
            label,
            value,
            hint,
            is_secret,
        } => {
            screen.text(row, area.left, label, label_look);
            row += 1;
            let back = if has_focus { FIELD } else { GROUND };
            let width = area.width.min(48);
            screen.fill(row, area.left, 1, width, style(TEXT, back));
            let shown: String = match is_secret {
                true => "•".repeat(value.chars().count()),
                false => value.clone(),
            };
            // The end is where typing goes on.
            let skipped = shown.chars().count().saturating_sub(width - 3);
            let shown: String = shown.chars().skip(skipped).collect();
            screen.text(row, area.left + 1, &shown, style(TEXT, back));
            if value.is_empty() {
                let hint = shorten(hint, width - 2);
                screen.text(row, area.left + 1, &hint, style(QUIET, back));
            }
            if has_focus {
                screen.put_cursor(row, area.left + 1 + shown.chars().count());
            }
            row += 1;
        }
    }
    row
}

fn draw_row(screen: &mut Screen, line: &Row, row: usize, area: &Area) {
    const NAMES: usize = 14;
    let (mark, color) = match line.mark {
        Mark::Good => ("✓", GOOD),
        Mark::Warning => ("!", WARNING),
        Mark::Bad => ("✗", BAD),
        Mark::None => (" ", TEXT),
    };
    screen.text(row, area.left, mark, bold(color, PANEL));
    screen.text(row, area.left + 2, &line.name, style(QUIET, PANEL));
    let detail = shorten(&line.detail, area.width - NAMES - 2);
    let look = if line.mark == Mark::Bad {
        style(BAD, PANEL)
    } else {
        style(TEXT, PANEL)
    };
    screen.text(row, area.left + 2 + NAMES, &detail, look);
}

fn draw_item(
    screen: &mut Screen,
    item: &Item,
    is_chosen: bool,
    has_focus: bool,
    row: usize,
    area: &Area,
) {
    let (look, below): (Style, Style) = match (is_chosen, has_focus, &item.problem) {
        (true, true, _) => (bold(ACCENT, FIELD), style(TEXT, FIELD)),
        (true, false, _) => (bold(TEXT, PANEL), style(QUIET, PANEL)),
        (false, _, None) => (style(TEXT, PANEL), style(QUIET, PANEL)),
        (false, _, Some(_)) => (style(QUIET, PANEL), style(QUIET, PANEL)),
    };
    let rows = 1 + usize::from(has_line(item));
    screen.fill(row, area.left, rows, area.width, look);
    let mark = if is_chosen { "●" } else { "○" };
    screen.text(row, area.left + 1, mark, look);
    let name = shorten(&item.name, area.width - 5);
    screen.text(row, area.left + 3, &name, look);
    if rows > 1 {
        let detail = item.problem.as_ref().unwrap_or(&item.detail);
        let detail = shorten(detail, area.width - 5);
        screen.text(row + 1, area.left + 3, &detail, below);
    }
}

/// Shows how far something is.
pub fn show_progress(
    screen: &mut Screen,
    step: usize,
    title: &str,
    what: &str,
    percent: u64,
    left: &str,
) {
    let area = frame(screen, Some(step));
    screen.text(area.top, area.left, title, bold(ACCENT, PANEL));
    screen.text(area.top + 3, area.left, what, style(TEXT, PANEL));
    let width = area.width - 6;
    let done = width * percent.min(100) as usize / 100;
    let row = area.top + 5;
    screen.fill(row, area.left, 1, width, style(TEXT, FIELD));
    screen.fill(row, area.left, 1, done, style(TEXT, ACCENT));
    screen.text(
        row,
        area.left + width + 2,
        &format!("{percent}%"),
        bold(TEXT, PANEL),
    );
    screen.text(row + 2, area.left, left, style(QUIET, PANEL));
    screen.show();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, problem: Option<&str>) -> Item {
        Item {
            name: name.to_owned(),
            detail: String::new(),
            problem: problem.map(str::to_owned),
        }
    }

    #[test]
    fn keys_move_and_change() {
        let mut page = Page {
            has_back: true,
            fields: vec![
                Field::Choice {
                    label: String::new(),
                    items: vec![item("a", None), item("b", Some("broken")), item("c", None)],
                    chosen: 0,
                },
                Field::text("Name", "", ""),
            ],
            ..Page::default()
        };
        let mut focus = first_focus(&page);
        assert_eq!(
            handle(&mut page, &mut focus, Key::Down),
            Outcome::Changed(0)
        );
        assert_eq!(page.chosen(0), 2, "the broken one is skipped");
        assert_eq!(handle(&mut page, &mut focus, Key::Down), Outcome::Nothing);
        assert_eq!(focus, Focus::Field(1));
        assert_eq!(
            handle(&mut page, &mut focus, Key::Char('é')),
            Outcome::Changed(1)
        );
        assert_eq!(page.typed(1), "é");
        assert_eq!(handle(&mut page, &mut focus, Key::Enter), Outcome::Next);
        handle(&mut page, &mut focus, Key::Tab);
        assert_eq!(focus, Focus::Back);
        handle(&mut page, &mut focus, Key::Right);
        assert_eq!(focus, Focus::Next);
        assert_eq!(handle(&mut page, &mut focus, Key::Escape), Outcome::Back);
    }

    #[test]
    fn letters_and_pages_move_in_lists() {
        let mut page = Page {
            fields: vec![Field::Choice {
                label: String::new(),
                items: (0..25)
                    .map(|index| item(["Alpha", "beta", "Gamma"][index % 3], None))
                    .collect(),
                chosen: 0,
            }],
            ..Page::default()
        };
        let mut focus = first_focus(&page);
        let mut press = |key| {
            handle(&mut page, &mut focus, key);
            page.chosen(0)
        };
        assert_eq!(press(Key::Char('B')), 1);
        assert_eq!(press(Key::Char('b')), 4);
        assert_eq!(press(Key::Char('x')), 4);
        assert_eq!(press(Key::PageDown), 14);
        assert_eq!(press(Key::PageDown), 24);
        assert_eq!(press(Key::Char('g')), 2, "it starts again at the top");
        assert_eq!(press(Key::PageUp), 0);
        assert_eq!(press(Key::End), 24);
    }

    #[test]
    fn lines_break_at_spaces() {
        assert_eq!(wrap("one two three", 8), ["one two", "three"]);
        assert_eq!(wrap("a\n\nb", 8), ["a", "", "b"]);
    }
}
