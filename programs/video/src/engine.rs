//! Commands for the engine for videos that decode one picture.
//!
//! They are those of Intel's "Open Source Programmer's Reference Manual" for Tiger Lake, volume 2a,
//! whose names are in brackets, and the same that Intel's own driver for videos sends to this GPU.

use std::{sync::Arc, time::Duration};

use ristux_gpu::{Buffer, Device};

use crate::{
    Problem, Result,
    parameters::{Film, Group},
    slice::{Kind, Slice},
};

/// A picture takes a few milliseconds. After that, something is wrong.
const LIMIT: Duration = Duration::from_secs(1);
/// How data goes through the caches: entries of a table, which Linux defines for all programs
const CACHED: u32 = 3 << 1;
const CACHED_PICTURES: u32 = 5 << 1;
/// What the engine remembers of the row above, in its own memory, which has room for this width
const WIDEST: u32 = 4096 / 16;
const INSIDE: u32 = 1 << 12;
const EDGES_ABOVE: u32 = 0xc000;
const PIXELS_ABOVE: u32 = 0x8000;
const NUMBERS_ABOVE: u32 = 0;
const MOTION_ABOVE: u32 = 0x4000;

/// Bytes for the motion of each block
const MOTION: usize = 64;
/// Every slice begins at such a place, and the engine reads a bit further than the last one goes.
const ALIGNED: usize = 64;

/// Where the pixels of a picture are: Y in rows of tiles, and then Cb and Cr in turns
pub struct Surface {
    pub pixels: Buffer,
    motion: Buffer,
    /// Bytes from one row to the next
    pub row: u32,
    /// Rows of Y, also of those that are not used
    pub rows: u32,
    /// A number for as long as the decoder exists
    pub name: u16,
}

impl Surface {
    pub fn new(device: &Arc<Device>, film: &Film, name: u16) -> Result<Self> {
        if film.width > WIDEST {
            return Err(Problem::Unknown);
        }
        let row = (film.width * 16).next_multiple_of(128);
        let rows = (film.height * 16).next_multiple_of(32);
        // The colors can end in the middle of a tile, all of which has to be there.
        let all_rows = (rows + rows / 2).next_multiple_of(32);
        let blocks = film.width as usize * film.height.next_multiple_of(2) as usize;
        Ok(Self {
            pixels: device.buffer((row * all_rows) as usize)?,
            motion: device.buffer(blocks * MOTION)?,
            row,
            rows,
            name,
        })
    }
}

/// A picture to which this one refers
pub struct Reference<'a> {
    pub surface: &'a Surface,
    pub order: [i32; 2],
    pub is_marked: bool,
}

/// One slice, the pictures in its lists as places in `Picture::references`, and its bytes
pub struct Piece<'a> {
    pub slice: &'a Slice,
    pub lists: [Vec<usize>; 2],
    pub bytes: &'a [u8],
}

pub struct Picture<'a> {
    pub film: &'a Film,
    pub group: &'a Group,
    pub target: &'a Surface,
    pub order: [i32; 2],
    /// 16 at most
    pub references: Vec<Reference<'a>>,
    pub pieces: Vec<Piece<'a>>,
}

fn halves(value: u64) -> [u32; 2] {
    [value as u32, (value >> 32) as u32]
}

/// A number with a sign in so few bits
fn bits(value: i32, count: u32) -> u32 {
    value as u32 & ((1 << count) - 1)
}

struct Commands(Vec<u32>);

impl Commands {
    fn add(&mut self, words: &[u32]) {
        self.0.extend_from_slice(words);
    }

    /// A command of the engine, whose first word has its length
    fn command(&mut self, kind: u32, words: &[u32]) {
        self.0.push(kind << 16 | (words.len() as u32 - 1));
        self.add(words);
    }

