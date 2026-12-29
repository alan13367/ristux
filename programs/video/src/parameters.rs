//! What a stream in H.264 says about all of its pictures, and about many of them: chapter 7.3.2 of
//! the recommendation H.264 of the ITU, whose names are in brackets.

use crate::{Problem, Result, bits::Bits};

/// How much each part of a block is rounded, by rows
#[derive(Clone, Debug, PartialEq)]
pub struct Rounding {
    /// For Y, Cb, and Cr inside of a picture, and the same between pictures
    pub small: [[u8; 16]; 6],
    pub large: [[u8; 64]; 2],
}

/// What a stream says about one of these lists
#[derive(Clone, Debug, PartialEq)]
enum Choice {
    /// Nothing: see `Rounding::new`
    Missing,
    Usual,
    /// In the order of the stream
    Own(Vec<u8>),
}

const SMALL_INSIDE: [u8; 16] = [
    6, 13, 13, 20, 20, 20, 28, 28, 28, 28, 32, 32, 32, 37, 37, 42,
];
const SMALL_BETWEEN: [u8; 16] = [
    10, 14, 14, 20, 20, 20, 24, 24, 24, 24, 27, 27, 27, 30, 30, 34,
];
const LARGE_INSIDE: [u8; 64] = [
    6, 10, 10, 13, 11, 13, 16, 16, 16, 16, 18, 18, 18, 18, 18, 23, 23, 23, 23, 23, 23, 25, 25, 25,
    25, 25, 25, 25, 27, 27, 27, 27, 27, 27, 27, 27, 29, 29, 29, 29, 29, 29, 29, 31, 31, 31, 31, 31,
    31, 33, 33, 33, 33, 33, 36, 36, 36, 36, 38, 38, 38, 40, 40, 42,
];
const LARGE_BETWEEN: [u8; 64] = [
    9, 13, 13, 15, 13, 15, 17, 17, 17, 17, 19, 19, 19, 19, 19, 21, 21, 21, 21, 21, 21, 22, 22, 22,
    22, 22, 22, 22, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 27, 27, 27, 27, 27,
    27, 28, 28, 28, 28, 28, 30, 30, 30, 30, 32, 32, 32, 33, 33, 35,
];

/// Puts values into rows that come in the order of diagonals, back and forth.
fn by_rows<const LEN: usize>(values: &[u8]) -> [u8; LEN] {
    let side = LEN.isqrt();
    let mut rows = [16; LEN];
    let mut values = values.iter();
    for diagonal in 0..2 * side - 1 {
        for step in 0..=diagonal {
            // Even ones go up.
            let (x, y) = match diagonal % 2 {
                0 => (step, diagonal - step),
                _ => (diagonal - step, step),
            };
            if x < side
                && y < side
                && let Some(value) = values.next()
            {
                rows[y * side + x] = *value;
            }
        }
    }
    rows
}

impl Rounding {
    /// Without any lists, everything is rounded in the same way. What is missing in a stream is
    /// that of the list before, and of `before` for the first of each kind.
    fn new(choices: Option<&[Choice]>, before: Option<&Self>) -> Self {
        let mut all = before.cloned().unwrap_or(Self {
            small: [[16; 16]; 6],
            large: [[16; 64]; 2],
        });
        let Some(choices) = choices else {
            return all;
        };
        for index in 0..6 {
            let usual = [SMALL_INSIDE, SMALL_BETWEEN][index / 3];
            all.small[index] = match choices.get(index) {
                Some(Choice::Own(values)) => by_rows(values),
                Some(Choice::Usual) => by_rows(&usual),
                _ if index % 3 != 0 => all.small[index - 1],
                _ if before.is_some() => all.small[index],
                _ => by_rows(&usual),
            };
        }
        for index in 0..2 {
            let usual = [LARGE_INSIDE, LARGE_BETWEEN][index];
            all.large[index] = match choices.get(6 + index) {
                Some(Choice::Own(values)) => by_rows(values),
                Some(Choice::Usual) => by_rows(&usual),
                _ if before.is_some() => all.large[index],
                _ => by_rows(&usual),
            };
        }
        all
    }
}

fn read_choices(bits: &mut Bits, count: usize) -> Result<Vec<Choice>> {
    let mut choices = Vec::new();
    for index in 0..count {
        if !bits.flag()? {
            choices.push(Choice::Missing);
            continue;
        }
        let len = if index < 6 { 16 } else { 64 };
        let (mut last, mut next) = (8_i32, 8_i32);
        let mut values = Vec::with_capacity(len);
        let mut is_usual = false;
        for at in 0..len {
            if next != 0 {
                next = (last + bits.signed()?).rem_euclid(256);
                is_usual = at == 0 && next == 0;
            }
            if next != 0 {
                last = next;
            }
            values.push(last as u8);
        }
        choices.push(if is_usual {
            Choice::Usual
        } else {
            Choice::Own(values)
        });
    }
    Ok(choices)
}

