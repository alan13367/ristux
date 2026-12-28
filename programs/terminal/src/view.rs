//! Draws the terminal, and only what has changed since the last time.

use ristux_drawing::{
    geometry::{Point, Rect},
    paint::Picture,
    text::{Fonts, Style},
};
use ristux_terminal::{CROSSED, Cell, ITALIC, Scheme, Shape, Terminal, UNDERLINED};

use crate::{boxes, marked::Marked};

pub const SCHEME: Scheme = Scheme {
    foreground: 0xdd_db_d5,
    bright: 0xff_ff_ff,
    background: 0x0f_15_17,
    palette: [
        0x26_31_34, 0xe0_5a_62, 0x7f_b8_5c, 0xdc_a5_50, 0x5b_9b_e8, 0xb4_7a_d9, 0x4d_b3_bd,
        0xcb_c9_c2, 0x6c_7a_7b, 0xf0_77_7e, 0x9b_d1_76, 0xf0_c0_6c, 0x7c_b3_f5, 0xcb_95_ec,
        0x6b_cd_d6, 0xff_ff_ff,
    ],
};
const MARKED: u32 = 0x5a_34_26;
const CURSOR: u32 = 0xf2_6b_3a;
/// Between the text and the edge of the window.
const EDGE: i32 = 6;
pub const SMALLEST_SIZE: f32 = 7.0;
pub const LARGEST_SIZE: f32 = 48.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mark {
    Nothing,
    Cursor(Shape),
    /// The window does not have the keyboard.
    Outline,
}

/// All that decides how a place looks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Look {
    character: char,
    style: Style,
    front: u32,
    back: u32,
    is_underlined: bool,
    is_crossed: bool,
    mark: Mark,
}

pub struct View {
    fonts: Fonts,
    pub size: f32,
    place: (i32, i32),
    /// From the top of a place to the line on which its character stands.
    base: i32,
    rows: usize,
    columns: usize,
    shown: Vec<Option<Look>>,
    /// The bar that shows how far back the user looks: from which pixel to which.
    bar: Option<(i32, i32)>,
}

/// The colors of the screen are never transparent.
const OPAQUE: u32 = 0xff00_0000;

impl View {
    pub fn new(mut fonts: Fonts, size: f32) -> Self {
        if let Err(error) = fonts.check(Style::Mono) {
            eprintln!("terminal: there is no text: {error}");
        }
        let mut view = Self {
            fonts,
            size,
            place: (1, 1),
            base: 0,
            rows: 1,
            columns: 2,
            shown: Vec::new(),
            bar: None,
        };
        view.set_text_size(size);
        view
    }

    /// Returns whether the characters have another size now.
    pub fn choose_font(&mut self, name: Option<&str>) -> bool {
        let is_new = self.fonts.choose(None, name);
        if is_new {
            self.set_text_size(self.size);
        }
        is_new
    }

    pub fn set_text_size(&mut self, size: f32) {
        self.size = size.clamp(SMALLEST_SIZE, LARGEST_SIZE);
        let metrics = self.fonts.metrics(Style::Mono, self.size);
        let height = (metrics.above + metrics.below + metrics.gap).round();
        self.place = (
            (metrics.width.round() as i32).max(4),
            (height as i32).max(8),
        );
        self.base = (metrics.above + metrics.gap / 2.0).round() as i32;
        self.shown.clear();
    }

    /// The size of a window with this many rows and columns.
    pub fn window_size(&self, (rows, columns): (i32, i32)) -> (i32, i32) {
        let (width, height) = self.place;
        (columns * width + 2 * EDGE, rows * height + 2 * EDGE)
    }

    /// How many rows and columns a window has room for.
    pub fn grid(&self, (width, height): (i32, i32)) -> (usize, usize) {
        let count = |size: i32, place: i32| ((size - 2 * EDGE) / place).max(1) as usize;
        let rows = count(height, self.place.1).min(1000);
        (rows, count(width, self.place.0).clamp(2, 2000))
    }

    /// Where a row is in the window, and its size.
    pub fn row(&self, number: usize, columns: usize) -> ((i32, i32), (i32, i32)) {
        let (width, height) = self.place;
        let place = (EDGE, EDGE + number as i32 * height);
        (place, (columns as i32 * width, height))
    }

