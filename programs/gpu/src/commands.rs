//! Commands for the engine for 3D that draw rectangles with a program for each pixel.
//!
//! The fixed parts are what Mesa sends to this GPU for the same purpose (its library `blorp`):
//! nothing but rectangles goes through the hardware, so all parts for other shapes are off.

use ristux_drawing::pixels::{Place, Tiles};

/// Memory that commands refer to starts at one address, and these are the distances from there.
/// Descriptions of pictures have to be in the first 64 KiB.
pub const PICTURES: usize = 0;
pub const STATES: usize = 0x1_0000;
pub const PROGRAMS: usize = 0x1_1000;
const SCRATCH: usize = 0x1_2000;
pub const COLORS: usize = 0x1_3000;
pub const COMMANDS: usize = 0x2_0000;
pub const VERTICES: usize = 0x6_0000;
pub const LEN: usize = 0x10_0000;

/// Bytes for a description of a picture, or for a list of pictures that a program uses
pub const ENTRY: usize = 64;

/// How data goes through the caches: entries of a table, which Linux defines for all programs
const CACHED: u32 = 2 << 1;
/// Only the cache of the GPU, which is written back at the end
const SHARED: u32 = 61 << 1;

/// The bits of `flush`
const FLUSH_DEPTH: u32 = 1 << 0;
const FORGET_STATES: u32 = 1 << 2;
const FORGET_CONSTANTS: u32 = 1 << 3;
const FORGET_VERTICES: u32 = 1 << 4;
const FLUSH_DATA: u32 = 1 << 5;
const FORGET_PICTURES: u32 = 1 << 10;
const FORGET_PROGRAMS: u32 = 1 << 11;
const FLUSH_PICTURES: u32 = 1 << 12;
const WRITE_NUMBER: u32 = 1 << 14;
const WAIT: u32 = 1 << 20;
const FLUSH_TILES: u32 = 1 << 28;

/// Rectangles, of which three corners are given
const RECTANGLES: u32 = 0xf;

/// Bytes for each corner: its place, and eight numbers for the program
pub const VERTEX: usize = 40;

fn halves(value: u64) -> [u32; 2] {
    [value as u32, (value >> 32) as u32]
}

/// A list of commands
#[derive(Default)]
pub struct Commands(pub Vec<u32>);

impl Commands {
    fn add(&mut self, words: &[u32]) {
        self.0.extend_from_slice(words);
    }

    /// A command with nothing but zeros, whose first word knows its length
    fn empty(&mut self, first: u32) {
        let len = (first & 0xff) as usize + 2;
        self.0.push(first);
        self.0.resize(self.0.len() + len - 1, 0);
    }

    fn register(&mut self, register: u32, value: u32) {
        self.add(&[0x1100_0001, register, value]);
    }

    fn flush(&mut self, base: u64, what: u32) {
        let [low, high] = halves(base + SCRATCH as u64);
        self.add(&[0x7a00_0204, what | WRITE_NUMBER | WAIT, low, high, 0, 0]);
    }

