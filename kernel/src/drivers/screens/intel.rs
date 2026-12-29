//! The display engine in Intel's processors of the 12th generation with "display 13", as in the
//! N150. It is for one monitor with HDMI at a port with a "combo PHY", and only changes what the
//! firmware has set up: `docs/drivers.md` says how, and what is missing.
//!
//! Intel publishes manuals for this. The order of the steps, and the values without a name, are
//! those of the driver of Linux, whose registers were read on the same computer.

mod cold;
pub mod flips;
mod sound;

use alloc::{boxed::Box, string::String, vec::Vec};
use core::{hint, ptr};

use ristux_monitor::{Edid, Mode, about_picture, about_ultra_hd, intel};

use super::{Chip, Sink};
use flips::Flip;
use crate::{
    arch::x86_64::tsc,
    console::picture::{Area, Framebuffer},
    drivers::{framebuffer::Surface, pci, pci::PciDevice},
    memory::{
        frame_allocator::{self, FRAME_SIZE},
        paging::{self, DeviceMemory},
    },
    sched,
};

pub const VENDOR: u16 = 0x8086;
/// Alder Lake-N and Twin Lake. Others of this generation have the same engine, but nobody has
/// tried them.
pub const DEVICES: &[u16] = &[0x46d0, 0x46d1, 0x46d2, 0x46d3, 0x46d4];

const REGISTERS_SIZE: usize = 0x20_0000;
/// The clock that everything in the engine is made of, in kHz.
const REFERENCE: u32 = 38_400;
/// Where the table is that tells the engine which frames its addresses mean.
const TABLE: usize = 0x80_0000;
/// The firmware has its picture at the start, so this is far behind it.
const PICTURE: usize = 256 << 20;
/// Room for 4096 times 2304 pixels
const PICTURE_SIZE: usize = 36 << 20;
/// Where memory of programs is, and the end of that. The GPU has what is behind it.
const DIRECT: usize = 320 << 20;
const TABLE_END: usize = 512 << 20;
/// The largest number for a place in memory in a register of the plane
const CORNER: usize = 0x7ff;
/// The bits of `PLANE` for the kind of its pixels
const FORMATS: u32 = 0x1f << 23;
/// The engine can read a bit more than the picture.
const READ_AHEAD: usize = 256;

// The clock of the engine itself
const CORE_CLOCK: usize = 0x46000;
const CORE_PLL: usize = 0x46070;
const POWER_MAILBOX: usize = 0x138124;
const POWER_DATA: usize = 0x138128;
const POWER_DATA_1: usize = 0x13812c;
// The clocks of the ports
const PLL_ENABLE: usize = 0x46010;
const PLL_NUMBERS: usize = 0x164284;
const PORT_CLOCKS: usize = 0x164280;
const TRANSCODER_CLOCK: usize = 0x46140;
// The transcoder, which gives a picture its times
const HORIZONTAL: usize = 0x60000;
const SYNC_SHIFT: usize = 0x60028;
const REPEAT: usize = 0x6002c;
const LATENCY: usize = 0x6007c;
const MESSAGES: usize = 0x60200;
const PICTURE_MESSAGE: usize = 0x60220;
const VENDOR_MESSAGE: usize = 0x60260;
const FUNCTION: usize = 0x60400;
const FUNCTION_2: usize = 0x60404;
const CONFIGURATION: usize = 0x70008;
/// From one to the next transcoder
const NEXT: usize = 0x1000;
// The pipe, which puts a picture together
const SOURCE: usize = 0x6001c;
const SLOTS: usize = 0x70028;
const PIPE: usize = 0x70030;
const PICTURES: usize = 0x70040;
/// Remembers when memory came too late. Writing the bits clears them.
const PIPE_STATUS: usize = 0x70058;
const CAME_LATE: u32 = 1 << 31;
const CURSOR: usize = 0x70080;
const SCALERS: [usize; 2] = [0x68180, 0x68280];
const SCALER_PLACE: usize = 0x10;
const SCALER_SIZE: usize = 0xc;
const LINE_TIME: usize = 0x45270;
// The plane, which reads it from memory
const PLANE: usize = 0x70180;
const PLANE_ROW: usize = 0x70188;
const PLANE_PLACE: usize = 0x7018c;
const PLANE_SIZE: usize = 0x70190;
const PLANE_ADDRESS: usize = 0x7019c;
const PLANE_ALPHA: usize = 0x701a0;
const PLANE_OFFSET: usize = 0x701a4;
const PLANE_COLORS: usize = 0x701cc;
const RESERVES: usize = 0x70240;
const RESERVE_FROZEN: usize = 0x70258;
const RESERVE_FROZEN_CHANGE: usize = 0x7025c;
const RESERVE_CHANGE: usize = 0x70268;
const PLANE_BUFFER: usize = 0x7027c;
// The port and the bus to the monitor
const PORT: usize = 0x64000;
const PLUGS: usize = 0xc4030;
const BUS: usize = 0xc5100;
const BUS_COMMAND: usize = 0xc5104;
const BUS_STATUS: usize = 0xc5108;
const BUS_DATA: usize = 0xc510c;
const BUS_INTERRUPTS: usize = 0xc5110;
const TABLE_FLUSH: usize = 0x10_1008;