    /// Everything before the slices. `stream` is where their bytes are, and how many there are.
    fn begin(&mut self, picture: &Picture, stream: (u64, usize)) {
        const WAKE: [u32; 2] = [0x0e80_0000, 0x0300_0200];
        const WAIT: u32 = 0x6800_0100;
        const H264: u32 = 2;
        const FILTERED: u32 = 1 << 9;
        const LONG: u32 = 1 << 17;
        self.add(&WAKE);
        self.flush(1 << 7);
        self.add(&[WAIT]);
        // (`MFX_PIPE_MODE_SELECT`)
        self.command(0x7000, &[H264 | FILTERED | LONG, 0, 0, 0]);
        self.add(&[WAIT]);
        self.surfaces(picture);

        let [low, high] = halves(stream.0);
        let [end, end_high] = halves(stream.0 + stream.1 as u64);
        let mut words = [0; 25];
        words[..5].copy_from_slice(&[low, high, CACHED, end, end_high]);
        // (`MFX_IND_OBJ_BASE_ADDR_STATE`)
        self.command(0x7003, &words);
        let above = [NUMBERS_ABOVE, 0, INSIDE, MOTION_ABOVE, 0, INSIDE, 0, 0, 0];
        // (`MFX_BSP_BUF_BASE_ADDR_STATE`)
        self.command(0x7004, &above);

        let mut names = [u32::from(u16::MAX); 16];
        for (name, reference) in names.iter_mut().zip(&picture.references) {
            *name = reference.surface.name.into();
        }
        let mut words = [0; 9];
        for (word, names) in words[1..].iter_mut().zip(names.chunks_exact(2)) {
            *word = names[1] << 16 | names[0];
        }
        // (`MFD_AVC_PICID_STATE`)
        self.command(0x7125, &words);
        self.image(picture);
        self.rounding(picture);
        self.motion(picture);
    }

    fn flush(&mut self, what: u32) {
        self.add(&[0x1300_0002 | what, 0, 0, 0, 0]);
    }

    fn surfaces(&mut self, picture: &Picture) {
        const TWO_PARTS: u32 = 4 << 28 | 1 << 27;
        const TILES: u32 = 3;
        let target = picture.target;
        // (`MFX_SURFACE_STATE`)
        self.command(
            0x7001,
            &[
                0,
                (target.rows - 1) << 18 | (picture.film.width * 16 - 1) << 4,
                TWO_PARTS | (target.row - 1) << 3 | TILES,
                target.rows,
                target.rows,
            ],
        );
        let mut words = [0; 67];
        let [low, high] = halves(target.pixels.address);
        words[3..6].copy_from_slice(&[low, high, CACHED]);
        words[12..15].copy_from_slice(&[PIXELS_ABOVE, 0, INSIDE]);
        words[15..18].copy_from_slice(&[EDGES_ABOVE, 0, INSIDE]);
        for index in 0..16 {
            // Every address has to be a right one, whether it is used or not.
            let reference = picture.references.get(index);
            let reference = reference.or(picture.references.first());
            let surface = reference.map_or(target, |it| it.surface);
            let address = halves(surface.pixels.address);
            words[18 + index * 2..][..2].copy_from_slice(&address);
        }
        words[50] = CACHED_PICTURES;
        // (`MFX_PIPE_BUF_ADDR_STATE`)
        self.command(0x7002, &words);
    }

    /// (`MFX_AVC_IMG_STATE`)
    fn image(&mut self, picture: &Picture) {
        let (film, group) = (picture.film, picture.group);
        let Some(first) = picture.pieces.first().map(|it| it.slice) else {
            return;
        };
        let [blue, red] = group.color_quality.map(|it| bits(it, 5));
        let flags = [
            (2, true),
            (3, group.has_large_blocks),
            (4, film.infers_small_blocks),
            (5, group.is_inside_constrained),
            (6, !first.is_kept),
            (7, group.is_arithmetic),
            (10, film.has_color),
        ];
        let flags = flags.iter().map(|(bit, is_set)| u32::from(*is_set) << bit);
        let [one, two] = first.kept.map(|it| it.max(1) as u32);
        let kept = picture.references.len() as u32;
        let mut words = [0; 20];
        words[0] = film.width * film.height;
        words[1] = (film.height - 1) << 16 | (film.width - 1);
        words[2] = red << 24 | blue << 16 | u32::from(group.weighs) << 12 | group.weighs_both << 10;
        words[3] = flags.sum();
        words[4] = 1 << 27;
        words[12] = kept << 24 | two << 16 | one << 8 | bits(group.quality - 26, 8);
        words[13] = u32::from(group.has_edge_filter) << 15 | (film.number_bits - 4) << 16;
        words[14] = first.number << 16;
        self.command(0x7100, &words);
    }

