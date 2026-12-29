//! Draws lists of items with the GPU. The result is that of `CpuPainter`, apart from the last bit
//! where colors mix.

use std::{
    collections::HashMap,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use ristux_drawing::{
    geometry::{Point, Rect, Region},
    paint::{Canvas, Content, CpuPainter, Item, Painter, Picture, covered, visible},
    pixels::{self, Memory, Place, Tiles},
};

use crate::{
    commands::{self, COLORS, COMMANDS, Commands, ENTRY, LEN, PROGRAMS, STATES, VERTEX, VERTICES},
    device::{Buffer, Device, Result},
    shaders,
};

/// Work of this kind takes a few milliseconds. After that, something is wrong.
const LIMIT: Duration = Duration::from_secs(2);
/// How long it has to work until an error may be the first one again
const USUAL: Duration = Duration::from_secs(60);
const NOWHERE: u64 = 0x1000;
/// How many rectangles, colors, and descriptions fit into one run
const MOST_RECTANGLES: usize = (LEN - VERTICES) / VERTEX / 3;
const MOST_COLORS: usize = 4096;
const MOST_ENTRIES: usize = STATES / ENTRY;
/// Rows of copied pictures start at such addresses.
const ALIGNED: usize = 64;
/// The sizes that the hardware knows
const LONGEST: i32 = 16384;

impl Memory for Buffer {
    fn words(&self) -> &[u32] {
        self.words()
    }

    fn words_mut(&mut self) -> &mut [u32] {
        self.words_mut()
    }

    fn address(&self) -> u64 {
        self.address
    }
}

/// Where a pixel on the screen comes from: moved by this much, and between these limits.
#[derive(Clone, Copy)]
struct Source {
    by: Point,
    first: Point,
    last: Point,
}

/// What has to be the same for rectangles that are drawn at once.
#[derive(Clone, Copy, PartialEq)]
struct Way {
    list: usize,
    has_mask: bool,
    mixes: bool,
}

/// What is known during one run of the GPU.
#[derive(Default)]
struct Run {
    commands: Commands,
    rectangles: usize,
    /// The first rectangle that no command draws yet
    first: usize,
    way: Option<Way>,
    colors: usize,
    entries: usize,
    /// How much of the memory for copies is used
    copied: usize,
    /// Descriptions of pictures, lists of them, copies, and masks for round corners
    described: HashMap<(Place, i32, i32, bool), usize>,
    lists: HashMap<(usize, usize), usize>,
    copies: HashMap<*const u32, Place>,
    masks: HashMap<(i32, i32, i32), usize>,
}

pub struct GpuPainter {
    device: Arc<Device>,
    frame: Buffer,
    copies: Buffer,
    run: Run,
    programs: [usize; 2],
    /// After an error, the processor does all the work.
    is_broken: bool,
    /// When it started again after an error
    renewed: Option<Instant>,
    /// For checks: after how many pictures the GPU hangs, and how often
    hangs: Option<(u32, u32)>,
}

/// A part of an item that is drawn with one program
struct Part<'a> {
    item: &'a Item,
    area: Rect,
    has_mask: bool,
}

impl GpuPainter {
    pub fn new(device: &Arc<Device>) -> Result<Self> {
        let mut frame = device.buffer(LEN)?;
        let words = frame.words_mut();
        let states = commands::states();
        words[STATES / 4..][..states.len()].copy_from_slice(&states);
        let mut at = PROGRAMS;
        let programs = [shaders::copy(), shaders::copy_with_mask()].map(|codes| {
            let start = at;
            for code in codes {
                for (index, word) in code.chunks_exact(4).enumerate() {
                    let word = [word[0], word[1], word[2], word[3]];
                    words[at / 4 + index] = u32::from_le_bytes(word);
                }
                at += code.len();
            }
            // The hardware reads a bit further than a program goes.
            at = (at + 128).next_multiple_of(64);
            start
        });
        Ok(Self {
            device: Arc::clone(device),
            frame,
            copies: device.buffer(1 << 20)?,
            run: Run::default(),
            programs,
            is_broken: false,
            renewed: None,
            hangs: None,
        })
    }

    /// Lets the GPU hang after so many pictures, and so many times, to check what happens then.
    pub fn hang_after(&mut self, pictures: u32, times: u32) {
        self.hangs = Some((pictures, times));
    }

    /// Lets new pictures of this thread be where the GPU finds them.
    pub fn share_pictures(&self) {
        let device = Arc::clone(&self.device);
        pixels::use_memory(Some(Rc::new(move |len| {
            // It reads a bit further than the last pixel.
            let buffer = device.buffer(len * 4 + ALIGNED).ok()?;
            Some(Box::new(buffer))
        })));
    }

