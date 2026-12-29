//! The screen, as `/dev/dri/card0`.
//!
//! If the screen can read the memory of a program, there are two pictures. One is seen while the
//! next one is drawn, and they change places at the start of a new picture, so that nothing is seen
//! in parts. The kernel says when that has happened, which is also the time to draw the next one.
//! Otherwise there is one, and the kernel copies the parts that are new.
//!
//! If the GPU draws, the pictures are in its memory.

use std::{
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    geometry::Region,
    paint::Canvas,
    pixels::{Place, Tiles},
    system::{ask, halves, map, read_words, unmap},
};
use ristux_gpu::{Buffer, Device};
use ristux_settings::ScreenSize;

const GET_CAPABILITY: u32 = 0xc010_640c;
const GET_RESOURCES: u32 = 0xc040_64a0;
const SET_CRTC: u32 = 0xc068_64a2;
const GET_CONNECTOR: u32 = 0xc050_64a7;
const ADD_FRAMEBUFFER: u32 = 0xc068_64b8;
const FLIP: u32 = 0xc018_64b0;
const REPORT: u32 = 0xc018_64b1;
const CREATE_BUFFER: u32 = 0xc020_64b2;
const MAP_BUFFER: u32 = 0xc010_64b3;

const TAKE_BUFFER: u32 = 0xc00c_642e;
const REMOVE_FRAMEBUFFER: u32 = 0xc004_64af;
const REMOVE_BUFFER: u32 = 0xc004_64b4;

/// A size, as the kernel describes it.
type Mode = [u32; 17];

pub struct Screen {
    file: OwnedFd,
    /// Where the pictures are, if the GPU draws them
    device: Option<Arc<Device>>,
    crtc: u32,
    connector: u32,
    pictures: Vec<Picture>,
    /// The one that is drawn next. With only one, it is also the one that is seen.
    next: usize,
    pub width: i32,
    pub height: i32,
    /// In thousandths of a picture per second.
    pub rate: i32,
    /// All sizes that it can have.
    pub sizes: Vec<ScreenSize>,
    /// The kernel did not finish the last picture yet.
    is_busy: bool,
    /// When the last picture came onto the screen
    shown: Instant,
}

/// Memory for a picture.
struct Picture {
    framebuffer: u32,
    handle: u32,
    memory: Memory,
    row: usize,
    /// Where the other one is newer.
    old: Region,
    /// Where something was drawn since it was seen last.
    drawn: Region,
}

enum Memory {
    Screen(&'static mut [u32]),
    Gpu(Buffer, Tiles),
}

impl Memory {
    fn pixels(&self) -> &[u32] {
        match self {
            Self::Screen(pixels) => pixels,
            Self::Gpu(buffer, _) => buffer.words(),
        }
    }