    /// (`MFX_QM_STATE`)
    fn rounding(&mut self, picture: &Picture) {
        let rounding = picture.group.rounding(picture.film);
        let [inside, between] = [&rounding.small[..3], &rounding.small[3..]].map(<[_]>::concat);
        let lists = [
            &inside[..],
            &between,
            &rounding.large[0],
            &rounding.large[1],
        ];
        for (index, list) in lists.into_iter().enumerate() {
            let mut words = [0; 17];
            words[0] = index as u32;
            for (word, bytes) in words[1..].iter_mut().zip(list.chunks_exact(4)) {
                *word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            }
            self.command(0x7007, &words);
        }
    }

    /// (`MFX_AVC_DIRECTMODE_STATE`)
    fn motion(&mut self, picture: &Picture) {
        let mut words = [0; 70];
        let own = halves(picture.target.motion.address);
        for index in 0..16 {
            let reference = picture.references.get(index);
            let address = reference.map_or(own, |it| halves(it.surface.motion.address));
            words[index * 2..][..2].copy_from_slice(&address);
            if let Some(reference) = reference {
                let order = reference.order.map(|it| it as u32);
                words[36 + index * 2..][..2].copy_from_slice(&order);
            }
        }
        words[32] = CACHED;
        words[33..36].copy_from_slice(&[own[0], own[1], CACHED]);
        words[68..].copy_from_slice(&picture.order.map(|it| it as u32));
        self.command(0x7102, &words);
    }

    /// One slice, whose bytes are at this place in the stream
    fn slice(&mut self, picture: &Picture, index: usize, at: usize) {
        let Piece {
            slice,
            lists,
            bytes,
        } = &picture.pieces[index];
        let width = picture.film.width;
        let next = picture.pieces.get(index + 1).map(|it| it.slice.first);
        let is_last = next.is_none();
        let count = if slice.kind == Kind::Inside { 0 } else { 2 };
        for (number, list) in lists.iter().enumerate().take(count) {
            if list.is_empty() {
                continue;
            }
            // (`MFX_AVC_REF_IDX_STATE`)
            let mut entries = [0x80_u8; 32];
            for (entry, at) in entries.iter_mut().zip(list) {
                let is_marked = picture.references.get(*at).is_some_and(|it| it.is_marked);
                *entry = (*at as u8) << 1 | u8::from(is_marked) << 6;
            }
            let mut words = [0; 9];
            words[0] = number as u32;
            for (word, bytes) in words[1..].iter_mut().zip(entries.chunks_exact(4)) {
                *word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            }
            self.command(0x7104, &words);
            let weights = slice.weights.as_ref().map(|it| &it[number]);
            if let Some(weights) = weights {
                // (`MFX_AVC_WEIGHTOFFSET_STATE`)
                let mut words = [0; 97];
                words[0] = number as u32;
                let weights = weights.iter().flatten();
                for (word, [factor, distance]) in words[1..].iter_mut().zip(weights) {
                    *word = bits((*distance).into(), 16) << 16 | bits((*factor).into(), 16);
                }
                self.command(0x7105, &words);
            }
        }

        let weighs = match slice.kind {
            Kind::Inside => 0,
            Kind::One => picture.group.weighs.into(),
            Kind::Both => picture.group.weighs_both,
        };
        let [mut unit, mut color_unit] = slice.units;
        if slice.kind == Kind::Both && weighs != 1 {
            (unit, color_unit) = (5, 5);
        }
        let place = |block: u32| (block / width) << 16 | block % width;
        let end = picture.film.height << 16;
        let (edges, [alpha, beta]) = slice.edges;
        let [one, two] = slice.kept.map(|it| it as u32);
        // (`MFX_AVC_SLICE_STATE`)
        self.command(
            0x7103,
            &[
                slice.kind as u32,
                two << 24 | one << 16 | color_unit << 8 | unit,
                weighs << 30
                    | u32::from(slice.is_spatial) << 29
                    | edges << 27
                    | slice.start_table << 24
                    | (slice.quality as u32) << 16
                    | bits(beta, 4) << 8
                    | bits(alpha, 4),
                (slice.first / width) << 24 | (slice.first % width) << 16 | slice.first,
                next.map_or(end, place),
                u32::from(is_last) << 19,
                0,
                0,
                0x2d00_0000,
                0,
            ],
        );
        // What to do with damaged blocks, as Intel's driver has it
        const REPAIR: [u32; 2] = [1 << 29, 1 << 31 | 3];
        const FIXES_LEFT_OUT: u32 = 1 << 7;
        // The first byte of the part counts, too.
        let (byte, bit) = (1 + slice.start / 8, slice.start % 8);
        // (`MFD_AVC_BSD_OBJECT`)
        self.command(
            0x7128,
            &[
                bytes.len() as u32,
                at as u32,
                REPAIR[0],
                (byte as u32) << 16 | FIXES_LEFT_OUT | u32::from(is_last) << 3 | bit as u32,
                REPAIR[1],
                0,
            ],
        );
    }