    fn try_paint(&mut self, target: Target, items: &[Item], damage: &Region) -> Result<()> {
        self.begin(target);
        for (item, parts) in &visible(items, damage, target.area()) {
            let corners = match item.content {
                Content::Picture(..) => item.corners(),
                _ => Default::default(),
            };
            for part in parts.rects() {
                let mut rest = Region::default();
                rest.add(*part);
                for corner in corners {
                    rest.remove(corner);
                    if let Some(area) = corner.intersection(*part) {
                        let has_mask = true;
                        self.draw(
                            target,
                            &Part {
                                item,
                                area,
                                has_mask,
                            },
                        )?;
                    }
                }
                for area in rest.rects() {
                    let part = Part {
                        item,
                        area: *area,
                        has_mask: false,
                    };
                    self.draw(target, &part)?;
                }
            }
        }
        self.finish()
    }

    fn begin(&mut self, target: Target) {
        self.run = Run::default();
        let size = (target.width, target.height);
        let corners = MOST_RECTANGLES * 3;
        self.run.commands.begin(self.frame.address, size, corners);
        // It is always the first one.
        self.describe(target.place, size, false);
    }

    /// Runs everything so far.
    fn finish(&mut self) -> Result<()> {
        self.draw_rest();
        if self.run.rectangles == 0 {
            return Ok(());
        }
        self.run.commands.end(self.frame.address);
        match &mut self.hangs {
            Some((0, times @ 1..)) => {
                *times -= 1;
                // There are no commands.
                return self.device.run(NOWHERE, LIMIT);
            }
            Some((pictures @ 1.., _)) => *pictures -= 1,
            _ => {}
        }
        let commands = &self.run.commands.0;
        self.frame.words_mut()[COMMANDS / 4..][..commands.len()].copy_from_slice(commands);
        self.device.run(self.frame.address + COMMANDS as u64, LIMIT)
    }

    /// Starts again if there may not be enough room for one more part.
    fn make_room(&mut self, target: Target, item: &Item) -> Result<()> {
        let of_picture = match &item.content {
            Content::Picture(it, _) | Content::Stretched(it)
                if it.pixels.place(it.width).is_none() =>
            {
                copy_len(it.width, it.height)
            }
            _ => 0,
        };
        let of_mask = item.rounded.map_or(0, |(_, it)| copy_len(it * 2, it));
        let needed = of_picture + of_mask + ALIGNED;
        let run = &self.run;
        let is_full = run.rectangles + 9 > MOST_RECTANGLES
            || run.entries + 6 > MOST_ENTRIES
            || run.colors == MOST_COLORS
            || run.copied + needed > self.copies.len
            || (run.commands.0.len() + 256) * 4 > VERTICES - COMMANDS;
        if is_full {
            self.finish()?;
            self.begin(target);
        }
        if needed > self.copies.len {
            self.copies = self.device.buffer(needed.next_power_of_two())?;
        }
        Ok(())
    }