/// How the numbers for the order of pictures are written (`pic_order_cnt_type`)
#[derive(Clone, Debug, PartialEq)]
pub enum Order {
    /// The last bits of each
    Bits(u32),
    /// The distances from what is usual
    Usual {
        never_differs: bool,
        for_others: i32,
        for_bottom: i32,
        cycle: Vec<i32>,
    },
    /// That of the stream
    None,
}

/// What is true for a whole film (`seq_parameter_set`)
#[derive(Clone, Debug, PartialEq)]
pub struct Film {
    /// Bits of the number of a picture
    pub number_bits: u32,
    pub order: Order,
    /// How many pictures others may refer to
    pub most_kept: usize,
    /// In blocks of 16 pixels
    pub width: u32,
    pub height: u32,
    /// What is not shown at the left, right, top, and bottom, in pixels
    pub hidden: [u32; 4],
    pub infers_small_blocks: bool,
    pub has_color: bool,
    /// How many pictures can come before one that is shown earlier
    pub delay: usize,
    /// The shape of a pixel: its width and height
    pub pixel: (u32, u32),
    /// Whether 0 is black and 255 white, and not 16 and 235
    pub is_full_range: bool,
    /// How to get red, green, and blue (`matrix_coefficients`)
    pub matrix: u8,
    choices: Option<Vec<Choice>>,
}

/// The kinds that can have other colors and lists
const HIGH: [u32; 13] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];

/// Usual shapes of pixels, by their numbers (table E-1)
#[rustfmt::skip]
const PIXELS: [(u32, u32); 17] = [
    (1, 1), (1, 1), (12, 11), (10, 11), (16, 11), (40, 33), (24, 11), (20, 11), (32, 11), (80, 33),
    (18, 11), (15, 11), (64, 33), (160, 99), (4, 3), (3, 2), (2, 1),
];

impl Film {
    /// Returns its number, too.
    pub fn read(part: &[u8]) -> Result<(u32, Self)> {
        let bits = &mut Bits::new(part);
        let kind = bits.number(8)?;
        let limits = bits.number(8)?;
        let level = bits.number(8)?;
        let id = bits.short_up_to(31)?;
        let (mut has_color, mut choices) = (true, None);
        if HIGH.contains(&kind) {
            has_color = match bits.short()? {
                0 => false,
                1 => true,
                _ => return Err(Problem::Unknown),
            };
            let has_more_bits = bits.short()? != 0 || bits.short()? != 0;
            if has_more_bits || bits.flag()? {
                return Err(Problem::Unknown);
            }
            if bits.flag()? {
                choices = Some(read_choices(bits, 8)?);
            }
        }
        let number_bits = bits.short_up_to(12)? + 4;
        let order = match bits.short_up_to(2)? {
            0 => Order::Bits(bits.short_up_to(12)? + 4),
            1 => {
                let never_differs = bits.flag()?;
                let (for_others, for_bottom) = (bits.signed()?, bits.signed()?);
                let count = bits.short_up_to(255)?;
                let cycle = (0..count).map(|_| bits.signed()).collect::<Result<_>>()?;
                Order::Usual {
                    never_differs,
                    for_others,
                    for_bottom,
                    cycle,
                }
            }
            _ => Order::None,
        };
        let most_kept = bits.short_up_to(16)? as usize;
        // Whether numbers may be left out. They can be missing in any case.
        let _ = bits.flag()?;
        let (width, height) = (bits.short_up_to(1023)? + 1, bits.short_up_to(1023)? + 1);
        if !bits.flag()? {
            // Each picture has two halves, from different moments.
            return Err(Problem::Unknown);
        }
        let infers_small_blocks = bits.flag()?;
        let mut hidden = [0; 4];
        if bits.flag()? {
            for (index, hidden) in hidden.iter_mut().enumerate() {
                let limit = [width, height][index / 2] * 8;
                *hidden = bits.short_up_to(limit)? * 2;
            }
            if hidden[0] + hidden[1] >= width * 16 || hidden[2] + hidden[3] >= height * 16 {
                return Err(Problem::Damaged);
            }
        }
        // Without better knowledge, as many as fit into the memory of this level
        let is_1b = level == 11 && limits & 0x10 != 0;
        let mut film = Self {
            number_bits,
            most_kept,
            width,
            height,
            hidden,
            infers_small_blocks,
            has_color,
            delay: match order {
                Order::None => 0,
                _ => kept_at(level, is_1b, width * height).max(most_kept),
            },
            order,
            pixel: (1, 1),
            is_full_range: false,
            // That of small pictures was made for television.
            matrix: if height * 16 < 720 { 6 } else { 1 },
            choices,
        };
        if bits.flag()? {
            // What is missing here is not needed.
            let _ = film.read_usability(bits);
        }
        Ok((id, film))
    }