const ON: u32 = 1 << 31;
/// In most registers the next bit says whether it is on by now.
const IS_ON: u32 = 1 << 30;

/// The addresses at which a monitor answers.
const EDID_ADDRESS: u8 = 0x50;
const HDMI_2_ADDRESS: u8 = 0x54;
/// The register there for how bits come: mixed, and with a clock of a quarter of the speed.
const WAY: u8 = 0x20;
const FAST_WAY: u8 = 0b11;

struct Registers(usize);

/// What there is to show, so that it can come back.
#[derive(Clone)]
struct Shown {
    mode: Mode,
    /// The picture is this large, and gets enlarged if the mode is larger.
    picture: Picture,
}

#[derive(Clone, Copy)]
struct Picture {
    width: usize,
    height: usize,
    /// In bytes
    row: usize,
    address: u32,
}

struct Intel {
    registers: Registers,
    /// The table of the engine, which is mapped as a whole.
    table: usize,
    /// 0 or 1 for the first or second port, and the clock that it uses.
    port: usize,
    pll: usize,
    shown: Shown,
    /// The scaler and its place as the firmware has set them.
    scaler: [u32; 3],
    /// When to ask the monitor whether it gets the picture, in nanoseconds since the start.
    asks_at: Option<u64>,
    /// How many pictures there were at some time, to find out how many it sends.
    count: (u32, u64),
    /// The monitor did not answer when it should have been told how a fast picture is sent. TVs are
    /// like that until somebody turns them on. This is when to try again.
    tells_at: Option<u64>,
    /// Our own memory for a picture, and how many bytes of it have pages.
    memory: usize,
    len: usize,
    /// Memory of programs that it can read, sorted by address.
    mapped: Vec<flips::Mapped>,
    /// Somebody wants to play sound on the monitor.
    has_sound: bool,
}

impl Registers {
    fn read(&self, register: usize) -> u32 {
        // SAFETY: the registers are mapped, and nothing happens when one is read.
        unsafe { ptr::read_volatile((self.0 + register) as *const u32) }
    }

    fn write(&self, register: usize, value: u32) {
        // SAFETY: the registers are mapped. The engine only reads the memory that its table names.
        unsafe { ptr::write_volatile((self.0 + register) as *mut u32, value) }
    }

    fn change(&self, register: usize, clear: u32, set: u32) {
        self.write(register, self.read(register) & !clear | set);
    }

    /// Waits up to some milliseconds until the bits have a value.
    fn wait(&self, register: usize, bits: u32, value: u32, millis: u64) -> bool {
        sched::poll_until(millis, || self.read(register) & bits == value)
    }

    /// Waits until the engine has begun with another picture.
    fn next_picture(&self) -> bool {
        let before = self.read(PICTURES);
        sched::poll_until(100, || self.read(PICTURES) != before)
    }
}

pub fn start(device: &PciDevice) -> Result<String, &'static str> {
    const MEMORY_SIZE: usize = 256 << 20;
    let is_cold = cold::is_wanted();
    if !is_cold && !super::is_of(device, 2, MEMORY_SIZE) {
        return Err("the picture is not from it");
    }
    let base = device.memory_bar(0).ok_or("it has no registers")?;
    let map = |start, len| paging::map_device(start, len, DeviceMemory::Uncached);
    let registers = map(base, REGISTERS_SIZE).map_err(|_| "its registers cannot be mapped")?;
    let registers = Registers(registers);
    if is_cold {
        return start_cold(device, base, registers);
    }
    let function = registers.read(FUNCTION);
    let port = (function >> 27 & 0xf) as usize;
    crate::println!(
        "intel-display: function {:#x}, transcoders {:x?}, core clock {:#x} {:#x}, port \
         clocks {:#x}, scalers {:x?}, plane {:#x}, buffer {:#x}, bus {:#x}",
        function,
        [1, 2, 3].map(|index| registers.read(FUNCTION + index * NEXT)),
        registers.read(CORE_CLOCK),
        registers.read(CORE_PLL),
        registers.read(PORT_CLOCKS),
        SCALERS.map(|scaler| registers.read(scaler)),
        registers.read(PLANE),
        registers.read(PLANE_BUFFER),
        registers.read(0x4438c),
    );
    let is_other_on = (1..4).any(|index| registers.read(FUNCTION + index * NEXT) & ON != 0);
    if function & ON == 0 || is_other_on {
        return Err("the firmware does not show one picture on one monitor");
    }
    // The modes 0 and 1 are HDMI and DVI.
    if !matches!(port, 1 | 2) || function >> 24 & 7 > 1 {
        return Err("the monitor is not at one of the first two ports with HDMI");
    }
    let port = port - 1;
    let pll = (registers.read(PORT_CLOCKS) >> (port * 2) & 3) as usize;
    if pll > 1 {
        return Err("the port has a clock that is not known");
    }
    let shown = shown(&registers, function).ok_or("the firmware's picture is not understood")?;
    let scaler = SCALERS[0];
    let scaler = [scaler, scaler - SCALER_PLACE, scaler - SCALER_SIZE];
    let scaler = scaler.map(|register| registers.read(register));
    pci::enable_bus_master(device);
    let size = (shown.picture.width, shown.picture.height);
    crate::println!(
        "intel-display: port {}, clock {}, {}x{} at {} Hz with a picture of {}x{}.",
        ["A", "B"][port],
        pll,
        shown.mode.width(),
        shown.mode.height(),
        shown.mode.rate(),
        size.0,
        size.1
    );
    let mut chip = Intel::new(base, registers, port, pll, shown, scaler)?;
    chip.remember();
    // The firmware has told it, unless it was off then.
    if chip.shown.mode.clock > intel::FAST {
        chip.tells_at = (!chip.knows_how()).then(later);
    }
    Ok(super::add(Box::new(chip), size))
}