    fn draw(&mut self, target: Target, part: &Part) -> Result<()> {
        self.make_room(target, part.item)?;
        let area = part.item.area;
        let start = Point::default() - area.place();
        match &part.item.content {
            Content::Color(color) => {
                let index = self.run.colors;
                self.run.colors += 1;
                self.frame.words_mut()[COLORS / 4 + index] = *color;
                let place = Place {
                    address: self.frame.address + COLORS as u64,
                    row: MOST_COLORS as u32 * 4,
                    tiles: Tiles::None,
                    is_shared: false,
                };
                let picture = self.describe(place, (MOST_COLORS as i32, 1), false);
                let only = Point::new(index as i32, 0);
                let source = Source {
                    by: only,
                    first: only,
                    last: only,
                };
                let way = self.way(picture, None, !part.item.is_opaque());
                self.add(way, part.area, source, Point::default());
            }
            Content::Picture(picture, from) => {
                let by = start + *from;
                // Whoever made the list may have been wrong about the size.
                let there = Rect::at(area.place() - *from, picture.area().size());
                let Some(seen) = part.area.intersection(there) else {
                    return Ok(());
                };
                let place = self.place(picture);
                let (mut mask, mut in_mask) = (None, Point::default());
                if let Some((window, radius)) = part.item.rounded.filter(|_| part.has_mask) {
                    mask = Some(self.mask(window, radius));
                    // The left corner is the left half of the mask.
                    let is_left = seen.x < window.x + radius;
                    let x = if is_left {
                        window.x
                    } else {
                        window.right() - 2 * radius
                    };
                    in_mask = Point::default() - Point::new(x, window.bottom() - radius);
                }
                let mixes = !picture.is_opaque || mask.is_some();
                let left_out = rows_to_leave_out(place, picture.height, by.y);
                // The rows that are left out come first, and without leaving out any.
                let from = seen.y.max(there.y + left_out).min(seen.bottom());
                let above = Rect::new(seen.x, seen.y, seen.width, from - seen.y);
                let rest = Rect::new(seen.x, from, seen.width, seen.bottom() - from);
                for (area, left_out) in [(above, 0), (rest, left_out)] {
                    if area.height == 0 {
                        continue;
                    }
                    let size = (picture.width, picture.height - left_out);
                    let place = Place {
                        address: place.address + left_out as u64 * u64::from(place.row),
                        ..place
                    };
                    let index = self.describe(place, size, picture.is_opaque);
                    let source = Source {
                        by: by - Point::new(0, left_out),
                        first: Point::default(),
                        last: Point::new(size.0 - 1, size.1 - 1),
                    };
                    let way = self.way(index, mask, mixes);
                    self.add(way, area, source, in_mask);
                }
            }
            Content::Stretched(picture) => {
                let place = self.place(picture);
                let size = (picture.width, picture.height);
                let index = self.describe(place, size, false);
                let way = self.way(index, None, true);
                for (left, right, first_x, last_x, by_x) in lengths(area.width, size.0) {
                    for (top, bottom, first_y, last_y, by_y) in lengths(area.height, size.1) {
                        let piece = Rect::new(left, top, right - left, bottom - top);
                        let piece = piece.moved(area.place()).intersection(part.area);
                        let source = Source {
                            by: start + Point::new(by_x, by_y),
                            first: Point::new(first_x, first_y),
                            last: Point::new(last_x, last_y),
                        };
                        if let Some(piece) = piece {
                            self.add(way, piece, source, Point::default());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Where the GPU finds a picture. If it cannot, it gets a copy.
    fn place(&mut self, picture: &Picture) -> Place {
        if let Some(place) = picture.pixels.place(picture.width) {
            return place;
        }
        let key = picture.pixels.as_ptr();
        if let Some(place) = self.run.copies.get(&key) {
            return *place;
        }
        let place = self.copy(picture);
        self.run.copies.insert(key, place);
        place
    }

    /// There is enough room for it already.
    fn copy(&mut self, picture: &Picture) -> Place {
        let row = (picture.width as usize * 4).next_multiple_of(ALIGNED);
        let start = self.run.copied;
        self.run.copied += copy_len(picture.width, picture.height);
        let rows = self.copies.words_mut()[start / 4..].chunks_exact_mut(row / 4);
        let width = picture.width.max(1) as usize;
        for (to, from) in rows.zip(picture.pixels.chunks_exact(width)) {
            to[..width].copy_from_slice(from);
        }
        Place {
            address: self.copies.address + start as u64,
            row: row as u32,
            tiles: Tiles::None,
            is_shared: false,
        }
    }

    /// A picture whose opacity is how much the two lower corners of a window cover.
    fn mask(&mut self, window: Rect, radius: i32) -> usize {
        let key = (window.width, window.height, radius);
        if let Some(index) = self.run.masks.get(&key) {
            return *index;
        }
        let mut mask = Picture::new(radius * 2, radius);
        for (at, pixel) in mask.pixels.iter_mut().enumerate() {
            let (x, y) = (at as i32 % (radius * 2), at as i32 / (radius * 2));
            let left = if x < radius {
                window.x
            } else {
                window.right() - 2 * radius
            };
            let covered = covered(window, radius, left + x, window.bottom() - radius + y);
            *pixel = u32::from(covered) << 24;
        }
        // Its own memory would be gone before the GPU reads it.
        let place = self.copy(&mask);
        let index = self.describe(place, (mask.width, mask.height), false);
        self.run.masks.insert(key, index);
        index
    }

    /// Describes a picture for the hardware, once. Returns the distance from the start.
    fn describe(&mut self, place: Place, size: (i32, i32), is_opaque: bool) -> usize {
        let key = (place, size.0, size.1, is_opaque);
        if let Some(index) = self.run.described.get(&key) {
            return *index;
        }
        let index = self.entry(&commands::describe(place, size, is_opaque));
        self.run.described.insert(key, index);
        index
    }

    fn entry(&mut self, words: &[u32]) -> usize {
        let start = self.run.entries * ENTRY;
        self.run.entries += 1;
        self.frame.words_mut()[start / 4..][..words.len()].copy_from_slice(words);
        start
    }

    fn way(&mut self, picture: usize, mask: Option<usize>, mixes: bool) -> Way {
        let key = (picture, mask.unwrap_or(picture));
        let list = match self.run.lists.get(&key) {
            Some(list) => *list,
            None => {
                // The target is the first one that was described.
                let list = self.entry(&[0, key.0 as u32, key.1 as u32]);
                self.run.lists.insert(key, list);
                list
            }
        };
        Way {
            list,
            has_mask: mask.is_some(),
            mixes,
        }
    }

    fn add(&mut self, way: Way, area: Rect, source: Source, in_mask: Point) {
        if self.run.way != Some(way) {
            self.draw_rest();
            let commands = &mut self.run.commands;
            let last = self.run.way.replace(way);
            if last.map(|last| last.has_mask) != Some(way.has_mask) {
                commands.use_program(self.programs[usize::from(way.has_mask)]);
            }
            if last.map(|last| last.mixes) != Some(way.mixes) {
                commands.mix(way.mixes);
            }
            commands.use_pictures(way.list);
        }
        let numbers = [source.by, in_mask, source.first, source.last];
        // The fourth corner follows from the others.
        let corners = [
            (area.right(), area.bottom()),
            (area.x, area.bottom()),
            (area.x, area.y),
        ];
        let start = (VERTICES + self.run.rectangles * 3 * VERTEX) / 4;
        let words = &mut self.frame.words_mut()[start..][..3 * VERTEX / 4];
        for (vertex, (x, y)) in words.chunks_exact_mut(VERTEX / 4).zip(corners) {
            (vertex[0], vertex[1]) = ((x as f32).to_bits(), (y as f32).to_bits());
            for (pair, point) in vertex[2..].chunks_exact_mut(2).zip(numbers) {
                (pair[0], pair[1]) = (point.x as u32, point.y as u32);
            }
        }
        self.run.rectangles += 1;
    }

    fn draw_rest(&mut self) {
        let count = self.run.rectangles - self.run.first;
        if count > 0 {
            self.run.commands.draw(self.run.first, count);
            self.run.first = self.run.rectangles;
        }
    }
}

#[derive(Clone, Copy)]
struct Target {
    place: Place,
    width: i32,
    height: i32,
}

impl Target {
    fn area(self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }
}

/// The GPU reads four rows at once of a picture without tiles, and draws four rows at once. If those
/// do not match, it reads all twice, and takes twice as long. This says how many rows a picture has to
/// start later for that, if its row `by` comes to the first row of the screen.
fn rows_to_leave_out(place: Place, height: i32, by: i32) -> i32 {
    const ROWS: i32 = 4;
    /// Smaller ones do not take long.
    const LEAST: i32 = 64;
    /// What the start of a picture without tiles has to be a multiple of
    const START: u32 = 64;
    if place.tiles == Tiles::None && place.row.is_multiple_of(START) && height >= LEAST {
        by.rem_euclid(ROWS)
    } else {
        0
    }
}

/// How much memory a copy of a picture takes
fn copy_len(width: i32, height: i32) -> usize {
    (width as usize * 4).next_multiple_of(ALIGNED) * height as usize
}

/// The three parts of a stretched length: from where to where, between which places of the picture,
/// and how far these are away.
fn lengths(length: i32, original: i32) -> [(i32, i32, i32, i32, i32); 3] {
    let half = (original / 2).min(length / 2);
    let (middle, end) = (original / 2, length - half);
    [
        (0, half, 0, original - 1, 0),
        (half, end, middle, middle, 0),
        (end, length, 0, original - 1, original - length),
    ]
}

impl Painter for GpuPainter {
    fn paint(&mut self, canvas: &mut Canvas, items: &[Item], damage: &Region) {
        let sizes = 1..=LONGEST;
        let place = canvas.place.filter(|_| {
            !self.is_broken && sizes.contains(&canvas.width) && sizes.contains(&canvas.height)
        });
        if let Some(place) = place {
            let target = Target {
                place,
                width: canvas.width,
                height: canvas.height,
            };
            let mut result = self.try_paint(target, items, damage);
            if let Err(error) = &result
                && self.renewed.is_none_or(|last| last.elapsed() > USUAL)
                && self.device.renew().is_ok()
            {
                eprintln!("The GPU starts again: {error}");
                self.renewed = Some(Instant::now());
                result = self.try_paint(target, items, damage);
            }
            match result {
                Ok(()) => return,
                Err(error) => {
                    eprintln!("The GPU cannot draw any more: {error}");
                    self.is_broken = true;
                    pixels::use_memory(None);
                }
            }
        }
        // The processor does not know tiles. Who made them has to look at `is_broken`.
        if canvas.place.is_none_or(|place| place.tiles == Tiles::None) {
            CpuPainter.paint(canvas, items, damage);
        }
    }

    fn is_broken(&self) -> bool {
        self.is_broken
    }
}
