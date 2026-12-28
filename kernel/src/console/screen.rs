//! Shows a grid of characters, in the pixels of a framebuffer or in the text memory of VGA.

use alloc::{format, string::String, vec, vec::Vec};

use super::font::Font;
use crate::{
    drivers::{framebuffer::Surface, vga},
    multiboot::FramebufferInfo,
};
use ristux_terminal::{CROSSED, Cell, Cursor, Shape, UNDERLINED};

enum Output {
    Pixels {
        surface: Surface,
        font: Font,
        /// The first pixel of the text, which is in the middle.
        left: usize,
        top: usize,
    },
    Text,
}

/// A place, and the cursor if it is there.
type Look = (Cell, Option<Shape>);

pub struct Screen {
    output: Output,
    rows: usize,
    columns: usize,
    /// What to draw, and what is on the screen.
    next: Vec<Look>,
    shown: Vec<Option<Look>>,
}

impl Screen {
    pub fn new(info: Option<&FramebufferInfo>) -> Self {
        Self::on(info.and_then(Surface::new))
    }

    /// The same for a surface, or for the text of VGA without one.
    pub fn on(surface: Option<Surface>) -> Self {
        let (output, rows, columns) = match surface {
            Some(surface) => {
                surface.clear();
                let font = Font::for_screen(surface.width, surface.height);
                let columns = surface.width / font.width;
                let rows = surface.height / font.height;
                let output = Output::Pixels {
                    left: surface.width % font.width / 2,
                    top: surface.height % font.height / 2,
                    surface,
                    font,
                };
                (output, rows, columns)
            }
            None => (Output::Text, vga::ROWS, vga::COLUMNS),
        };
        Self {
            output,
            rows,
            columns,
            next: Vec::with_capacity(rows * columns),
            shown: vec![None; rows * columns],
        }
    }

    pub fn size(&self) -> (usize, usize) {
        (self.rows, self.columns)
    }

    pub fn pixels(&self) -> (usize, usize) {
        match &self.output {
            Output::Pixels { surface, .. } => (surface.width, surface.height),
            Output::Text => (0, 0),
        }
    }

    pub fn surface(&self) -> Option<Surface> {
        match &self.output {
            Output::Pixels { surface, .. } => Some(*surface),
            Output::Text => None,
        }
    }

    /// The next call of `draw_row` draws everything, because something else was on the screen.
    pub fn forget(&mut self) {
        self.shown.fill(None);
    }

    pub fn description(&self) -> String {
        match &self.output {
            Output::Pixels { surface, font, .. } => format!(
                "Console: {}x{} pixels with {} bits, {}x{} characters of {}x{}.",
                surface.width,
                surface.height,
                surface.bits_per_pixel(),
                self.columns,
                self.rows,
                font.width,
                font.height
            ),
            Output::Text => String::from("No linear framebuffer; the console uses VGA text mode."),
        }
    }

    /// Whether pixels can be read back, if there are any. Only before something is drawn.
    pub fn self_test(&self) -> Option<bool> {
        match &self.output {
            Output::Pixels { surface, .. } => Some(surface.self_test()),
            Output::Text => None,
        }
    }

    /// Takes over what the next calls of `draw_row` show.
    pub fn prepare(&mut self, cells: &[Cell], cursor: Option<Cursor>) {
        self.next.clear();
        self.next.extend(cells.iter().map(|cell| (*cell, None)));
        if let Some(cursor) = cursor {
            let place = self.next.get_mut(cursor.row * self.columns + cursor.column);
            if let Some(place) = place {
                place.1 = Some(cursor.shape);
            }
        }
        if let Output::Text = self.output {
            vga::show_cursor(cursor.map(|cursor| cursor.row * self.columns + cursor.column));
        }
    }

    pub fn draw_row(&mut self, row: usize) {
        for column in 0..self.columns {
            let index = row * self.columns + column;
            let Some(look) = self.next.get(index).copied() else {
                return;
            };
            if self.shown[index] == Some(look) {
                continue;
            }
            self.shown[index] = Some(look);
            let (cell, cursor) = look;
            let character = if cell.is_tail() { ' ' } else { cell.character };
            match &self.output {
                Output::Text => vga::put(index, character, cell.colors()),
                Output::Pixels {
                    surface,
                    font,
                    left,
                    top,
                } => {
                    let place = (left + column * font.width, top + row * font.height);
                    draw(surface, font, place, character, &cell, cursor);
                }
            }
        }
    }
}

fn draw(
    surface: &Surface,
    font: &Font,
    (left, top): (usize, usize),
    character: char,
    cell: &Cell,
    cursor: Option<Shape>,
) {
    let (front, back) = cell.colors();
    let colors = match cursor {
        Some(Shape::Block) => [front, back],
        _ => [back, front],
    };
    // Lines get thicker with the letters.
    let thickness = font.height / 16;
    let full = u32::MAX >> (32 - font.width);
    let bar = full & !(full >> (2 * thickness));
    for (y, mut bits) in font.rows(character).enumerate() {
        let from_bottom = font.height - 1 - y;
        let is_line = cell.has(UNDERLINED) && (thickness..2 * thickness).contains(&from_bottom)
            || cell.has(CROSSED) && (0..thickness).contains(&y.wrapping_sub(font.height / 2))
            || cursor == Some(Shape::Underline) && from_bottom < 2 * thickness;
        if is_line {
            bits = full;
        }
        if cursor == Some(Shape::Bar) {
            bits |= bar;
        }
        surface.draw_row(left, top + y, font.width, bits, colors);
    }
}

/// Shows the last lines of a text in the memory of VGA.
pub fn show_early(text: &str) {
    let skipped = text.lines().count().saturating_sub(vga::ROWS);
    let mut lines = text.lines().skip(skipped);
    for row in 0..vga::ROWS {
        let mut characters = lines.next().unwrap_or("").chars();
        for column in 0..vga::COLUMNS {
            let character = characters.next().unwrap_or(' ');
            vga::put(row * vga::COLUMNS + column, character, (0xaaaaaa, 0));
        }
    }
}