    /// (`vui_parameters`)
    fn read_usability(&mut self, bits: &mut Bits) -> Result<()> {
        if bits.flag()? {
            let pixel = match bits.number(8)? {
                255 => (bits.number(16)?, bits.number(16)?),
                number => PIXELS.get(number as usize).copied().unwrap_or((1, 1)),
            };
            if (1..=1000).contains(&pixel.0) && (1..=1000).contains(&pixel.1) {
                self.pixel = pixel;
            }
        }
        if bits.flag()? {
            bits.flag()?;
        }
        if bits.flag()? {
            bits.number(3)?;
            self.is_full_range = bits.flag()?;
            if bits.flag()? {
                bits.number(16)?;
                match bits.number(8)? {
                    // Nobody knows.
                    2 => {}
                    matrix => self.matrix = matrix as u8,
                }
            }
        }
        if bits.flag()? {
            bits.short()?;
            bits.short()?;
        }
        if bits.flag()? {
            bits.number(32)?;
            bits.number(32)?;
            bits.flag()?;
        }
        let mut has_rates = false;
        for _ in 0..2 {
            if bits.flag()? {
                has_rates = true;
                let count = bits.short_up_to(31)? + 1;
                bits.number(8)?;
                for _ in 0..count {
                    bits.short()?;
                    bits.short()?;
                    bits.flag()?;
                }
                bits.number(20)?;
            }
        }
        if has_rates {
            bits.flag()?;
        }
        bits.flag()?;
        if bits.flag()? {
            bits.flag()?;
            for _ in 0..4 {
                bits.short()?;
            }
            self.delay = bits.short_up_to(16)? as usize;
        }
        Ok(())
    }
}

/// How many pictures of so many blocks a decoder of this level has to keep (table A-1)
fn kept_at(level: u32, is_1b: bool, blocks: u32) -> usize {
    let room = match level {
        _ if is_1b => 396,
        0..=10 => 396,
        11 => 900,
        12 | 13 | 20 => 2376,
        21 => 4752,
        22 | 30 => 8100,
        31 => 18_000,
        32 => 20_480,
        40 | 41 => 32_768,
        42 => 34_816,
        50 => 110_400,
        51 | 52 => 184_320,
        _ => 696_320,
    };
    (room / blocks).min(16) as usize
}

/// What is true for many pictures (`pic_parameter_set`)
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub film: u32,
    /// Whether the numbers are written with arithmetic coding (`entropy_coding_mode_flag`)
    pub is_arithmetic: bool,
    pub has_bottom_order: bool,
    /// How many pictures each of the two lists has, if a slice says nothing else
    pub kept: [u32; 2],
    pub weighs: bool,
    /// 0 for no weights, 1 for those of the stream, and 2 for those from the distance
    pub weighs_both: u32,
    pub quality: i32,
    pub color_quality: [i32; 2],
    pub has_edge_filter: bool,
    pub is_inside_constrained: bool,
    pub has_copies: bool,
    pub has_large_blocks: bool,
    choices: Option<Vec<Choice>>,
}

impl Group {
    pub fn read(part: &[u8]) -> Result<(u32, Self)> {
        let bits = &mut Bits::new(part);
        let id = bits.short_up_to(255)?;
        let film = bits.short_up_to(31)?;
        let is_arithmetic = bits.flag()?;
        let has_bottom_order = bits.flag()?;
        if bits.short()? != 0 {
            // Slices in any order, which nobody uses for films
            return Err(Problem::Unknown);
        }
        let kept = [bits.short_up_to(31)? + 1, bits.short_up_to(31)? + 1];
        let weighs = bits.flag()?;
        let weighs_both = bits.number(2)?;
        if weighs_both == 3 {
            return Err(Problem::Damaged);
        }
        let quality = bits.signed_in(26)? + 26;
        bits.signed()?;
        let first = bits.signed_in(12)?;
        let has_edge_filter = bits.flag()?;
        let is_inside_constrained = bits.flag()?;
        let has_copies = bits.flag()?;
        let (mut has_large_blocks, mut choices, mut second) = (false, None, first);
        if bits.has_more() {
            has_large_blocks = bits.flag()?;
            if bits.flag()? {
                let large = if has_large_blocks { 2 } else { 0 };
                choices = Some(read_choices(bits, 6 + large)?);
            }
            second = bits.signed_in(12)?;
        }
        let group = Self {
            film,
            is_arithmetic,
            has_bottom_order,
            kept,
            weighs,
            weighs_both,
            quality,
            color_quality: [first, second],
            has_edge_filter,
            is_inside_constrained,
            has_copies,
            has_large_blocks,
            choices,
        };
        Ok((id, group))
    }