    fn pixels_mut(&mut self) -> &mut [u32] {
        match self {
            Self::Screen(pixels) => pixels,
            Self::Gpu(buffer, _) => buffer.words_mut(),
        }
    }
}

fn size_of(mode: &Mode) -> ScreenSize {
    ScreenSize {
        width: (mode[1] & 0xffff) as i32,
        height: (mode[3] >> 16) as i32,
        rate: mode[6].max(1) as i32,
    }
}

/// The part that shows pictures, and the one for the cable.
fn parts(file: &OwnedFd) -> io::Result<Option<(u32, u32)>> {
    let (mut crtcs, mut connectors, mut encoders) = ([0u32; 4], [0u32; 4], [0u32; 4]);
    let mut words = [0; 16];
    [words[2], words[3]] = halves(crtcs.as_mut_ptr());
    [words[4], words[5]] = halves(connectors.as_mut_ptr());
    [words[6], words[7]] = halves(encoders.as_mut_ptr());
    words[9..12].fill(4);
    ask(file, GET_RESOURCES, &mut words)?;
    Ok((words[9] != 0 && words[10] != 0).then_some((crtcs[0], connectors[0])))
}

/// As many pictures as are of use. The kernel says whether it copies them.
fn pictures(
    file: &OwnedFd,
    device: Option<&Arc<Device>>,
    size: ScreenSize,
) -> io::Result<Vec<Picture>> {
    const IS_COPIED: u32 = 4;
    let mut words = [IS_COPIED, 0, 1, 0];
    let is_copied = ask(file, GET_CAPABILITY, &mut words).is_err() || words[2] != 0;
    let count = if is_copied { 1 } else { 2 };
    let mut pictures = Vec::with_capacity(count);
    for _ in 0..count {
        let picture = match device {
            // The kernel reads what it copies through the caches, and the screen does not.
            Some(device) => Picture::on_gpu(file, device, size, !is_copied),
            None => Picture::new(file, size),
        };
        match picture {
            Ok(picture) => pictures.push(picture),
            Err(error) => {
                remove(pictures, file);
                return Err(error);
            }
        }
    }
    Ok(pictures)
}

fn remove(pictures: Vec<Picture>, file: &OwnedFd) {
    pictures
        .into_iter()
        .for_each(|picture| picture.remove(file));
}

/// All sizes, with the one of now first.
fn modes(file: &OwnedFd, connector: u32) -> io::Result<Vec<Mode>> {
    let mut modes = [[0u32; 17]; 128];
    let mut words = [0; 20];
    [words[2], words[3]] = halves(modes.as_mut_ptr());
    words[8] = modes.len() as u32;
    words[12] = connector;
    ask(file, GET_CONNECTOR, &mut words)?;
    Ok(modes[..modes.len().min(words[8] as usize)].to_vec())
}

impl Picture {
    fn new(file: &OwnedFd, size: ScreenSize) -> io::Result<Self> {
        let (width, height) = (size.width as u32, size.height as u32);
        let mut buffer = [height, width, 32, 0, 0, 0, 0, 0];
        ask(file, CREATE_BUFFER, &mut buffer)?;
        let [_, _, _, _, handle, pitch, size, _] = buffer;
        let mut place = [handle, 0, 0, 0];
        ask(file, MAP_BUFFER, &mut place)?;
        let offset = u64::from(place[2]) | u64::from(place[3]) << 32;
        let memory = Memory::Screen(map(file, offset, size as usize)?);
        Self::with(file, memory, handle, [width, height, pitch])
    }

    fn on_gpu(
        file: &OwnedFd,
        device: &Arc<Device>,
        size: ScreenSize,
        is_for_screen: bool,
    ) -> io::Result<Self> {
        let (width, height) = (size.width as u32, size.height as u32);
        // The GPU draws several times as fast into tiles, whose rows have 512 bytes. A picture that
        // is only copied has rows as usual, for the kernel and for the processor.
        let (tiles, unit, rows) = match is_for_screen {
            true => (Tiles::X, 512, 8),
            false => (Tiles::None, 64, 1),
        };
        let pitch = (width * 4).next_multiple_of(unit);
        let len = pitch as usize * height.next_multiple_of(rows) as usize;
        let buffer = if is_for_screen {
            device.buffer_for_screen(len)?
        } else {
            device.buffer(len)?
        };
        let given = buffer.file()?;
        let mut words = [0, 0, given.as_raw_fd() as u32];
        ask(file, TAKE_BUFFER, &mut words)?;
        let memory = Memory::Gpu(buffer, tiles);
        Self::with(file, memory, words[0], [width, height, pitch])
    }

    fn with(
        file: &OwnedFd,
        memory: Memory,
        handle: u32,
        [width, height, pitch]: [u32; 3],
    ) -> io::Result<Self> {
        let mut words = [0; 26];
        words[1..4].copy_from_slice(&[width, height, u32::from_le_bytes(*b"XR24")]);
        (words[5], words[9]) = (handle, pitch);
        if let Memory::Gpu(_, Tiles::X) = memory {
            const HAS_ORDER: u32 = 2;
            (words[4], words[18], words[19]) = (HAS_ORDER, 1, 1 << 24);
        }
        ask(file, ADD_FRAMEBUFFER, &mut words)?;
        Ok(Self {
            framebuffer: words[0],
            handle,
            memory,
            row: pitch as usize / 4,
            old: Region::default(),
            drawn: Region::default(),
        })
    }

    fn place(&self) -> Option<Place> {
        match &self.memory {
            Memory::Screen(_) => None,
            Memory::Gpu(buffer, tiles) => Some(Place {
                address: buffer.address,
                row: self.row as u32 * 4,
                tiles: *tiles,
                is_shared: true,
            }),
        }
    }