    /// Everything before the first rectangle.
    pub fn begin(&mut self, base: u64, (width, height): (i32, i32), vertices: usize) {
        self.empty(0x7a00_0004);
        let last = self.0.len() - 5;
        self.0[last] = WAIT | FLUSH_PICTURES;
        // The part for 3D, and how it shares the cache with others
        self.add(&[0x6904_1310]);
        self.register(0xb134, 0xb000_0040);
        self.flush(base, FLUSH_PICTURES | FLUSH_DEPTH | FLUSH_DATA);
        let [low, high] = halves(base | u64::from(CACHED << 4) | 1);
        let nothing = CACHED << 4 | 1;
        let all = 0xffff_f001;
        #[rustfmt::skip]
        self.add(&[
            0x6101_0014, nothing, 0, CACHED << 16, low, high, low, high, nothing, 0, low, high,
            all, all, all, all, CACHED << 4, 0, 0, CACHED << 4, 0, 0,
        ]);
        self.flush(
            base,
            FORGET_PICTURES | FORGET_STATES | FORGET_CONSTANTS | FORGET_VERTICES | FORGET_PROGRAMS,
        );

        let limit = (height as u32 - 1) << 16 | (width as u32 - 1);
        self.add(&[0x7900_0002, 0, limit, 0]);
        // Lines, colors that are left out, depths, and patterns
        for first in [0x790a_0001, 0x784c_0000, 0x7852_0003, 0x7906_0000] {
            self.empty(first);
        }
        // Constants for programs, of which there are none
        for (index, value) in [0x6, 0x6_0006, 0xc_0006, 0x12_0006, 0x18_0008]
            .into_iter()
            .enumerate()
        {
            self.add(&[0x7912_0000 + ((index as u32) << 16), value]);
        }
        self.add(&[0x786d_1f00, CACHED]);

        let [low, high] = halves(base + VERTICES as u64);
        let len = (vertices * VERTEX) as u32;
        let how = CACHED << 16 | 1 << 14 | 1 << 25 | VERTEX as u32;
        self.add(&[0x7808_0003, how, low, high, len]);
        // A corner has a header with zeros, its place, and two groups of four numbers.
        #[rustfmt::skip]
        self.add(&[
            0x7809_0007,
            0x0200_0000, 0x2222_0000,
            0x0285_0000, 0x1123_0000,
            0x0200_0008, 0x1111_0000,
            0x0200_0018, 0x1111_0000,
        ]);
        self.add(&[0x680b_0000]);
        self.empty(0x784a_0000);
        self.empty(0x7856_0001);
        for element in 0..4 {
            self.add(&[0x7849_0001, element, 0]);
        }
        self.empty(0x780c_0000);
        self.add(&[0x784b_0000, RECTANGLES]);
        // Memory between the parts: all is for corners.
        self.add(&[0x7858_0001, 0x0080_1000, 0x0df8_0df8]);
        for first in [0x7859_0001, 0x785a_0001, 0x785b_0001] {
            self.add(&[first, 0x0080_1000, 0]);
        }
        self.add(&[0x780e_0000, 1 | (STATES + ZEROS) as u32]);
        // Depths are neither tested nor written.
        self.empty(0x784e_0002);
        self.add(&[0x7871_0002, 0, 0, 0x3f80_0000]);
        self.empty(0x780d_0000);
        self.add(&[0x7818_0000, 1]);
        // Programs for corners, and for all other shapes
        for first in [
            0x7810_0007,
            0x781b_0007,
            0x781c_0003,
            0x781d_0009,
            0x781e_0003,
            0x7811_0008,
        ] {
            self.empty(first);
        }
        // Places are in pixels already.
        self.add(&[0x7812_0002, 0, 0x200, 0]);
        self.empty(0x7813_0002);
        self.add(&[0x7850_0003, 0x0001_0000, 0, 0, 0]);
        // The two groups of numbers reach the program as they are.
        self.add(&[0x781f_0004, 0x3080_0820, 0, 3, !0, !0]);
        self.empty(0x7814_0000);
        self.add(&[0x784f_0000, 0x8000_0100]);
        self.add(&[0x7823_0000, (STATES + DEPTHS) as u32]);
        self.empty(0x786c_0004);
        self.add(&[0x7805_0006, 0xe100_0000, 0, 0, 0, CACHED, 0, 0]);
        self.add(&[0x7806_0006, 0xe000_0000, 0, 0, 0, CACHED, 0, 0]);
        self.add(&[0x7807_0003, CACHED << 25, 0, 0, 0]);
        self.empty(0x7804_0001);
    }

    /// The program for the next rectangles, by its distance from the start
    pub fn use_program(&mut self, program: usize) {
        const SIXTEEN_PIXELS: u32 = 1 << 1;
        const THREADS: u32 = 63 << 23;
        const LISTS: u32 = 1 << 27 | 3 << 18;
        let inputs = u32::from(super::shaders::INPUTS) << 16;
        #[rustfmt::skip]
        self.add(&[
            0x7820_000a, program as u32, 0, LISTS, 0, 0, THREADS | SIXTEEN_PIXELS, inputs,
            0, 0, 0, 0,
        ]);
    }

    /// Lets programs read pictures between their pixels.
    pub fn smooth(&mut self) {
        self.add(&[0x782f_0000, (STATES + SMOOTH) as u32]);
    }