    /// The column and the row at a place in the window. Also returns whether it is in the right
    /// half of the column.
    pub fn at(&self, (x, y): (f64, f64)) -> (usize, usize, bool) {
        let column = (x - f64::from(EDGE)).max(0.0) / f64::from(self.place.0);
        let row = (y - f64::from(EDGE)).max(0.0) / f64::from(self.place.1);
        let is_right = column.fract() >= 0.5 || column >= self.columns as f64;
        (
            (column as usize).min(self.columns - 1),
            (row as usize).min(self.rows - 1),
            is_right,
        )
    }

    /// Draws again what has changed, `back` lines before the end, and returns where that is.
    pub fn draw(
        &mut self,
        picture: &mut Picture,
        terminal: &Terminal,
        back: usize,
        marked: &Marked,
        has_focus: bool,
    ) -> Vec<Rect> {
        let mut changes = Vec::new();
        let (rows, columns) = (terminal.rows, terminal.columns);
        if self.shown.len() != rows * columns || (self.rows, self.columns) != (rows, columns) {
            (self.rows, self.columns) = (rows, columns);
            self.shown = vec![None; rows * columns];
            self.bar = None;
            picture.pixels.fill(OPAQUE | SCHEME.background);
            changes.push(picture.area());
        }
        let blank = Cell::default();
        let history = terminal.history();
        let first = terminal.gone - back as u64;
        let mut looks = vec![None; columns];
        for row in 0..rows {
            let line: &[Cell] = match back.checked_sub(row + 1) {
                Some(before) => &history[history.len() - 1 - before],
                None => &terminal.cells()[(row - back) * columns..][..columns],
            };
            let marked = marked.columns(first + row as u64);
            for (column, look) in looks.iter_mut().enumerate() {
                let cell = line.get(column).unwrap_or(&blank);
                *look = Some(Self::look(cell, marked.contains(&column)));
            }
            if let Some(cursor) = terminal.cursor().filter(|it| it.row + back == row)
                && let Some(Some(look)) = looks.get_mut(cursor.column)
            {
                look.mark = match has_focus {
                    true => Mark::Cursor(cursor.shape),
                    false => Mark::Outline,
                };
            }
            let shown = &mut self.shown[row * columns..][..columns];
            let differs = |column: &usize| shown[*column] != looks[*column];
            let Some(start) = (0..columns).find(differs) else {
                continue;
            };
            let end = (0..columns).rev().find(differs).unwrap_or(start) + 1;
            shown.copy_from_slice(&looks);
            changes.push(self.draw_row(picture, &looks, row, (start, end)));
        }
        self.draw_bar(picture, history.len(), back, &mut changes);
        changes
    }

    fn look(cell: &Cell, is_marked: bool) -> Look {
        let (front, back) = cell.colors_in(&SCHEME);
        let bold = cell.is_bold();
        Look {
            character: cell.character,
            style: match (bold, cell.has(ITALIC)) {
                (false, false) => Style::Mono,
                (true, false) => Style::MonoBold,
                (false, true) => Style::MonoItalic,
                (true, true) => Style::MonoBoldItalic,
            },
            front: OPAQUE | front,
            back: OPAQUE | if is_marked { MARKED } else { back },
            is_underlined: cell.has(UNDERLINED),
            is_crossed: cell.has(CROSSED),
            mark: Mark::Nothing,
        }
    }