/// For tests of the real chip in a virtual machine: shows 1920x1080 without any firmware.
fn start_cold(
    device: &PciDevice,
    base: usize,
    registers: Registers,
) -> Result<String, &'static str> {
    let mode = Mode::of_tv(16).ok_or("there is no usual size")?;
    let picture = Picture {
        width: mode.width(),
        height: mode.height(),
        row: mode.width() * 4,
        address: PICTURE as u32,
    };
    pci::enable_bus_master(device);
    let shown = Shown { mode, picture };
    let mut chip = Intel::new(base, registers, cold::PORT, 0, shown, [0; 3])?;
    cold::start(&chip, mode.clock)?;
    let monitor = Edid::parse(&chip.monitor()).unwrap_or_default();
    let surface = chip.show_as(&mode, &monitor, false)?;
    crate::console::use_surface(surface);
    Ok(super::add(Box::new(chip), (mode.width(), mode.height())))
}

/// The time in some seconds.
fn later() -> u64 {
    crate::time::uptime_nanos() + 3_000_000_000
}

/// Reads from the registers what the firmware shows.
fn shown(registers: &Registers, function: u32) -> Option<Shown> {
    let pair = |index: usize| {
        let value = registers.read(HORIZONTAL + index * 4);
        [value as u16, (value >> 16) as u16].map(|value| value.wrapping_add(1))
    };
    let [[width, total], [sync, sync_end]] = [pair(0), pair(2)];
    let [[height, total_down], [sync_down, sync_end_down]] = [pair(3), pair(5)];
    let [picture_height, picture_width] = pair(7);
    let pll = registers.read(PORT_CLOCKS) >> ((function >> 27 & 0xf) - 1) * 2 & 1;
    let numbers = [0, 4].map(|at| registers.read(PLL_NUMBERS + pll as usize * 8 + at));
    let times = |shown, sync, sync_end, total| ristux_monitor::Times {
        shown,
        sync,
        sync_end,
        total,
    };
    let mode = Mode {
        clock: intel::pixels(numbers)?,
        across: times(width, sync, sync_end, total),
        down: times(height, sync_down, sync_end_down, total_down),
        is_high: [function & 1 << 16 != 0, function & 1 << 17 != 0],
        code: 0,
    };
    let row = registers.read(PLANE_ROW) as usize * 64;
    let (width, height) = (picture_width.into(), picture_height.into());
    let is_plain = registers.read(PLANE) & ON != 0 && row >= width * 4 && height > 0;
    is_plain.then(|| Shown {
        mode: mode.with_code(),
        picture: Picture {
            width,
            height,
            row,
            address: registers.read(PLANE_ADDRESS) & !0xfff,
        },
    })
}