    /// Whether the next rectangles cover what is below them, or mix with it.
    pub fn mix(&mut self, mixes: bool) {
        let state = STATES + if mixes { MIXED } else { REPLACED };
        self.add(&[0x7824_0000, state as u32 | 1]);
        const FACTORS: u32 = 1 << 29 | ONE << 24 | REST << 19 | ONE << 14 | REST << 9;
        let how = 1 << 30 | if mixes { FACTORS } else { 0 };
        self.add(&[0x784d_0000, how]);
    }

    /// The pictures for the next rectangles, by the distance of their list from the start
    pub fn use_pictures(&mut self, list: usize) {
        self.add(&[0x782a_0000, list as u32]);
    }

    pub fn draw(&mut self, first: usize, count: usize) {
        self.add(&[
            0x7b00_0005,
            RECTANGLES,
            count as u32 * 3,
            first as u32 * 3,
            1,
            0,
            0,
        ]);
    }

    pub fn end(&mut self, base: u64) {
        self.flush(
            base,
            FLUSH_PICTURES | FLUSH_DEPTH | FLUSH_DATA | FLUSH_TILES,
        );
        self.add(&[0x0500_0000]);
        if self.0.len() % 2 != 0 {
            self.0.push(0);
        }
    }
}

/// Distances from `STATES`
const REPLACED: usize = 0;
const MIXED: usize = 0x40;
const DEPTHS: usize = 0x80;
const ZEROS: usize = 0xc0;
const SMOOTH: usize = 0x100;

/// Factors for mixing colors: all of the new one, and what it leaves of the old one
const ONE: u32 = 1;
const REST: u32 = 0x13;

/// What the commands refer to and never changes, as numbers from `STATES` on.
pub fn states() -> [u32; 68] {
    // Results are kept between 0 and 1.
    const LIMITS: u32 = 2 << 2 | 1 << 1 | 1;
    // Between four pixels, by places in pixels, and never beyond the edges
    const FOUR: u32 = 1 << 17 | 1 << 14;
    const KEPT_INSIDE: u32 = 0x3f << 13 | 1 << 10 | 2 << 6 | 2 << 3 | 2;
    let mut states = [0; 68];
    states[REPLACED / 4 + 2] = LIMITS;
    states[MIXED / 4 + 1] = 1 << 31 | ONE << 26 | REST << 21 | ONE << 13 | REST << 8;
    states[MIXED / 4 + 2] = LIMITS;
    states[DEPTHS / 4 + 1] = 1f32.to_bits();
    states[SMOOTH / 4] = FOUR;
    states[SMOOTH / 4 + 3] = KEPT_INSIDE;
    states
}

/// What a pixel consists of
#[derive(Clone, Copy)]
pub enum Format {
    /// Blue, green, red, and opacity
    Clear = 0xc0,
    /// The same, but the opacity can be anything.
    Opaque = 0xc0 | 1 << 9,
    /// One byte, for the brightness in films
    Bright = 0x140,
    /// Two bytes, for the colors in films
    Colors = 0x106,
}

/// Describes a picture with 4 bytes for each pixel.
pub fn describe(place: Place, size: (i32, i32), is_opaque: bool) -> [u32; 16] {
    let format = if is_opaque {
        Format::Opaque
    } else {
        Format::Clear
    };
    describe_as(place, size, format)
}

pub fn describe_as(place: Place, (width, height): (i32, i32), format: Format) -> [u32; 16] {
    const FLAT: u32 = 1 << 29;
    const ALIGNED: u32 = 1 << 16 | 1 << 14;
    const EXACT: u32 = 1 << 31;
    let tiles = match place.tiles {
        Tiles::None => 0,
        Tiles::X => 2 << 12,
        Tiles::Y => 3 << 12,
    };
    let caches = if place.is_shared { SHARED } else { CACHED };
    let opacity = if matches!(format, Format::Opaque) { 1 } else { 7 };
    let format = (format as u32 & 0x1ff) << 18;
    let mut words = [0; 16];
    words[0] = FLAT | format | ALIGNED | tiles;
    words[1] = EXACT | caches << 24;
    words[2] = (height as u32 - 1) << 16 | (width as u32 - 1);
    words[3] = place.row - 1;
    words[7] = 4 << 25 | 5 << 22 | 6 << 19 | opacity << 16;
    [words[8], words[9]] = halves(place.address);
    words
}