    /// Copies what is newer in the last picture, besides what gets drawn anyway.
    fn catch_up(&mut self, last: &Self, damage: &Region) {
        let mut old = std::mem::take(&mut self.old);
        damage.rects().iter().for_each(|part| old.remove(*part));
        for part in old.rects() {
            for y in part.y..part.bottom() {
                let start = y as usize * self.row + part.x as usize;
                let row = start..start + part.width as usize;
                let from = &last.memory.pixels()[row.clone()];
                self.memory.pixels_mut()[row].copy_from_slice(from);
            }
            self.drawn.add(*part);
        }
    }

    fn remove(self, file: &OwnedFd) {
        let _ = ask(file, REMOVE_FRAMEBUFFER, &mut [self.framebuffer]);
        let _ = ask(file, REMOVE_BUFFER, &mut [self.handle]);
        if let Memory::Screen(pixels) = self.memory {
            unmap(pixels);
        }
    }
}

impl Screen {
    pub fn new(file: OwnedFd, mut device: Option<Arc<Device>>) -> io::Result<Self> {
        let nothing = || io::Error::other("the screen has no mode");
        let (crtc, connector) = parts(&file)?.ok_or_else(nothing)?;
        let modes = modes(&file, connector)?;
        let mode = modes.first().ok_or_else(nothing)?;
        let size = size_of(mode);
        let pictures = pictures(&file, device.as_ref(), size).or_else(|error| {
            // Whatever is wrong with the GPU, there is a screen.
            device.take().ok_or(error)?;
            pictures(&file, None, size)
        })?;
        let screen = Self {
            pictures,
            next: 0,
            file,
            device,
            crtc,
            connector,
            width: size.width,
            height: size.height,
            rate: size.rate * 1000,
            sizes: modes.iter().map(size_of).collect(),
            is_busy: false,
            shown: Instant::now(),
        };
        screen.show_mode(mode, &screen.pictures[0])?;
        Ok(screen)
    }

    fn show_mode(&self, mode: &Mode, picture: &Picture) -> io::Result<()> {
        let connectors = [self.connector];
        let mut words = [0; 26];
        [words[0], words[1]] = halves(connectors.as_ptr());
        (words[2], words[3], words[4], words[8]) = (1, self.crtc, picture.framebuffer, 1);
        words[9..].copy_from_slice(mode);
        ask(&self.file, SET_CRTC, &mut words)?;
        Ok(())
    }

    /// Changes the size. After an error, everything is as it was.
    pub fn change(&mut self, size: ScreenSize) -> io::Result<()> {
        let modes = modes(&self.file, self.connector)?;
        let mode = modes.iter().find(|mode| size_of(mode) == size);
        let mode = mode.ok_or_else(|| io::Error::other("the screen does not have it"))?;
        let pictures = pictures(&self.file, self.device.as_ref(), size)?;
        if let Err(error) = self.show_mode(mode, &pictures[0]) {
            remove(pictures, &self.file);
            return Err(error);
        }
        remove(std::mem::replace(&mut self.pictures, pictures), &self.file);
        self.next = 0;
        (self.width, self.height) = (size.width, size.height);
        self.rate = size.rate * 1000;
        Ok(())
    }

    pub fn is_on_gpu(&self) -> bool {
        self.device.is_some()
    }

    /// Takes the pictures out of the memory of the GPU, because it does not draw any more.
    pub fn leave_gpu(&mut self) -> io::Result<()> {
        self.device = None;
        self.change(self.size())
    }

