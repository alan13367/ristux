//! The screen, as `/dev/dri/card0`.
//!
//! There is one picture in memory. The kernel copies the parts that are new, and says when it is
//! done, which is also the time to draw the next one. So nothing is drawn while it copies.

use std::{
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
};

use crate::{
    geometry::Region,
    paint::Canvas,
    system::{ask, halves, map, read_words, unmap},
};
use ristux_settings::ScreenSize;

const GET_RESOURCES: u32 = 0xc040_64a0;
const SET_CRTC: u32 = 0xc068_64a2;
const GET_CONNECTOR: u32 = 0xc050_64a7;
const ADD_FRAMEBUFFER: u32 = 0xc068_64b8;
const FLIP: u32 = 0xc018_64b0;
const REPORT: u32 = 0xc018_64b1;
const CREATE_BUFFER: u32 = 0xc020_64b2;
const MAP_BUFFER: u32 = 0xc010_64b3;

const REMOVE_FRAMEBUFFER: u32 = 0xc004_64af;
const REMOVE_BUFFER: u32 = 0xc004_64b4;

/// A size, as the kernel describes it.
type Mode = [u32; 17];

pub struct Screen {
    file: OwnedFd,
    crtc: u32,
    connector: u32,
    picture: Picture,
    pub width: i32,
    pub height: i32,
    /// In thousandths of a picture per second.
    pub rate: i32,
    /// All sizes that it can have.
    pub sizes: Vec<ScreenSize>,
    /// The kernel did not finish the last picture yet.
    is_busy: bool,
}

/// Memory for a picture.
struct Picture {
    framebuffer: u32,
    handle: u32,
    pixels: &'static mut [u32],
    row: usize,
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
        let pixels = map(file, offset, size as usize)?;

        let mut words = [0; 26];
        words[1..4].copy_from_slice(&[width, height, u32::from_le_bytes(*b"XR24")]);
        (words[5], words[9]) = (handle, pitch);
        ask(file, ADD_FRAMEBUFFER, &mut words)?;
        Ok(Self {
            framebuffer: words[0],
            handle,
            pixels,
            row: pitch as usize / 4,
        })
    }

    fn remove(self, file: &OwnedFd) {
        let _ = ask(file, REMOVE_FRAMEBUFFER, &mut [self.framebuffer]);
        let _ = ask(file, REMOVE_BUFFER, &mut [self.handle]);
        unmap(self.pixels);
    }
}

impl Screen {
    pub fn new(file: OwnedFd) -> io::Result<Self> {
        let nothing = || io::Error::other("the screen has no mode");
        let (crtc, connector) = parts(&file)?.ok_or_else(nothing)?;
        let modes = modes(&file, connector)?;
        let mode = modes.first().ok_or_else(nothing)?;
        let size = size_of(mode);
        let screen = Self {
            picture: Picture::new(&file, size)?,
            file,
            crtc,
            connector,
            width: size.width,
            height: size.height,
            rate: size.rate * 1000,
            sizes: modes.iter().map(size_of).collect(),
            is_busy: false,
        };
        screen.show_mode(mode, &screen.picture)?;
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
        let picture = Picture::new(&self.file, size)?;
        if let Err(error) = self.show_mode(mode, &picture) {
            picture.remove(&self.file);
            return Err(error);
        }
        std::mem::replace(&mut self.picture, picture).remove(&self.file);
        (self.width, self.height) = (size.width, size.height);
        self.rate = size.rate * 1000;
        Ok(())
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

    pub fn canvas(&mut self) -> Canvas<'_> {
        Canvas {
            width: self.width,
            height: self.height,
            row: self.picture.row,
            pixels: self.picture.pixels,
        }
    }

    /// Shows what was drawn in these parts. `is_busy` until that has happened, also when there is
    /// nothing new, so that programs that only want to know the time of a picture get it.
    pub fn show(&mut self, damage: &Region) -> io::Result<()> {
        let mut areas: Vec<[u16; 4]> = damage
            .rects()
            .iter()
            .map(|area| [area.x, area.y, area.right(), area.bottom()].map(|side| side as u16))
            .collect();
        if areas.is_empty() {
            areas.push([0, 0, 1, 1]);
        }
        let [low, high] = halves(areas.as_ptr());
        let mut report = [self.picture.framebuffer, 0, 0, areas.len() as u32, low, high];
        ask(&self.file, REPORT, &mut report)?;
        ask(
            &self.file,
            FLIP,
            &mut [self.crtc, self.picture.framebuffer, 1, 0, 0, 0],
        )?;
        self.is_busy = true;
        Ok(())
    }

    /// Takes the answers of the kernel. Returns whether the last picture is on the screen now.
    pub fn read(&mut self) -> bool {
        let mut words = [0; 16];
        let has_answer = matches!(read_words(&self.file, &mut words), Ok(4..));
        self.is_busy &= !has_answer;
        has_answer
    }
}

impl AsFd for Screen {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}