    fn end(&mut self) {
        const END: u32 = 0x0500_0000;
        self.flush(0);
        self.add(&[END, 0]);
    }
}

/// The engine, and memory for its commands and for the stream
pub struct Engine {
    pub device: Arc<Device>,
    commands: Buffer,
    stream: Buffer,
}

/// Memory with this much room
fn grow(device: &Arc<Device>, buffer: &mut Buffer, len: usize) -> Result<()> {
    if buffer.len < len {
        *buffer = device.buffer(len.next_power_of_two())?;
    }
    Ok(())
}

impl Engine {
    pub fn new(device: Arc<Device>) -> Result<Self> {
        Ok(Self {
            commands: device.buffer(1 << 16)?,
            stream: device.buffer(1 << 20)?,
            device,
        })
    }

    /// Returns when the picture is there.
    pub fn decode(&mut self, picture: &Picture) -> Result<()> {
        let mut places = Vec::new();
        let mut len = 0;
        for piece in &picture.pieces {
            places.push(len);
            len += piece.bytes.len().next_multiple_of(ALIGNED);
        }
        grow(&self.device, &mut self.stream, len + 4096)?;
        let words = self.stream.words_mut();
        for (piece, at) in picture.pieces.iter().zip(&places) {
            let words = &mut words[at / 4..];
            let chunks = piece.bytes.chunks_exact(4);
            let rest = chunks.remainder();
            let mut last = [0; 4];
            last[..rest.len()].copy_from_slice(rest);
            let all = chunks.map(|it| [it[0], it[1], it[2], it[3]]).chain([last]);
            for (word, bytes) in words.iter_mut().zip(all) {
                *word = u32::from_le_bytes(bytes);
            }
        }

        let mut commands = Commands(Vec::new());
        commands.begin(picture, (self.stream.address, self.stream.len));
        for (index, at) in places.iter().enumerate() {
            commands.slice(picture, index, *at);
        }
        commands.end();
        // The engine reads a bit further than the commands go.
        grow(
            &self.device,
            &mut self.commands,
            commands.0.len() * 4 + 4096,
        )?;
        self.commands.words_mut()[..commands.0.len()].copy_from_slice(&commands.0);
        let result = self.device.run(self.commands.address, LIMIT);
        if result.is_err() {
            // The next picture gets another chance.
            self.device.renew()?;
        }
        Ok(result?)
    }
}
