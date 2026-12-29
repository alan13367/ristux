//! Pictures of programs that the engine reads directly, and the start of the next one, which is
//! when it goes over to another. So no picture is ever seen in parts.
//!
//! The engine does not look into the caches of the processor. What a program has drawn there is
//! written to memory before the engine gets the address.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use super::{
    CORNER, DIRECT, FORMATS, Intel, ON, PICTURES, PLANE, PLANE_ADDRESS, PLANE_OFFSET, PLANE_ROW,
    READ_AHEAD, Registers, TABLE_END, TABLE_FLUSH,
};
use crate::{
    console::picture::{Area, Framebuffer, TILE_ROW, TILE_ROWS},
    fs::special::new_id,
    memory::{address_space::SharedMemory, frame_allocator::FRAME_SIZE, paging},
    sched::{self, Event},
    time,
};

/// The address that the plane reads from now, and not only from the next picture on
const LIVE_ADDRESS: usize = 0x701ac;
/// The row that is sent now
const ROW: usize = 0x70000;
/// When the last picture ended, and the time now, both in microseconds
const PICTURE_TIME: usize = 0x70048;
const TIME: usize = 0x44070;
const INTERRUPTS: usize = 0x44200;
/// Those of the first pipe: which are kept back, which have come, and which are wanted
const KEPT: usize = 0x44404;
const COME: usize = 0x44408;
const WANTED: usize = 0x4440c;
/// Nobody serves the other parts of the display: ports, power, hot plugs, and the chipset.
const WANTED_BY_OTHERS: [usize; 4] = [0x4444c, 0x4446c, 0x4447c, 0xc400c];
const OF_PIPE: u32 = 1 << 16;
const NEXT_PICTURE: u32 = 1;

/// Addresses must be a multiple of this.
const ALIGN: usize = 256 << 10;
/// How the plane finds the pixels: row by row, or in tiles X
const TILES: u32 = 7 << 10;
const IN_TILES: u32 = 1 << 10;
/// The plane would look for tiles through a page table of their own, and show black without one.
/// With this it reads them as it reads rows.
const WAYS: usize = 0x42084;
const NO_TABLE_FOR_TILES: u32 = 1 << 30;
/// The longest time between two pictures
const PATIENCE: u64 = 100_000_000;

/// For the interrupt, and for those who do not wait for the lock of the screen: the registers, or
/// 0, the thread's event, and the picture of the kernel.
static REGISTERS: AtomicUsize = AtomicUsize::new(0);
static EVENT: AtomicUsize = AtomicUsize::new(0);
static OWN_ADDRESS: AtomicU32 = AtomicU32::new(0);
static OWN_ROW: AtomicU32 = AtomicU32::new(0);
/// How long a row takes, in nanoseconds, how many are shown, and how many there are.
static ROW_NANOS: AtomicU32 = AtomicU32::new(0);
static ROWS: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];

/// Memory of a program in the table of the engine.
pub struct Mapped {
    memory: Arc<SharedMemory>,
    frames: Vec<usize>,
    start: usize,
}

impl Mapped {
    fn end(&self) -> usize {
        (self.start + (self.frames.len() + READ_AHEAD) * FRAME_SIZE).next_multiple_of(ALIGN)
    }
}

/// What to wait for after a flip.
#[derive(Clone, Copy)]
pub struct Flip {
    address: u32,
    count: u32,
    is_same: bool,
}

fn registers() -> Option<Registers> {
    match REGISTERS.load(Ordering::Acquire) {
        0 => None,
        address => Some(Registers(address)),
    }
}

/// Allows the interrupt for the next picture, and no other of the display.
pub(super) fn start(registers: &Registers) {
    registers.write(WAYS, registers.read(WAYS) | NO_TABLE_FOR_TILES);
    registers.write(INTERRUPTS, 0);
    for register in WANTED_BY_OTHERS {
        registers.write(register, 0);
    }
    registers.write(KEPT, !0);
    registers.write(COME, !0);
    registers.write(COME, !0);
    registers.write(WANTED, NEXT_PICTURE);
    if EVENT.load(Ordering::Relaxed) == 0 {
        EVENT.store(new_id(), Ordering::Relaxed);
    }
    REGISTERS.store(registers.0, Ordering::Release);
    registers.write(INTERRUPTS, ON);
}