impl Intel {
    fn new(
        base: usize,
        registers: Registers,
        port: usize,
        pll: usize,
        shown: Shown,
        scaler: [u32; 3],
    ) -> Result<Self, &'static str> {
        const TABLE_SIZE: usize = TABLE_END / FRAME_SIZE * 8;
        let table = paging::map_device(base + TABLE, TABLE_SIZE, DeviceMemory::Uncached);
        let memory = paging::reserve_picture(PICTURE_SIZE);
        flips::start(&registers);
        Ok(Self {
            registers,
            table: table.map_err(|_| "its table cannot be mapped")?,
            port,
            pll,
            shown,
            scaler,
            asks_at: None,
            count: (0, 0),
            tells_at: None,
            memory: memory.map_err(|_| "there is no address left")?,
            len: 0,
            mapped: Vec::new(),
            has_sound: false,
        })
    }

    fn set_entry(&self, index: usize, frame: Option<usize>) {
        const IS_THERE: u64 = 1;
        assert!(index < TABLE_END / FRAME_SIZE);
        let entry = (self.table + index * 8) as *mut u64;
        let value = frame.map_or(0, |frame| frame as u64 | IS_THERE);
        // SAFETY: `new` has mapped the table up to there.
        unsafe { ptr::write_volatile(entry, value) };
    }

    fn port_register(&self) -> usize {
        PORT + self.port * 0x100
    }

    /// Talks to the monitor over the slow bus in the cable. The bytes are read after `index`.
    fn receive(&self, address: u8, index: u8, bytes: &mut [u8]) -> Result<(), &'static str> {
        const READ: u32 = 1;
        const WAIT_AFTER: u32 = 1 << 25;
        const WITH_INDEX: u32 = 2 << 25;
        const GO: u32 = 1 << 30;
        const IS_READY: u32 = 1 << 11;
        const IS_WAITING: u32 = 1 << 14;
        let command = GO
            | WAIT_AFTER
            | WITH_INDEX
            | u32::from(index) << 8
            | (bytes.len() as u32) << 16
            | u32::from(address) << 1
            | READ;
        self.talk(|| {
            self.registers.write(BUS_COMMAND, command);
            for bytes in bytes.chunks_mut(4) {
                self.answer(IS_READY)?;
                let data = self.registers.read(BUS_DATA).to_le_bytes();
                bytes.copy_from_slice(&data[..bytes.len()]);
            }
            self.answer(IS_WAITING)
        })
    }

    /// Sets one register of a monitor.
    fn send(&self, address: u8, index: u8, value: u8) -> Result<(), &'static str> {
        const COMMAND: u32 = 1 << 30 | 1 << 25 | 2 << 16;
        const IS_WAITING: u32 = 1 << 14;
        self.talk(|| {
            let data = u32::from_le_bytes([index, value, 0, 0]);
            self.registers.write(BUS_DATA, data);
            let command = COMMAND | u32::from(address) << 1;
            self.registers.write(BUS_COMMAND, command);
            self.answer(IS_WAITING)
        })
    }

    fn answer(&self, wanted: u32) -> Result<(), &'static str> {
        const IS_REFUSED: u32 = 1 << 10;
        let mut status = 0;
        let has_answer = sched::poll_until(50, || {
            status = self.registers.read(BUS_STATUS);
            status & (wanted | IS_REFUSED) != 0
        });
        match has_answer {
            true if status & IS_REFUSED == 0 => Ok(()),
            true => Err("the monitor does not answer"),
            false => Err("the bus to the monitor is stuck"),
        }
    }

    fn talk(
        &self,
        mut talk: impl FnMut() -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        const STOP: u32 = 1 << 30 | 4 << 25;
        const CLEAR: u32 = 1 << 31;
        const IS_ACTIVE: u32 = 1 << 9;
        let registers = &self.registers;
        let mut result = Ok(());
        // Some adapters do not answer the first time.
        for _ in 0..2 {
            registers.write(BUS_INTERRUPTS, 0);
            // The pins are counted from 1, and the speed is 100 kHz.
            registers.write(BUS, self.port as u32 + 1);
            result = talk();
            if result.is_ok() {
                registers.write(BUS_COMMAND, STOP);
            }
            registers.wait(BUS_STATUS, IS_ACTIVE, 0, 20);
            if result.is_err() {
                registers.write(BUS_COMMAND, CLEAR);
                registers.write(BUS_COMMAND, 0);
            }
            registers.write(BUS, 0);
            if result.is_ok() {
                break;
            }
        }
        result
    }

    fn start_watch(&mut self) {
        let now = crate::time::uptime_nanos();
        self.count = (self.registers.read(PICTURES), now);
        self.registers.write(PIPE_STATUS, CAME_LATE);
        // TVs need some time until they show it.
        self.asks_at = Some(later());
    }

    /// Writes down whether a new size really works.
    fn watch(&self) {
        let (count, start) = self.count;
        let count = u64::from(self.registers.read(PICTURES).wrapping_sub(count));
        let passed = (crate::time::uptime_nanos() - start).max(1);
        let rate = count * 100_000_000_000 / passed;
        let is_late = self.registers.read(PIPE_STATUS) & CAME_LATE != 0;
        crate::println!(
            "intel-display: {}.{:02} pictures in a second, {} gaps.",
            rate / 100,
            rate % 100,
            if is_late { "with" } else { "without" }
        );
        self.ask_monitor();
    }

    /// Writes down what a monitor with HDMI 2 says about the signal. The chip cannot know whether
    /// anything arrives.
    fn ask_monitor(&self) {
        const SCRAMBLING: u8 = 0x21;
        const SIGNAL: u8 = 0x40;
        const ERRORS: u8 = 0x50;
        let (mut scrambling, mut signal, mut errors) = ([0; 1], [0; 1], [0; 6]);
        let result = self
            .receive(HDMI_2_ADDRESS, SCRAMBLING, &mut scrambling)
            .and_then(|()| self.receive(HDMI_2_ADDRESS, SIGNAL, &mut signal))
            .and_then(|()| self.receive(HDMI_2_ADDRESS, ERRORS, &mut errors));
        // Not all have them, and one that is off does not answer.
        if result.is_err() {
            return;
        }
        // The highest bit says whether it counts them.
        let errors = errors.as_chunks::<2>().0.iter().map(|count| u16::from_le_bytes(*count));
        let errors = errors.map(|count| (count & 0x8000 != 0).then_some(count & 0x7fff));
        crate::println!(
            "intel-display: the monitor has {} clock, {} of 3 channels, {} scrambling, and \
             these errors: {:?}.",
            if signal[0] & 1 != 0 { "a" } else { "no" },
            (signal[0] >> 1 & 7).count_ones(),
            if scrambling[0] & 1 != 0 { "with" } else { "no" },
            errors.collect::<Vec<_>>()
        );
    }

    /// Makes sure that our own memory is large enough.
    fn make_room(&mut self, len: usize) -> Result<(), &'static str> {
        if len > PICTURE_SIZE {
            return Err("the picture is too large");
        }
        while self.len < len {
            let frame = frame_allocator::allocate_highest_frame().ok_or("there is no memory")?;
            // SAFETY: nobody else knows this frame, and the address is ours.
            let is_added = unsafe {
                ptr::write_bytes(paging::phys_to_virt(frame.start) as *mut u8, 0, FRAME_SIZE);
                paging::add_to_picture(self.memory + self.len, frame)
            };
            if is_added.is_err() {
                frame_allocator::free_frame(frame);
                return Err("there is no memory");
            }
            let index = self.len / FRAME_SIZE;
            let first = PICTURE / FRAME_SIZE + index;
            self.set_entry(first, Some(frame.start));
            self.len += FRAME_SIZE;
            // What is read behind the end is not shown, but must be there.
            if self.len >= len {
                let ahead = first + 1..=first + READ_AHEAD;
                ahead.for_each(|index| self.set_entry(index, Some(frame.start)));
            }
        }
        self.registers.write(TABLE_FLUSH, 1);
        self.registers.read(TABLE_FLUSH);
        Ok(())
    }

    /// Makes the engine itself fast enough. It takes two pixels at a time. Nothing may be shown.
    fn core_clock(&self) -> u32 {
        let registers = &self.registers;
        let ratio = registers.read(CORE_PLL) & 0xff;
        // The clock is half of that of the PLL, divided once more by 1, 1.5, 2, or 4. Without a
        // ratio there is none.
        let divided = REFERENCE * ratio / 2;
        match registers.read(CORE_CLOCK) >> 22 & 3 {
            0 => divided,
            1 => divided * 2 / 3,
            2 => divided / 2,
            _ => divided / 4,
        }
    }

    fn speed_up(&self, pixels: u32) -> Result<(), &'static str> {
        const NO_PIPE: u32 = 7 << 19;
        const CLOCK: u32 = 7;
        const PREPARE: u32 = 3;
        let registers = &self.registers;
        let wanted = pixels.div_ceil(2).max(sound::SLOWEST_CORE);
        if self.core_clock() >= wanted {
            return Ok(());
        }
        // With the voltage that each needs
        let (ratio, voltage) = [(16, 0), (29, 2), (34, 3)]
            .into_iter()
            .find(|(ratio, _)| REFERENCE * ratio / 2 >= wanted)
            .ok_or("the engine is too slow for it")?;
        let is_ready = sched::poll_until(3, || {
            self.ask_power(CLOCK, PREPARE)
                .is_ok_and(|answer| answer & 1 != 0)
        });
        if !is_ready {
            return Err("the voltage cannot be changed");
        }
        let clock = REFERENCE * ratio / 2;
        registers.change(CORE_PLL, ON, 0);
        let is_off = registers.wait(CORE_PLL, IS_ON, 0, 1);
        registers.write(CORE_PLL, ratio);
        registers.write(CORE_PLL, ratio | ON);
        let is_on = registers.wait(CORE_PLL, IS_ON, IS_ON, 1);
        // The time of a microsecond, in halves of a megahertz
        registers.write(CORE_CLOCK, NO_PIPE | (clock - 1000 + 250) / 500);
        self.ask_power(CLOCK, voltage)?;
        if self.has_sound {
            self.tell_time();
        }
        if is_off && is_on {
            Ok(())
        } else {
            Err("the clock of the engine does not start")
        }
    }

    /// Asks the part of the processor that gives power.
    fn ask_power(&self, what: u32, value: u32) -> Result<u32, &'static str> {
        const ERROR: &str = "the power control does not answer";
        let registers = &self.registers;
        if !registers.wait(POWER_MAILBOX, ON, 0, 1) {
            return Err(ERROR);
        }
        registers.write(POWER_DATA, value);
        registers.write(POWER_DATA_1, 0);
        registers.write(POWER_MAILBOX, ON | what);
        if !registers.wait(POWER_MAILBOX, ON, 0, 10) || registers.read(POWER_MAILBOX) & 0xff != 0 {
            return Err(ERROR);
        }
        Ok(registers.read(POWER_DATA))
    }

    /// The plane reads nothing more afterwards.
    fn hide(&self) {
        for register in [PLANE, PLANE_ADDRESS, CURSOR, CURSOR + 4] {
            self.registers.write(register, 0);
        }
        self.registers.next_picture();
    }

    /// Turns everything between the plane and the cable off, from the front to the back.
    /// Whatever does not end in time is turned off nevertheless, because the next picture needs it.
    fn stop(&self) {
        const PORT_IDLE: u32 = 1 << 7;
        let registers = &self.registers;
        registers.change(CONFIGURATION, ON, 0);
        if !registers.wait(CONFIGURATION, IS_ON, 0, 100) {
            crate::println!("intel-display: the last picture does not end.");
        }
        registers.write(FUNCTION_2, 0);
        registers.write(FUNCTION, 0);
        self.scale(None);
        registers.write(MESSAGES, 0);
        registers.change(self.port_register(), ON, 0);
        registers.wait(self.port_register(), PORT_IDLE, PORT_IDLE, 2);
        registers.write(TRANSCODER_CLOCK, 0);
        registers.change(PORT_CLOCKS, 0, 1 << (10 + self.port));
        let pll = PLL_ENABLE + self.pll * 4;
        registers.change(pll, ON, 0);
        registers.wait(pll, IS_ON, 0, 1);
        registers.change(pll, 1 << 27, 0);
        registers.wait(pll, 1 << 26, 0, 1);
    }

    /// Tells a monitor with HDMI 2 how the bits come. It has to know before they do.
    fn tell(&mut self, is_fast: bool) {
        let how = if is_fast { FAST_WAY } else { 0 };
        let is_told = self.send(HDMI_2_ADDRESS, WAY, how).is_ok();
        self.tells_at = (is_fast && !is_told).then(later);
        if self.tells_at.is_some() {
            crate::println!("intel-display: the monitor does not answer. It may be off.");
        }
    }

    /// Whether the monitor expects a fast picture.
    fn knows_how(&self) -> bool {
        let mut way = [0];
        let result = self.receive(HDMI_2_ADDRESS, WAY, &mut way);
        result.is_ok() && way[0] & FAST_WAY == FAST_WAY
    }

    /// Enlarges the picture as the firmware did, or not at all.
    fn scale(&self, scaler: Option<[u32; 3]>) {
        let registers = &self.registers;
        registers.write(SCALERS[1], 0);
        let [control, place, size] = scaler.unwrap_or_default();
        registers.write(SCALERS[0], control);
        registers.write(SCALERS[0] - SCALER_PLACE, place);
        // This one makes the others count.
        registers.write(SCALERS[0] - SCALER_SIZE, size);
    }

    fn send_message(&self, register: usize, message: [u8; 32]) {
        let (words, _) = message.as_chunks::<4>();
        // The one with the kind comes last, because it makes the others count.
        for (index, word) in words.iter().enumerate().skip(1).chain([(0, &words[0])]) {
            let word = u32::from_le_bytes(*word);
            self.registers.write(register + index * 4, word);
        }
    }

    /// Turns the port on with other times, without a picture in it.
    fn send_times(&mut self, mode: &Mode, monitor: &Edid) -> Result<(), &'static str> {
        const POWER: u32 = 1 << 27;
        const HAS_POWER: u32 = 1 << 26;
        const PORT_IDLE: u32 = 1 << 7;
        const DVI: u32 = 1 << 24;
        const SCRAMBLED: u32 = 1;
        const SLOW_CLOCK: u32 = 1 << 4;
        const OWN_SLOTS: u32 = 1 << 13;
        let is_fast = mode.clock > intel::FAST;
        if monitor.has_registers {
            self.tell(is_fast);
        }
        let registers = &self.registers;
        let numbers = intel::clock(mode.clock).ok_or("the chip cannot make its clock")?;
        self.speed_up(mode.clock)?;

        let pll = PLL_ENABLE + self.pll * 4;
        registers.change(pll, 0, POWER);
        let has_power = registers.wait(pll, HAS_POWER, HAS_POWER, 1);
        registers.write(PLL_NUMBERS + self.pll * 8, numbers[0]);
        registers.write(PLL_NUMBERS + self.pll * 8 + 4, numbers[1]);
        registers.read(PLL_NUMBERS + self.pll * 8 + 4);
        registers.change(pll, 0, ON);
        if !has_power || !registers.wait(pll, IS_ON, IS_ON, 2) {
            return Err("the clock does not start");
        }
        let shift = self.port * 2;
        registers.change(PORT_CLOCKS, 3 << shift, (self.pll as u32) << shift);
        // Only after the clock is chosen
        registers.change(PORT_CLOCKS, 1 << (10 + self.port), 0);
        registers.write(TRANSCODER_CLOCK, (self.port as u32 + 1) << 28);

        for (register, value) in intel::times(mode) {
            registers.write(register, value);
        }
        for register in [SYNC_SHIFT, REPEAT, LATENCY] {
            registers.write(register, 0);
        }
        if monitor.is_hdmi {
            const PICTURE: u32 = 1 << 12;
            const OF_VENDOR: u32 = 1 << 8;
            let message = about_picture(mode, monitor.has_range, monitor.has_registers);
            self.send_message(PICTURE_MESSAGE, message);
            let mut kinds = PICTURE;
            if let Some(message) = about_ultra_hd(mode) {
                self.send_message(VENDOR_MESSAGE, message);
                kinds |= OF_VENDOR;
            }
            registers.write(MESSAGES, kinds);
        }
        registers.write(CONFIGURATION, 0);
        registers.write(LINE_TIME, intel::line_time(mode));

        let mut function = ON | (self.port as u32 + 1) << 27;
        for (is_wanted, bits) in [
            (!monitor.is_hdmi, DVI),
            (mode.is_high[0], 1 << 16),
            (mode.is_high[1], 1 << 17),
            (is_fast, SCRAMBLED | SLOW_CLOCK),
        ] {
            function |= if is_wanted { bits } else { 0 };
        }
        registers.write(FUNCTION, function);
        registers.change(SLOTS, 0, OWN_SLOTS);
        registers.write(CONFIGURATION, ON);

        self.start_lanes();
        registers.change(self.port_register(), 0, ON);
        if !registers.wait(self.port_register(), PORT_IDLE, 0, 2) {
            return Err("the port does not start");
        }
        let is_running = registers.wait(CONFIGURATION, IS_ON, IS_ON, 100);
        if !is_running || !registers.next_picture() || !registers.next_picture() {
            return Err("no picture is sent");
        }
        Ok(())
    }

    /// The four wires keep the strength that the firmware has given them, because that depends on
    /// the board and not on the size.
    fn start_lanes(&self) {
        const WIRES: usize = 0x28;
        const WIRES_OFF: u32 = 0xf << 4;
        const STRENGTH: usize = 0x894;
        const STRENGTH_OF_ALL: usize = 0x694;
        let registers = &self.registers;
        let phy = [0x16_2000, 0x6_c000][self.port];
        registers.change(phy + WIRES, WIRES_OFF, 0);
        let strength = registers.read(phy + STRENGTH);
        // The change of this bit makes the values count.
        registers.write(phy + STRENGTH_OF_ALL, strength & !ON);
        registers.write(phy + STRENGTH_OF_ALL, strength | ON);
    }

    /// Shows a picture from memory.
    fn show_plane(&self, shown: &Shown) -> Result<(), &'static str> {
        /// In microseconds: how long memory can take to answer, also while it changes its speed.
        /// Linux has asked the processor for them.
        const USUAL: u32 = 3;
        const FROZEN: u32 = 40;
        /// More blocks for the change to other values
        const CHANGE: u32 = 14;
        const FORMAT: u32 = 1 << 28 | 4 << 24;
        const NO_GAMMA: u32 = 1 << 13;
        const OPAQUE: u32 = 0xff << 24;
        const USUAL_PIPE: u32 = 0x0080_0100;
        let registers = &self.registers;
        let Shown { mode, picture } = shown;
        let buffer = registers.read(PLANE_BUFFER);
        let room = (buffer >> 16 & 0xfff).saturating_sub(buffer & 0xfff) + 1;
        let [usual, frozen] = [USUAL, FROZEN].map(|micros| intel::reserve(mode, picture.row, micros));
        if frozen[1] + CHANGE > room {
            return Err("the engine has too little memory of its own");
        }
        let value = |[lines, blocks]: [u32; 2]| ON | lines << 14 | blocks;

        let is_enlarged = (picture.width, picture.height) != (mode.width(), mode.height());
        self.scale(is_enlarged.then_some(self.scaler));
        let pair = |high: usize, low: usize| ((high - 1) << 16 | (low - 1)) as u32;
        registers.write(SOURCE, pair(picture.width, picture.height));
        registers.write(PIPE, USUAL_PIPE);
        registers.write(PLANE_ROW, (picture.row / 64) as u32);
        registers.write(PLANE_PLACE, 0);
        registers.write(PLANE_SIZE, pair(picture.height, picture.width));
        registers.write(PLANE_ALPHA, OPAQUE);
        registers.write(PLANE_OFFSET, 0);
        registers.write(PLANE_COLORS, NO_GAMMA);
        registers.write(RESERVES, value(usual));
        // Memory never sleeps deeply while a picture is shown.
        (1..6).for_each(|level| registers.write(RESERVES + level * 4, 0));
        registers.write(RESERVE_FROZEN, value(frozen));
        registers.write(RESERVE_FROZEN_CHANGE, frozen[1] + CHANGE);
        registers.write(RESERVE_CHANGE, ON | usual[1] + CHANGE);
        registers.write(PLANE_BUFFER, buffer);
        registers.write(PLANE, ON | FORMAT);
        // This one makes the others count, at the start of the next picture.
        registers.write(PLANE_ADDRESS, picture.address);
        if registers.next_picture() {
            Ok(())
        } else {
            Err("no picture is sent")
        }
    }

    fn set(&mut self, shown: &Shown, monitor: &Edid, has_times: bool) -> Result<(), &'static str> {
        self.hide();
        if !has_times {
            self.stop_sound();
            self.stop();
            // Monitors want a moment without a signal.
            wait_millis(50);
            self.send_times(&shown.mode, monitor)
                .inspect_err(|_| super::tell_sound(None))?;
        }
        self.show_plane(shown)?;
        if !has_times && self.has_sound {
            // Only now, so that what plays does not go to other speakers for this moment.
            super::tell_sound(self.start_sound(&shown.mode, monitor));
        }
        Ok(())
    }

    fn show_as(
        &mut self,
        mode: &Mode,
        monitor: &Edid,
        has_times: bool,
    ) -> Result<Surface, &'static str> {
        let (width, height) = (mode.width(), mode.height());
        let row = (width * 4).next_multiple_of(64);
        self.make_room(row * height)?;
        let new = Shown {
            mode: *mode,
            picture: Picture {
                width,
                height,
                row,
                address: PICTURE as u32,
            },
        };
        if let Err(error) = self.set(&new, monitor, has_times) {
            let old = self.shown.clone();
            if let Err(error) = self.set(&old, monitor, false) {
                crate::println!("intel-display: the old picture does not come back: {}.", error);
            }
            return Err(error);
        }
        self.shown = new;
        self.remember();
        self.start_watch();
        // SAFETY: `make_room` has mapped all of it, and it stays.
        Ok(unsafe { Surface::at(self.memory, row, width, height) })
    }
}

