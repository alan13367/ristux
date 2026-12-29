//! `ioctl` for `/dev/dri/card0`, with the numbers and structures of Linux.
//!
//! Lists work in two steps there: a program first asks for the counts, and then again with
//! memory for so many entries.

use alloc::{sync::Arc, vec::Vec};

use super::{EACCES, EBUSY, EINTR, EINVAL, EIO, ENOENT, EOPNOTSUPP, files, gpu};
use crate::{
    console::{
        self,
        picture::{self, Area},
    },
    drivers::{
        display::{CONNECTOR, CRTC, Display, ENCODER, LONGEST},
        screens::{self, Mode},
    },
    fs::{File, special::Special},
    memory::uaccess,
    process,
    sched::{self, Event},
    security::sandbox::Place,
};

const KIND: u64 = b'd' as u64;
const MODE_SIZE: usize = 68;
/// Formats with blue, green, red, and a byte that is ignored, also if it is for transparency.
const FORMATS: [u32; 2] = [u32::from_le_bytes(*b"XR24"), u32::from_le_bytes(*b"AR24")];
/// A framebuffer says how its pixels are ordered, and that they are in the tiles X of Intel.
const HAS_ORDER: u32 = 2;
const TILES: u64 = 1 << 56 | 1;

/// The structure of a request, which goes back to the program afterwards.
pub(super) struct Request<const N: usize> {
    addr: usize,
    /// What the program knows of it
    size: usize,
    bytes: [u8; N],
}

impl<const N: usize> Request<N> {
    pub(super) fn read(addr: usize) -> Result<Self, i64> {
        Self::read_part(addr, N)
    }

    /// Programs can be older or newer, with less or more in the structure. What is missing is 0.
    pub(super) fn read_part(addr: usize, size: usize) -> Result<Self, i64> {
        let size = size.min(N);
        let mut bytes = [0; N];
        uaccess::read_bytes(addr, &mut bytes[..size])?;
        Ok(Self { addr, size, bytes })
    }

    pub(super) fn get(&self, at: usize) -> u32 {
        let bytes = self.bytes[at..at + 4].try_into();
        u32::from_le_bytes(bytes.expect("four bytes"))
    }

    pub(super) fn get_long(&self, at: usize) -> u64 {
        u64::from(self.get(at)) | u64::from(self.get(at + 4)) << 32
    }