    pub fn size(&self) -> ScreenSize {
        ScreenSize {
            width: self.width,
            height: self.height,
            rate: self.rate / 1000,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.is_busy
    }

    /// When to give up waiting for something new, if a program only wants to know the time of the next
    /// picture. Many ask for that right before they send one. If the screen were busy with nothing new
    /// then, theirs would come one picture too late.
    pub fn last_moment(&self) -> Instant {
        /// What it takes to show the same picture once more, and some rest
        const NEEDED: Duration = Duration::from_millis(3);
        let period = Duration::from_secs(1000) / self.rate.max(1000).unsigned_abs();
        self.shown + period.saturating_sub(NEEDED)
    }

    /// The next picture, and what has to be drawn in it now: `damage`, and with the GPU also what
    /// is only in the last picture. The processor copies that instead.
    pub fn canvas(&mut self, damage: &Region) -> (Canvas<'_>, Region) {
        let last = self.last();
        let mut damage = damage.clone();
        if self.device.is_some() {
            let old = std::mem::take(&mut self.pictures[self.next].old);
            old.rects().iter().for_each(|part| damage.add(*part));
        } else if let Ok([last, next]) = self.pictures.get_disjoint_mut([last, self.next]) {
            next.catch_up(last, &damage);
        }
        let next = &mut self.pictures[self.next];
        damage.rects().iter().for_each(|part| next.drawn.add(*part));
        let canvas = Canvas {
            width: self.width,
            height: self.height,
            row: next.row,
            place: next.place(),
            pixels: next.memory.pixels_mut(),
        };
        (canvas, damage)
    }

    /// The one that is seen, or will be next.
    fn last(&self) -> usize {
        (self.next + self.pictures.len() - 1) % self.pictures.len()
    }

    /// Shows what was drawn in these parts. `is_busy` until that has happened, also when there is
    /// nothing new, so that programs that only want to know the time of a picture get it.
    pub fn show(&mut self, damage: &Region) -> io::Result<()> {
        if damage.is_empty() {
            self.report(self.last(), &[[0, 0, 1, 1]])?;
            return self.flip(self.last());
        }
        let next = self.next;
        let drawn = std::mem::take(&mut self.pictures[next].drawn);
        let areas: Vec<[u16; 4]> = drawn
            .rects()
            .iter()
            .map(|area| [area.x, area.y, area.right(), area.bottom()].map(|side| side as u16))
            .collect();
        self.report(next, &areas)?;
        self.flip(next)?;
        for (index, picture) in self.pictures.iter_mut().enumerate() {
            if index != next {
                damage
                    .rects()
                    .iter()
                    .for_each(|part| picture.old.add(*part));
            }
        }
        self.next = (next + 1) % self.pictures.len();
        Ok(())
    }

    fn report(&self, picture: usize, areas: &[[u16; 4]]) -> io::Result<()> {
        let [low, high] = halves(areas.as_ptr());
        let framebuffer = self.pictures[picture].framebuffer;
        let mut report = [framebuffer, 0, 0, areas.len() as u32, low, high];
        ask(&self.file, REPORT, &mut report)
    }

    fn flip(&mut self, picture: usize) -> io::Result<()> {
        let framebuffer = self.pictures[picture].framebuffer;
        ask(&self.file, FLIP, &mut [self.crtc, framebuffer, 1, 0, 0, 0])?;
        self.is_busy = true;
        Ok(())
    }

    /// Takes the answers of the kernel. Returns whether the last picture is on the screen now.
    pub fn read(&mut self) -> bool {
        let mut words = [0; 16];
        let has_answer = matches!(read_words(&self.file, &mut words), Ok(4..));
        self.is_busy &= !has_answer;
        if has_answer {
            self.shown = Instant::now();
        }
        has_answer
    }
}

impl AsFd for Screen {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Rect;

    #[test]
    fn pictures_that_take_turns_have_the_same() {
        let picture = || Picture {
            framebuffer: 0,
            handle: 0,
            memory: Memory::Screen(vec![0; 20 * 10].leak()),
            row: 20,
            old: Region::default(),
            drawn: Region::default(),
        };
        let mut pictures = [picture(), picture()];
        let mut expected = vec![0; 20 * 10];
        let areas = [
            (0, 0, 9, 3),
            (4, 1, 9, 5),
            (4, 1, 9, 5),
            (19, 9, 1, 1),
            (0, 0, 20, 10),
            (2, 2, 3, 3),
        ];
        for (round, (x, y, width, height)) in areas.into_iter().enumerate() {
            let mut damage = Region::default();
            damage.add(Rect::new(x, y, width, height));
            let [last, next] = &mut pictures;
            next.catch_up(last, &damage);
            for (at, pixel) in expected.iter_mut().enumerate() {
                if damage.contains(crate::geometry::Point::new(at as i32 % 20, at as i32 / 20)) {
                    (*pixel, next.memory.pixels_mut()[at]) = (round as u32 + 1, round as u32 + 1);
                }
            }
            assert_eq!(next.memory.pixels(), expected, "round {round}");
            damage.rects().iter().for_each(|part| last.old.add(*part));
            pictures.swap(0, 1);
        }
    }
}