fn wait_millis(millis: u64) {
    let start = crate::time::uptime_nanos();
    while crate::time::uptime_nanos() - start < millis * 1_000_000 {
        if sched::can_sleep() {
            sched::yield_now();
        } else {
            tsc::delay_us(1);
            hint::spin_loop();
        }
    }
}

impl Chip for Intel {
    fn monitor(&mut self) -> Vec<u8> {
        const BLOCK: usize = 128;
        let mut bytes = alloc::vec![0; BLOCK];
        if let Err(error) = self.receive(EDID_ADDRESS, 0, &mut bytes) {
            crate::println!("intel-display: {}.", error);
            return Vec::new();
        }
        // More than these need another way to ask, and nothing here needs them.
        if Edid::more(&bytes) > 0 {
            bytes.resize(2 * BLOCK, 0);
            let (_, second) = bytes.split_at_mut(BLOCK);
            if self.receive(EDID_ADDRESS, BLOCK as u8, second).is_err() {
                bytes.truncate(BLOCK);
            }
        }
        bytes
    }

    fn can_show(&self, mode: &Mode) -> bool {
        mode.clock <= intel::FASTEST
            && intel::clock(mode.clock).is_some()
            && mode.width() * mode.height() * 4 <= PICTURE_SIZE
            && mode.width().is_multiple_of(2)
    }