    fn draw_row(
        &mut self,
        picture: &mut Picture,
        looks: &[Option<Look>],
        row: usize,
        (start, end): (usize, usize),
    ) -> Rect {
        let (width, height) = self.place;
        let left = |column: usize| EDGE + column as i32 * width;
        let top = EDGE + row as i32 * height;
        // Characters may stand out a little, and those with two columns do so a lot.
        let start = start.saturating_sub(2);
        let end = (end + 2).min(looks.len());
        let clip = Rect::new(left(start), top, left(end) - left(start), height);
        let area = |column: usize| Rect::new(left(column), top, width, height);
        let looks = |range: std::ops::Range<usize>| {
            range.filter_map(|column| Some((column, looks.get(column).copied()??)))
        };
        for (column, look) in looks(start..end) {
            fill(picture, clip, area(column), look.back);
            if look.mark == Mark::Cursor(Shape::Block) {
                fill(picture, clip, area(column), OPAQUE | CURSOR);
            }
        }
        for (column, look) in looks(start.saturating_sub(2)..end + 2) {
            let area = area(column);
            let is_covered = look.mark == Mark::Cursor(Shape::Block);
            let color = if is_covered { look.back } else { look.front };
            let is_empty = matches!(look.character, ' ' | '\0');
            if !is_empty && !boxes::draw(picture, clip, area, look.character, color) {
                self.draw_character(picture, clip, area, &look, color);
            }
            let thick = (height / 16).max(1);
            let line = |y: i32| Rect::new(area.x, area.y + y, width, thick);
            if look.is_underlined {
                fill(picture, clip, line(self.base + thick + 1), color);
            }
            if look.is_crossed {
                fill(picture, clip, line(self.base * 2 / 3), color);
            }
            let color = OPAQUE | CURSOR;
            match look.mark {
                Mark::Nothing | Mark::Cursor(Shape::Block) => {}
                Mark::Cursor(Shape::Underline) => {
                    fill(picture, clip, line(height - 2 * thick), color);
                }
                Mark::Cursor(Shape::Bar) => {
                    fill(picture, clip, Rect::new(area.x, area.y, 2, height), color);
                }
                Mark::Outline => {
                    let Rect { x, y, .. } = area;
                    for side in [
                        Rect::new(x, y, width, 1),
                        Rect::new(x, y + height - 1, width, 1),
                        Rect::new(x, y, 1, height),
                        Rect::new(x + width - 1, y, 1, height),
                    ] {
                        fill(picture, clip, side, color);
                    }
                }
            }
        }
        clip
    }

    fn draw_character(
        &mut self,
        picture: &mut Picture,
        clip: Rect,
        area: Rect,
        look: &Look,
        color: u32,
    ) {
        let place = (area.x, area.y + self.base);
        let font = (look.style, self.size);
        let fonts = &mut self.fonts;
        // One that our fonts have looks better than a picture that has to be small.
        let columns = ristux_terminal::columns(look.character);
        let similar = ristux_terminal::similar(look.character)
            .filter(|_| columns < 2 && !fonts.is_own(font.0, look.character));
        let character = similar.unwrap_or(look.character);
        let place = (place, area.width * columns.max(1) as i32);
        if !fonts.draw_character(picture, clip, font, character, place, color) {
            fonts.draw_character(picture, clip, font, '□', place, color);
        }
    }

    fn draw_bar(
        &mut self,
        picture: &mut Picture,
        lines: usize,
        back: usize,
        changes: &mut Vec<Rect>,
    ) {
        let height = picture.height;
        let bar = (back > 0).then(|| {
            let all = (lines + self.rows) as f32;
            let size = (height as f32 * self.rows as f32 / all).max(24.0) as i32;
            let room = (height - size) as f32;
            let top = (room * (lines - back) as f32 / lines as f32) as i32;
            (top, top + size)
        });
        // It is in the edge, where no text is.
        let column = Rect::new(picture.width - EDGE + 1, 0, EDGE - 2, height);
        if self.bar != bar {
            self.bar = bar;
            fill(picture, column, column, OPAQUE | SCHEME.background);
            if let Some((top, bottom)) = bar {
                let area = Rect::at(Point::new(column.x, top), (column.width, bottom - top));
                fill(picture, column, area, OPAQUE | SCHEME.palette[8]);
            }
            changes.push(column);
        }
    }
}