/// The display has an interrupt. It shares that of the GPU.
pub fn interrupt() {
    let Some(registers) = registers() else {
        return;
    };
    registers.write(INTERRUPTS, 0);
    if registers.read(INTERRUPTS) & OF_PIPE != 0 {
        let come = registers.read(COME);
        registers.write(COME, come);
        sched::notify(Event::Special(EVENT.load(Ordering::Relaxed)));
    }
    registers.write(INTERRUPTS, ON);
}

/// Shows the picture of the kernel again, from the next start on. It takes no lock, because the
/// kernel also does this when it stops.
pub fn show_own() {
    if let Some(registers) = registers() {
        registers.write(PLANE, registers.read(PLANE) & !TILES);
        registers.write(PLANE_ROW, OWN_ROW.load(Ordering::Relaxed));
        registers.write(PLANE_OFFSET, 0);
        registers.write(PLANE_ADDRESS, OWN_ADDRESS.load(Ordering::Relaxed));
    }
}

/// Waits until the engine reads the new picture. Returns when that was, in nanoseconds since the
/// start, and how many pictures there were.
pub fn wait(flip: Flip) -> (u64, u32) {
    let Some(registers) = registers() else {
        return (time::uptime_nanos(), 0);
    };
    let is_shown = || {
        registers.read(LIVE_ADDRESS) & !0xfff == flip.address
            && (!flip.is_same || registers.read(PICTURES) != flip.count)
    };
    let event = Event::Special(EVENT.load(Ordering::Relaxed));
    let start = time::uptime_nanos();
    registers.write(COME, NEXT_PICTURE);
    registers.write(KEPT, !NEXT_PICTURE);
    while !is_shown() && time::uptime_nanos() - start < PATIENCE {
        // Without interrupts, it looks when the time has come.
        let deadline = time::uptime_nanos() + until_next(&registers) + 200_000;
        let check = || is_shown().then_some(());
        let _ = sched::wait_without_signals(&[event], Some(deadline), check);
    }
    registers.write(KEPT, !0);
    let now = time::uptime_nanos();
    let passed = registers.read(TIME).wrapping_sub(registers.read(PICTURE_TIME));
    let passed = u64::from(passed) * 1000;
    let passed = if passed < PATIENCE { passed } else { 0 };
    (now - passed, registers.read(PICTURES))
}

/// The time until the engine has sent the last row.
fn until_next(registers: &Registers) -> u64 {
    let [shown, all] = [0, 1].map(|index| ROWS[index].load(Ordering::Relaxed));
    let row = registers.read(ROW) & 0xf_ffff;
    let rows = match row < shown {
        true => shown - row,
        false => all.saturating_sub(row) + shown,
    };
    u64::from(rows) * u64::from(ROW_NANOS.load(Ordering::Relaxed))
}

impl Intel {
    /// Remembers what the kernel shows itself, for `show_own`, and its times.
    pub fn remember(&self) {
        let (mode, picture) = (&self.shown.mode, &self.shown.picture);
        OWN_ADDRESS.store(picture.address, Ordering::Relaxed);
        OWN_ROW.store((picture.row / 64) as u32, Ordering::Relaxed);
        let nanos = u64::from(mode.across.total) * 1_000_000 / u64::from(mode.clock.max(1));
        ROW_NANOS.store(nanos as u32, Ordering::Relaxed);
        ROWS[0].store(mode.down.shown.into(), Ordering::Relaxed);
        ROWS[1].store(mode.down.total.into(), Ordering::Relaxed);
    }

    /// Whether the plane is set up as `show_plane` does it, also by the firmware.
    pub fn can_flip(&self) -> bool {
        const RED_FIRST: u32 = 1 << 20;
        let plane = self.registers.read(PLANE);
        plane & (ON | FORMATS | TILES & !IN_TILES | RED_FIRST) == ON | 4 << 24
    }

