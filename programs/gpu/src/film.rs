//! Draws a picture of a film in another size, and from brightness and two colors to red, green, and
//! blue.

use std::{io::Result, sync::Arc, time::Duration};

use ristux_drawing::{
    geometry::Rect,
    pixels::{Place, Tiles},
};

use crate::{
    Buffer, Device,
    commands::{self, COMMANDS, Commands, ENTRY, Format, LEN, PROGRAMS, STATES, VERTEX, VERTICES},
    shaders::{self, Code},
};

const LIMIT: Duration = Duration::from_secs(1);

/// Which red, green, and blue the numbers of a film mean
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Colors {
    /// As H.264 numbers them (`matrix_coefficients`)
    pub matrix: u8,
    /// Whether 0 is black and 255 white, and not 16 and 235
    pub is_full_range: bool,
}

impl Colors {
    /// Factors for brightness, blue, and red, and what is added, for each of red, green, and blue
    pub fn factors(self) -> [[f32; 4]; 3] {
        let (red, blue) = match self.matrix {
            4..=6 => (0.299, 0.114),
            9 | 10 => (0.2627, 0.0593),
            _ => (0.2126, 0.0722),
        };
        let green = 1.0 - red - blue;
        let (bright, color, black) = match self.is_full_range {
            true => (1.0, 1.0, 0.0),
            false => (255.0 / 219.0, 255.0 / 224.0, 16.0 / 255.0),
        };
        let (from_red, from_blue) = (2.0 * (1.0 - red) * color, 2.0 * (1.0 - blue) * color);
        let rows = [
            [0.0, from_red],
            [-from_blue * blue / green, -from_red * red / green],
            [from_blue, 0.0],
        ];
        const MIDDLE: f32 = 128.0 / 255.0;
        rows.map(|[u, v]| [bright, u, v, -black * bright - (u + v) * MIDDLE])
    }
}

/// Where the pixels of a film are, in tiles
#[derive(Clone, Copy, Debug)]
pub struct Film {
    pub address: u64,
    /// Bytes from one row to the next
    pub row: u32,
    /// How many rows come before those for the colors
    pub rows: u32,
    /// The first pixel that is shown, and how many there are
    pub start: (u32, u32),
    pub size: (u32, u32),
    pub colors: Colors,
}

pub struct FilmPainter {
    device: Arc<Device>,
    frame: Buffer,
    /// What the program is for that is there now
    colors: Option<Colors>,
}

fn put(words: &mut [u32], at: usize, codes: &[Code]) {
    let bytes = codes.as_flattened().as_chunks::<4>().0;
    for (word, bytes) in words[at / 4..].iter_mut().zip(bytes) {
        *word = u32::from_le_bytes(*bytes);
    }
}

impl FilmPainter {
    pub fn new(device: &Arc<Device>) -> Result<Self> {
        let mut frame = device.buffer(LEN)?;
        let states = commands::states();
        frame.words_mut()[STATES / 4..][..states.len()].copy_from_slice(&states);
        Ok(Self {
            device: Arc::clone(device),
            frame,
            colors: None,
        })
    }

    /// Draws all that is shown of the film into this area. Returns when it is there.
    pub fn draw(&mut self, film: &Film, target: Place, size: (i32, i32), area: Rect) -> Result<()> {
        let base = self.frame.address;
        let words = self.frame.words_mut();
        if self.colors != Some(film.colors) {
            put(words, PROGRAMS, &shaders::film(film.colors.factors()));
            self.colors = Some(film.colors);
        }
        // Nothing comes from beyond the edges of what is shown.
        let shown = [film.start.0 + film.size.0, film.start.1 + film.size.1];
        let [width, height] = shown.map(|it| it as i32);
        let place = |rows: u32| Place {
            address: film.address + u64::from(film.row) * u64::from(rows),
            row: film.row,
            tiles: Tiles::Y,
            is_shared: false,
        };
        let half = ((width + 1) / 2, (height + 1) / 2);
        let pictures = [
            commands::describe(target, size, true),
            commands::describe_as(place(0), (width, height), Format::Bright),
            commands::describe_as(place(film.rows), half, Format::Colors),
        ];
        for (index, picture) in pictures.iter().enumerate() {
            words[index * ENTRY / 4..][..picture.len()].copy_from_slice(picture);
        }
        let list = pictures.len() * ENTRY;
        for index in 0..pictures.len() {
            words[list / 4 + index] = (index * ENTRY) as u32;
        }

        // The place in the film for the middle of each pixel
        let scale = [
            film.size.0 as f32 / area.width as f32,
            film.size.1 as f32 / area.height as f32,
        ];
        let from = |start: u32, area: i32, scale: f32| start as f32 + (0.5 - area as f32) * scale;
        let numbers = [
            scale[0],
            scale[1],
            from(film.start.0, area.x, scale[0]),
            from(film.start.1, area.y, scale[1]),
        ];
        let corners = [
            (area.right(), area.bottom()),
            (area.x, area.bottom()),
            (area.x, area.y),
        ];
        let vertices = words[VERTICES / 4..].chunks_exact_mut(VERTEX / 4);
        for (vertex, (x, y)) in vertices.zip(corners) {
            vertex.fill(0);
            (vertex[0], vertex[1]) = ((x as f32).to_bits(), (y as f32).to_bits());
            for (word, number) in vertex[2..].iter_mut().zip(numbers) {
                *word = number.to_bits();
            }
        }

        let mut all = Commands::default();
        all.begin(base, size, corners.len());
        all.use_program(PROGRAMS);
        all.smooth();
        all.mix(false);
        all.use_pictures(list);
        all.draw(0, 1);
        all.end(base);
        words[COMMANDS / 4..][..all.0.len()].copy_from_slice(&all.0);
        let result = self.device.run(base + COMMANDS as u64, LIMIT);
        if result.is_err() {
            // The next picture gets another chance.
            self.device.renew()?;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn black_white_and_red_are_right() {
        for (matrix, red) in [(1, [63, 102, 240]), (6, [81, 90, 240])] {
            let colors = Colors {
                matrix,
                is_full_range: false,
            };
            let of = |film: [i32; 3]| {
                colors.factors().map(|[y, u, v, more]| {
                    let [a, b, c] = film.map(|it| it as f32 / 255.0);
                    let sum = a * y + b * u + c * v + more;
                    (sum.clamp(0.0, 1.0) * 255.0).round() as i32
                })
            };
            assert_eq!(of([16, 128, 128]), [0, 0, 0]);
            assert_eq!(of([235, 128, 128]), [255, 255, 255]);
            let [r, g, b] = of(red);
            assert!(r >= 253 && g <= 2 && b <= 2, "{r} {g} {b}");
        }
    }
}