fn fill(picture: &mut Picture, clip: Rect, area: Rect, color: u32) {
    let clip = clip.intersection(picture.area());
    let Some(area) = clip.and_then(|clip| clip.intersection(area)) else {
        return;
    };
    for y in area.y..area.bottom() {
        let start = y as usize * picture.width as usize + area.x as usize;
        picture.pixels[start..start + area.width as usize].fill(color);
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use super::*;

    fn view() -> View {
        let directory = std::env::var_os("FONTS").unwrap_or_else(|| "/nowhere".into());
        View::new(Fonts::from_directory(directory), 15.0)
    }

    #[test]
    fn only_changes_are_drawn() {
        let mut view = view();
        let size = view.window_size((5, 20));
        assert_eq!(view.grid(size), (5, 20));
        let mut picture = Picture::new(size.0, size.1);
        let mut terminal = Terminal::new(5, 20);
        terminal.most_history = 10;
        let nothing = Marked::default();
        let changes = view.draw(&mut picture, &terminal, 0, &nothing, true);
        assert!(changes.contains(&picture.area()));
        assert_eq!(view.draw(&mut picture, &terminal, 0, &nothing, true), []);
        write!(terminal, "\x1b[3;5H\x1b[41mx").unwrap();
        // The line where the cursor was, and the one where it is.
        let changes = view.draw(&mut picture, &terminal, 0, &nothing, true);
        assert_eq!(changes.len(), 2);
        let (width, height) = view.place;
        let at = |picture: &Picture, column: i32, row: i32| {
            let y = EDGE + row * height + 1;
            picture.pixels[(y * picture.width + EDGE + column * width) as usize]
        };
        assert_eq!(at(&picture, 4, 2), OPAQUE | SCHEME.palette[1]);
        assert_eq!(at(&picture, 5, 2), OPAQUE | CURSOR);
        // Without the keyboard, the cursor is only a frame.
        view.draw(&mut picture, &terminal, 0, &nothing, false);
        let inside = (EDGE + 2 * height + 2) * picture.width + EDGE + 5 * width + 2;
        assert_eq!(picture.pixels[inside as usize], OPAQUE | SCHEME.background);
    }

    #[test]
    fn earlier_lines_can_be_seen() {
        let mut view = view();
        let size = view.window_size((3, 20));
        let mut picture = Picture::new(size.0, size.1);
        let mut terminal = Terminal::new(3, 20);
        terminal.most_history = 10;
        write!(terminal, "\x1b[44mblue\x1b[m\n1\n2\n3\n4").unwrap();
        for back in 0..=2 {
            view.draw(&mut picture, &terminal, back, &Marked::default(), true);
        }
        let pixel = picture.pixels[(EDGE * picture.width + EDGE) as usize];
        assert_eq!(pixel, OPAQUE | SCHEME.palette[4]);
        assert!(view.bar.is_some());
        let place = view.at((f64::from(size.0), -5.0));
        assert_eq!(place, (19, 0, true));
    }

    /// `PICTURE=FILE FONTS=DIRECTORY` writes a picture to look at.
    #[test]
    fn a_picture_to_look_at() {
        let Some(path) = std::env::var_os("PICTURE") else {
            return;
        };
        let mut view = view();
        let size = view.window_size((14, 64));
        let mut picture = Picture::new(size.0, size.1);
        let mut terminal = Terminal::new(14, 64);
        let text = "\x1b[1;32malice@ristux\x1b[m:\x1b[1;34m~/project\x1b[m$ cargo build\n\
            \x1b[1;32m   Compiling\x1b[m yawl v0.3.1 (/home/alice/project)\n\
            \x1b[1;33mwarning\x1b[m: unused variable: `größe` → \x1b[4;36msrc/main.rs:12\x1b[m\n\
            ╭────────────┬───────╮ ┏━━━┓ ╔═══╗ ▁▂▃▄▅▆▇█ ░▒▓ ▛▜▙▟\n\
            │ \x1b[3mitalic\x1b[m     │ \x1b[9mcrossed\x1b[m│ ┃ x ┃ ║ y ║ █▉▊▋▌▍▎▏ ▚▞\n\
            ├────────────┼───────┤ ┗━━━┛ ╚═══╝\n\
            ╰────────────┴───────╯ ✓ ✗ ● ○ ▶ … — “quotes” ñ á € 日本\n\
            \x1b[7mreversed\x1b[m \x1b[2mdim\x1b[m \x1b[31mred \x1b[91mred \x1b[35mpurple \
            \x1b[38;2;255;150;50mown\x1b[m \x1b[48;5;24m blue \x1b[m\n\
            if a != b && c >= 0 { x -> y; } // 0O 1lI\n$ ";
        terminal.write_str(text).unwrap();
        view.draw(&mut picture, &terminal, 0, &Marked::default(), true);
        let mut file = format!("P6 {} {} 255\n", size.0, size.1).into_bytes();
        let pixels = picture.pixels.iter();
        file.extend(pixels.flat_map(|pixel| [16, 8, 0].map(|by| (pixel >> by) as u8)));
        std::fs::write(path, file).unwrap();
    }
}