    pub fn flip_to(&mut self, framebuffer: &Framebuffer, areas: &[Area]) -> Option<Flip> {
        let picture = &self.shown.picture;
        let is_right = framebuffer.offset == 0
            && framebuffer.pitch.is_multiple_of(64)
            && framebuffer.pitch / 64 <= CORNER
            && framebuffer.width >= picture.width
            && framebuffer.height >= picture.height;
        if !is_right || !self.can_flip() {
            return None;
        }
        self.free_old();
        let index = self.find(framebuffer)?;
        let mapped = &self.mapped[index];
        if !mapped.memory.is_uncached() {
            let areas = areas.iter().filter_map(|area| area.clip(framebuffer));
            areas.for_each(|area| write_back(&mapped.frames, framebuffer, area));
        }
        // SAFETY: it only waits until everything above is in memory.
        unsafe { core::arch::x86_64::_mm_sfence() };
        let address = mapped.start as u32;
        let registers = &self.registers;
        let is_same = registers.read(PLANE_ADDRESS) & !0xfff == address;
        let (tiles, unit) = match framebuffer.is_tiled {
            true => (IN_TILES, TILE_ROW),
            false => (0, 64),
        };
        registers.write(PLANE, registers.read(PLANE) & !TILES | tiles);
        registers.write(PLANE_ROW, (framebuffer.pitch / unit) as u32);
        registers.write(PLANE_OFFSET, 0);
        registers.write(PLANE_ADDRESS, address);
        Some(Flip {
            address,
            count: registers.read(PICTURES),
            is_same,
        })
    }

    /// Finds the memory in the table, or adds it.
    fn find(&mut self, framebuffer: &Framebuffer) -> Option<usize> {
        let memory = &framebuffer.memory;
        let known = |mapped: &Mapped| Arc::ptr_eq(&mapped.memory, memory);
        if let Some(index) = self.mapped.iter().position(known) {
            return Some(index);
        }
        memory.fill(framebuffer.sandbox).ok()?;
        let frames = memory.frames(0, memory.len() / FRAME_SIZE).ok()?;
        let last = *frames.last()?;
        // What the caches have of it is older than the first flip.
        if !memory.is_uncached() {
            frames.iter().for_each(|frame| write_back_line(*frame, FRAME_SIZE));
        }
        let mut mapped = Mapped {
            memory: Arc::clone(memory),
            frames,
            start: DIRECT,
        };
        // They are sorted, and it takes the first hole that is large enough.
        let mut index = 0;
        while self.mapped.get(index).is_some_and(|other| other.start < mapped.end()) {
            mapped.start = self.mapped[index].end();
            index += 1;
        }
        if mapped.end() > TABLE_END {
            return None;
        }
        let first = mapped.start / FRAME_SIZE;
        let all = mapped.frames.iter().copied();
        // What is read behind the end is not shown, but must be there.
        for (place, frame) in all.chain([last; READ_AHEAD]).enumerate() {
            self.set_entry(first + place, Some(frame));
        }
        self.registers.write(TABLE_FLUSH, 1);
        self.registers.read(TABLE_FLUSH);
        self.mapped.insert(index, mapped);
        Some(index)
    }

    /// Removes what no program has any more and the engine does not read.
    pub fn free_old(&mut self) {
        if self.mapped.is_empty() {
            return;
        }
        let used = [LIVE_ADDRESS, PLANE_ADDRESS].map(|at| self.registers.read(at) as usize & !0xfff);
        let is_old = |mapped: &mut Mapped| {
            Arc::strong_count(&mapped.memory) == 1 && !used.contains(&mapped.start)
        };
        let old: Vec<Mapped> = self.mapped.extract_if(.., is_old).collect();
        if old.is_empty() {
            return;
        }
        for mapped in &old {
            let first = mapped.start / FRAME_SIZE;
            (0..mapped.frames.len() + READ_AHEAD).for_each(|at| self.set_entry(first + at, None));
        }
        self.registers.write(TABLE_FLUSH, 1);
        self.registers.read(TABLE_FLUSH);
    }
}

/// Writes what the caches have of an area to memory, where it stays in the caches, too, because
/// the program goes on drawing there.
fn write_back(frames: &[usize], framebuffer: &Framebuffer, area: Area) {
    let pitch = framebuffer.pitch;
    let (rows, start, len) = match framebuffer.is_tiled {
        // All tiles next to each other
        true => (TILE_ROWS, 0, pitch * TILE_ROWS),
        false => (1, area.left * 4, (area.right - area.left) * 4),
    };
    for y in (area.top / rows * rows..area.bottom).step_by(rows) {
        let mut at = (y * pitch + start) & !63;
        let end = y * pitch + start + len;
        while at < end {
            let Some(frame) = frames.get(at / FRAME_SIZE) else {
                return;
            };
            let len = (end - at).min(FRAME_SIZE - at % FRAME_SIZE);
            write_back_line(frame + at % FRAME_SIZE, len);
            at += len;
        }
    }
}

fn write_back_line(start: usize, len: usize) {
    let start = paging::phys_to_virt(start);
    // SAFETY: the physical map has the frame, which `Mapped` keeps.
    unsafe { paging::write_back(start, len) };
}