    pub fn rounding(&self, film: &Film) -> Rounding {
        let of_film = Rounding::new(film.choices.as_deref(), None);
        let Some(choices) = &self.choices else {
            return of_film;
        };
        let before = film.choices.as_ref().map(|_| &of_film);
        Rounding::new(Some(choices), before)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// From a film of 640x360 by x264
    pub const FILM: &str = "6764001eacd940a02ff970110000030001000003003c0f162d96";
    pub const GROUP: &str = "68ebe3cb22c0";

    pub fn bytes(text: &str) -> Vec<u8> {
        let digits = |at| u8::from_str_radix(&text[at..at + 2], 16).unwrap();
        (0..text.len()).step_by(2).map(digits).collect()
    }

    #[test]
    fn a_film_is_read() {
        let (id, film) = Film::read(&bytes(FILM)).unwrap();
        assert_eq!((id, film.width, film.height), (0, 40, 23));
        assert_eq!(film.hidden, [0, 0, 0, 8]);
        assert_eq!((film.number_bits, &film.order), (4, &Order::Bits(6)));
        assert!(film.has_color && film.infers_small_blocks && !film.is_full_range);
        assert_eq!((film.most_kept, film.delay, film.matrix), (4, 2, 6));
        let (id, group) = Group::read(&bytes(GROUP)).unwrap();
        assert_eq!((id, group.film), (0, 0));
        assert!(group.is_arithmetic && group.has_large_blocks && group.has_edge_filter);
        assert_eq!((group.quality, group.color_quality), (23, [-2, -2]));
        assert_eq!((group.weighs, group.weighs_both), (true, 2));
        assert_eq!(group.rounding(&film).small, [[16; 16]; 6]);
    }

    #[test]
    fn nothing_of_a_film_that_ends_early_is_believed() {
        let whole = bytes(FILM);
        for len in 0..11 {
            assert!(Film::read(&whole[..len]).is_err(), "{len}");
        }
        assert!(Group::read(&bytes(GROUP)[..2]).is_err());
        for seed in 0..5000_u32 {
            let mut random = seed.wrapping_mul(0x9e37_79b9) | 1;
            let noise: Vec<u8> = std::iter::repeat_with(|| {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                random as u8
            })
            .take(40)
            .collect();
            let _ = (Film::read(&noise), Group::read(&noise));
        }
    }

    #[test]
    fn lists_are_put_into_rows() {
        let values: Vec<u8> = (0..16).collect();
        let rows: [u8; 16] = by_rows(&values);
        assert_eq!(rows, [0, 1, 5, 6, 2, 4, 7, 12, 3, 8, 11, 13, 9, 10, 14, 15]);
        let values: Vec<u8> = (0..64).collect();
        let rows: [u8; 64] = by_rows(&values);
        assert_eq!(rows[..8], [0, 1, 5, 6, 14, 15, 27, 28]);
        assert_eq!(rows[56..], [35, 36, 48, 49, 57, 58, 62, 63]);
    }

    #[test]
    fn missing_lists_are_those_before() {
        let own = Choice::Own(vec![7; 16]);
        let mut choices = vec![Choice::Missing; 8];
        choices[1] = own.clone();
        let film = Rounding::new(Some(&choices), None);
        assert_eq!(film.small[0], by_rows(&SMALL_INSIDE));
        assert_eq!((film.small[1], film.small[2]), ([7; 16], [7; 16]));
        assert_eq!(film.small[5], by_rows(&SMALL_BETWEEN));
        assert_eq!(film.large[1], by_rows(&LARGE_BETWEEN));
        let choices = [Choice::Missing, Choice::Usual, Choice::Missing, own];
        let group = Rounding::new(Some(&choices), Some(&film));
        assert_eq!(group.small[0], film.small[0]);
        assert_eq!(group.small[2], by_rows(&SMALL_INSIDE));
        assert_eq!(group.small[5], [7; 16]);
        assert_eq!(group.large, film.large);
    }
}