    pub(super) fn set(&mut self, at: usize, value: u32) {
        self.bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    pub(super) fn set_long(&mut self, at: usize, value: u64) {
        self.bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }

    /// Gives a list to the program if it has room for all of it, and says how long it is.
    fn list(&mut self, pointer: usize, count: usize, entries: &[u32]) -> Result<(), i64> {
        let room = self.get(count) as usize;
        if room >= entries.len() && !entries.is_empty() {
            let bytes: Vec<u8> = entries.iter().flat_map(|it| it.to_le_bytes()).collect();
            uaccess::write_bytes(self.get_long(pointer) as usize, &bytes)?;
        }
        self.set(count, entries.len() as u32);
        Ok(())
    }

    /// Gives a text to the program as far as it has room, and says how long it is.
    pub(super) fn text(&mut self, len: usize, text: &str) -> Result<(), i64> {
        let room = usize::try_from(self.get_long(len)).unwrap_or(usize::MAX);
        let part = &text.as_bytes()[..room.min(text.len())];
        let pointer = self.get_long(len + 8) as usize;
        if !part.is_empty() && pointer != 0 {
            uaccess::write_bytes(pointer, part)?;
        }
        self.set_long(len, text.len() as u64);
        Ok(())
    }

    pub(super) fn bytes_mut(&mut self) -> &mut [u8; N] {
        &mut self.bytes
    }

    pub(super) fn write(self) -> Result<u64, i64> {
        uaccess::write_bytes(self.addr, &self.bytes[..self.size])?;
        Ok(0)
    }
}

/// Answers a request about the screen, or gives nothing if the file is another one.
pub(super) fn ioctl(file: &File, request: u64, argp: usize) -> Option<Result<u64, i64>> {
    let Some(Special::Display(display)) = file.special() else {
        return None;
    };
    (request >> 8 & 0xff == KIND).then(|| {
        let waits = file.status_flags() & super::O_NONBLOCK == 0;
        answer(display, waits, request, argp)
    })
}

fn answer(display: &Display, waits: bool, request: u64, argp: usize) -> Result<u64, i64> {
    match request {
        0xc040_6400 => version(argp),
        0xc010_640c => capability(argp),
        // Those for planes and for changes of everything at once.
        0x4010_640d => Err(EOPNOTSUPP),
        // Otherwise, whoever got the file from another program could keep the screen for ever.
        0x641e | 0x641f if !files::user().may_administer() => Err(EACCES),
        0x641e => picture::become_master(display.console, display.id)
            .map(|()| 0)
            .map_err(files::errno),
        0x641f => picture::leave(display.console, display.id)
            .then_some(0)
            .ok_or(EINVAL),
        // The second is for any buffer, and there is only one kind.
        0xc004_64b4 | 0x4008_6409 => {
            let name = u32::from_le_bytes(uaccess::read_array(argp)?);
            display.remove_buffer(name).then_some(0).ok_or(EINVAL)
        }
        0xc020_64b2 => create_buffer(display, argp),
        // A buffer of the GPU, which is an open file
        0xc00c_642e => {
            let mut request = Request::<12>::read(argp)?;
            let buffer = gpu::buffer_of(request.get(8))?;
            let memory = Arc::clone(&buffer.memory);
            let name = display.add_memory(memory, buffer.size, own_place());
            request.set(0, name.map_err(files::errno)?);
            request.write()
        }
        0xc010_64b3 => {
            let mut request = Request::<16>::read(argp)?;
            let name = request.get(0);
            if !display.has_buffer(name) {
                return Err(ENOENT);
            }
            request.set_long(8, u64::from(name) << 32);
            request.write()
        }
        0xc040_64a0 => resources(display, argp),
        0xc014_64a6 => {
            let mut request = Request::<20>::read(argp)?;
            if request.get(0) != ENCODER {
                return Err(ENOENT);
            }
            // Its kind, the part that feeds it, and which ones could.
            for (at, value) in [(4, 0), (8, CRTC), (12, 1), (16, 1)] {
                request.set(at, value);
            }
            request.write()
        }
        0xc050_64a7 => connector(argp),
        0xc068_64a1 => {
            let mut request = Request::<104>::read(argp)?;
            if request.get(12) != CRTC {
                return Err(ENOENT);
            }
            let shown = display.shown();
            let (framebuffer, left, top) = shown.unwrap_or_default();
            request.set(16, framebuffer);
            request.set(20, left as u32);
            request.set(24, top as u32);
            request.set(28, 0);
            request.set(32, shown.is_some().into());
            let mode = shown.map_or([0; MODE_SIZE], |_| bytes_of(&modes().0[0], true));
            request.bytes[36..].copy_from_slice(&mode);
            request.write()
        }
        0xc068_64a2 => set_crtc(display, argp),
        0xc01c_64ae => {
            let mut request = Request::<28>::read(argp)?;
            if request.get(16) != 32 || !matches!(request.get(20), 24 | 32) {
                return Err(EINVAL);
            }
            let sizes = [request.get(4), request.get(8), request.get(12), 0];
            let name = display.add_framebuffer(request.get(24), sizes, false);
            request.set(0, name.map_err(files::errno)?);
            request.write()
        }
        0xc068_64b8 => {
            let mut request = Request::<104>::read(argp)?;
            // Only the flag that the order of the pixels is there, and no more than one buffer
            let is_tiled = match (request.get(16), request.get_long(72)) {
                (0, _) | (HAS_ORDER, 0) => false,
                (HAS_ORDER, TILES) => true,
                _ => return Err(EINVAL),
            };
            if !FORMATS.contains(&request.get(12))
                || [24, 28, 32].iter().any(|at| request.get(*at) != 0)
            {
                return Err(EINVAL);
            }
            let sizes = [4, 8, 36, 52].map(|at| request.get(at));
            let name = display.add_framebuffer(request.get(20), sizes, is_tiled);
            request.set(0, name.map_err(files::errno)?);
            request.write()
        }
        0xc004_64af => {
            let name = u32::from_le_bytes(uaccess::read_array(argp)?);
            display
                .remove_framebuffer(name)
                .map(|()| 0)
                .map_err(files::errno)
        }
        0xc018_64b0 => flip(display, argp),
        0xc018_64b1 => update(display, waits, argp),
        // There are no planes besides the one for the picture.
        0xc010_64b5 => {
            let mut request = Request::<16>::read(argp)?;
            request.list(0, 8, &[])?;
            request.write()
        }
        0xc020_64b9 => {
            let mut request = Request::<32>::read(argp)?;
            if !(CRTC..=CONNECTOR).contains(&request.get(20)) {
                return Err(ENOENT);
            }
            request.set(16, 0);
            request.write()
        }
        0xc040_64aa | 0xc010_64ac | 0xc020_64b6 => Err(ENOENT),
        _ => Err(EINVAL),
    }
}

fn version(argp: usize) -> Result<u64, i64> {
    let mut request = Request::<64>::read(argp)?;
    request.set(0, 1);
    request.set(4, 0);
    request.set(8, 0);
    request.text(16, "ristux")?;
    request.text(32, "0")?;
    request.text(48, "The screen")?;
    request.write()
}

fn capability(argp: usize) -> Result<u64, i64> {
    let mut request = Request::<16>::read(argp)?;
    let value = match request.get_long(0) {
        // Buffers in memory, times since the start of the computer, and the part of the screen in
        // each event
        0x1 | 0x6 | 0x12 => 1,
        // The bits of the best format
        0x3 => 24,
        // Buffers of others can come in, but none go out
        0x5 => 1,
        // The largest pointer that the hardware draws, which is none
        0x8 | 0x9 => 64,
        // Whether pictures are copied, so that a program should draw all in the same buffer
        0x4 => u64::from(!screens::can_flip()),
        // Framebuffers can say how their pixels are ordered.
        0x10 => 1,
        0x2 | 0x7 | 0x11 | 0x13 | 0x14 | 0x15 => 0,
        _ => return Err(EINVAL),
    };
    request.set_long(8, value);
    request.write()
}

fn own_place() -> Place {
    process::current_sandbox().map_or(0, |sandbox| sandbox.place())
}

fn create_buffer(display: &Display, argp: usize) -> Result<u64, i64> {
    let mut request = Request::<32>::read(argp)?;
    let [height, width, bits, flags] = [0, 4, 8, 12].map(|at| request.get(at) as usize);
    let sizes = 1..=LONGEST;
    if !sizes.contains(&width)
        || !sizes.contains(&height)
        || !matches!(bits, 8 | 16 | 24 | 32)
        || flags != 0
    {
        return Err(EINVAL);
    }
    let pitch = (width * bits / 8).next_multiple_of(64);
    let size = (pitch * height).next_multiple_of(4096);
    let name = display.add_buffer(size, own_place()).map_err(files::errno)?;
    request.set(16, name);
    request.set(20, pitch as u32);
    request.set_long(24, size as u64);
    let result = request.write();
    if result.is_err() {
        display.remove_buffer(name);
    }
    result
}

fn screen_size() -> (usize, usize) {
    console::surface().map_or((0, 0), |surface| (surface.width, surface.height))
}

/// The size and the rate of the screen.
fn now() -> (usize, usize, u32) {
    let mode = modes().0[0];
    (mode.width(), mode.height(), mode.rate())
}

/// The sizes that the screen can have, with the one that it has now first, and its own size in
/// millimeters. Without a driver there is only the one that the firmware has chosen, and its times
/// are made up.
fn modes() -> (Vec<Mode>, [u32; 2]) {
    match screens::describe() {
        Some(screen) => (screen.modes, screen.size),
        None => {
            let (width, height) = screen_size();
            (alloc::vec![Mode::plain(width, height)], [0; 2])
        }
    }
}

fn bytes_of(mode: &Mode, is_first: bool) -> [u8; MODE_SIZE] {
    const PREFERRED: u32 = 1 << 3;
    const DRIVER: u32 = 1 << 6;
    let mut bytes = [0; MODE_SIZE];
    bytes[..4].copy_from_slice(&mode.clock.to_le_bytes());
    for (at, times) in [(4, &mode.across), (14, &mode.down)] {
        let times = [times.shown, times.sync, times.sync_end, times.total];
        for (index, time) in times.iter().enumerate() {
            bytes[at + index * 2..][..2].copy_from_slice(&time.to_le_bytes());
        }
    }
    bytes[24..28].copy_from_slice(&mode.rate().to_le_bytes());
    // High signals have the bits 0 and 2, and low ones the bits after them.
    let flags = mode.is_high.map(|is_high| if is_high { 1_u32 } else { 2 });
    bytes[28..32].copy_from_slice(&(flags[0] | flags[1] << 2).to_le_bytes());
    let kind = if is_first { PREFERRED | DRIVER } else { DRIVER };
    bytes[32..36].copy_from_slice(&kind.to_le_bytes());
    let name = alloc::format!("{}x{}", mode.width(), mode.height());
    bytes[36..36 + name.len()].copy_from_slice(name.as_bytes());
    bytes
}

fn resources(display: &Display, argp: usize) -> Result<u64, i64> {
    let mut request = Request::<64>::read(argp)?;
    request.list(0, 32, &display.framebuffers())?;
    request.list(8, 36, &[CRTC])?;
    request.list(16, 40, &[CONNECTOR])?;
    request.list(24, 44, &[ENCODER])?;
    let (width, height) = screen_size();
    for (at, value) in [(48, width), (52, LONGEST), (56, height), (60, LONGEST)] {
        request.set(at, value as u32);
    }
    request.write()
}

fn connector(argp: usize) -> Result<u64, i64> {
    const CONNECTED: u32 = 1;
    const UNKNOWN: u32 = 1;
    let mut request = Request::<80>::read(argp)?;
    if request.get(48) != CONNECTOR {
        return Err(ENOENT);
    }
    let (modes, size) = modes();
    if request.get(32) as usize >= modes.len() {
        let bytes = modes.iter().enumerate();
        let bytes: Vec<u8> = bytes.flat_map(|(index, mode)| bytes_of(mode, index == 0)).collect();
        uaccess::write_bytes(request.get_long(8) as usize, &bytes)?;
    }
    request.set(32, modes.len() as u32);
    request.set(36, 0);
    request.list(0, 40, &[ENCODER])?;
    // If the monitor does not say how large it is, this is for 96 pixels in an inch.
    let (width, height) = screen_size();
    let millimeters = |pixels: usize| (pixels * 254 / 960) as u32;
    let [across, down] = match size {
        [0, _] | [_, 0] => [millimeters(width), millimeters(height)],
        size => size,
    };
    let values = [
        (44, ENCODER),
        (52, 0),
        (56, 1),
        (60, CONNECTED),
        (64, across),
        (68, down),
        (72, UNKNOWN),
        (76, 0),
    ];
    for (at, value) in values {
        request.set(at, value);
    }
    request.write()
}

/// Waits until the screen shows a change. That is soon, or not at all while another console is
/// in front.
fn wait(display: &Display, wanted: u64) -> Result<u64, i64> {
    let events = [Event::Special(display.id), Event::Terminal];
    sched::wait_for(&events, None, || {
        picture::is_shown(display.console, display.id, wanted).then_some(0)
    })
    .map_err(|_| EINTR)
}

fn check_master(display: &Display) -> Result<(), i64> {
    picture::is_master(display.console, display.id)
        .then_some(())
        .ok_or(EACCES)
}

fn set_crtc(display: &Display, argp: usize) -> Result<u64, i64> {
    const SAME_FRAMEBUFFER: u32 = u32::MAX;
    let request = Request::<104>::read(argp)?;
    check_master(display)?;
    if request.get(12) != CRTC {
        return Err(ENOENT);
    }
    let count = request.get(8);
    if request.get(32) == 0 {
        if count != 0 {
            return Err(EINVAL);
        }
        let wanted = picture::show(display.console, display.id, None).map_err(files::errno)?;
        return wait(display, wanted);
    }
    let size = |at: usize| {
        usize::from(u16::from_le_bytes([
            request.bytes[at],
            request.bytes[at + 1],
        ]))
    };
    let (width, height, rate) = (size(36 + 4), size(36 + 14), request.get(36 + 24));
    let is_known = modes()
        .0
        .iter()
        .any(|mode| (mode.width(), mode.height(), mode.rate()) == (width, height, rate));
    if count != 1 || !is_known {
        return Err(EINVAL);
    }
    let connector = uaccess::read_array(request.get_long(0) as usize)?;
    if u32::from_le_bytes(connector) != CONNECTOR {
        return Err(ENOENT);
    }
    let framebuffer = match request.get(16) {
        SAME_FRAMEBUFFER => {
            picture::current(display.console, display.id)
                .ok_or(EINVAL)?
                .0
        }
        name => display.framebuffer(name).map_err(files::errno)?,
    };
    let (left, top) = (request.get(20) as usize, request.get(24) as usize);
    if left + width > framebuffer.width || top + height > framebuffer.height {
        return Err(files::errno(crate::fs::VfsError::NoSpace));
    }
    if (width, height, rate) != now() {
        // Nobody changes the screen for the user of another console.
        if console::front() != display.console {
            return Err(EBUSY);
        }
        screens::show(width, height, rate).map_err(|_| EIO)?;
    }
    let picture = Some((framebuffer, left, top));
    let wanted = picture::show(display.console, display.id, picture).map_err(files::errno)?;
    wait(display, wanted)
}

fn flip(display: &Display, argp: usize) -> Result<u64, i64> {
    const EVENT: u32 = 1;
    let request = Request::<24>::read(argp)?;
    check_master(display)?;
    if request.get(8) & !EVENT != 0 || request.get(12) != 0 {
        return Err(EINVAL);
    }
    if request.get(0) != CRTC {
        return Err(ENOENT);
    }
    let user_data = (request.get(8) & EVENT != 0).then(|| request.get_long(16));
    display
        .flip(request.get(4), user_data)
        .map(|()| 0)
        .map_err(files::errno)
}

fn update(display: &Display, waits: bool, argp: usize) -> Result<u64, i64> {
    /// These say that the areas come in pairs, or that they get one color. Each is still an area
    /// that is new.
    const HINTS: u32 = 3;
    const MOST: usize = 256;
    let request = Request::<24>::read(argp)?;
    check_master(display)?;
    let framebuffer = display.framebuffer(request.get(0)).map_err(files::errno)?;
    let (count, pointer) = (request.get(12) as usize, request.get_long(16) as usize);
    if request.get(4) & !HINTS != 0 || count > MOST || (count == 0) != (pointer == 0) {
        return Err(EINVAL);
    }
    let areas: Vec<Area> = match count {
        0 => alloc::vec![framebuffer.whole()],
        _ => {
            let bytes = uaccess::read_vec(pointer, count * 8)?;
            bytes
                .as_chunks::<8>()
                .0
                .iter()
                .map(|clip| {
                    let side = |at: usize| u16::from_le_bytes([clip[at], clip[at + 1]]).into();
                    Area {
                        left: side(0),
                        top: side(2),
                        right: side(4),
                        bottom: side(6),
                    }
                })
                .collect()
        }
    };
    let wanted = picture::update(display.console, display.id, &framebuffer, &areas);
    let wanted = wanted.map_err(files::errno)?;
    if waits { wait(display, wanted) } else { Ok(0) }
}