    fn show(&mut self, mode: &Mode, monitor: &Edid) -> Result<Surface, &'static str> {
        // The same times need no pause.
        self.show_as(mode, monitor, mode.has_times_of(&self.shown.mode))
    }

    fn renew(&mut self, monitor: &Edid) -> Result<(), &'static str> {
        let shown = self.shown.clone();
        self.set(&shown, monitor, false)?;
        self.start_watch();
        Ok(())
    }

    fn wake_codec(&mut self) -> Result<(), &'static str> {
        Self::wake_codec(self)
    }

    fn open_sound(&mut self, monitor: &Edid) -> Option<Sink> {
        self.codec_is_found();
        self.has_sound = true;
        self.start_sound(&self.shown.mode, monitor)
    }

    fn flip(&mut self, framebuffer: &Framebuffer, areas: &[Area]) -> Option<Flip> {
        self.flip_to(framebuffer, areas)
    }

    fn can_flip(&self) -> bool {
        Self::can_flip(self)
    }

    fn has_changed(&mut self) -> bool {
        self.free_old();
        let now = crate::time::uptime_nanos();
        if self.asks_at.is_some_and(|at| at <= now) {
            self.asks_at = None;
            self.watch();
        }
        // A TV that was turned on answers from then on, also without a sign from the cable.
        if self.tells_at.is_some_and(|at| at <= now) {
            self.tells_at = Some(later());
            if self.receive(HDMI_2_ADDRESS, WAY, &mut [0]).is_ok() {
                self.tells_at = None;
                return true;
            }
        }
        const IS_PLUGGED: u32 = 0b10;
        let shift = self.port * 4;
        let plugs = self.registers.read(PLUGS);
        if plugs >> shift & IS_PLUGGED == 0 {
            return false;
        }
        // Writing a bit clears it, so those of other ports stay out.
        let enable = plugs & 0x8888;
        self.registers.write(PLUGS, enable | IS_PLUGGED << shift);
        crate::println!("intel-display: a cable was plugged in or out.");
        // TVs need some time until they answer.
        wait_millis(500);
        true
    }
}
