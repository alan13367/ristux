//! SD cards and eMMC, after the simplified specifications of the SD Association, for host
//! controllers (SDHCI) and for cards, and that of JEDEC for eMMC. A slot does one transfer at a
//! time. The speeds are those that need no other voltage: 25 MB/s for cards, and 50 MB/s for eMMC.

use alloc::{boxed::Box, format, string::String, sync::Arc, vec::Vec};
use core::{
    mem, ptr,
    sync::atomic::{Ordering, fence},
};

use super::pci;
use crate::{
    memory::paging::{self, DeviceMemory, virt_to_phys},
    sched::{self, Event},
    storage::block::{self, BlockError, Bus, Found, SECTOR},
    sync::{
        mutex::{Mutex, Rank},
        spinlock::SpinLock,
    },
};

// Registers.
const BLOCK_SIZE: usize = 0x04;
const BLOCK_COUNT: usize = 0x06;
const ARGUMENT: usize = 0x08;
const TRANSFER_MODE: usize = 0x0c;
const COMMAND: usize = 0x0e;
const RESPONSE: usize = 0x10;
const DATA: usize = 0x20;
const PRESENT_STATE: usize = 0x24;
const HOST_CONTROL: usize = 0x28;
const POWER_CONTROL: usize = 0x29;
const CLOCK_CONTROL: usize = 0x2c;
const TIMEOUT_CONTROL: usize = 0x2e;
const SOFTWARE_RESET: usize = 0x2f;
const STATUS: usize = 0x30;
const STATUS_ENABLE: usize = 0x34;
const SIGNAL_ENABLE: usize = 0x38;
const HOST_CONTROL_2: usize = 0x3e;
const CAPABILITIES: usize = 0x40;
const DESCRIPTORS: usize = 0x58;
const VERSION: usize = 0xfe;
const REGISTERS_SIZE: usize = 0x100;

// State.
const COMMAND_BUSY: u32 = 1 << 0;
const DATA_BUSY: u32 = 1 << 1;
const INSERTED: u32 = 1 << 16;
const STABLE: u32 = 1 << 17;
/// The switch at the side of a card.
const WRITABLE: u32 = 1 << 19;

// What the controller announces. Errors are in the upper half.
const COMMAND_DONE: u32 = 1 << 0;
const TRANSFER_DONE: u32 = 1 << 1;
const CAN_WRITE: u32 = 1 << 4;
const CAN_READ: u32 = 1 << 5;
const ERROR: u32 = 1 << 15;
const ALL_ERRORS: u32 = 0xffff_0000;
const COMMAND_TIMEOUT: u32 = 1 << 16;
const WANTED: u32 = COMMAND_DONE | TRANSFER_DONE | CAN_WRITE | CAN_READ | ERROR | ALL_ERRORS;

const RESET_ALL: u8 = 1 << 0;
const RESET_LINES: u8 = 0b110;

const WIDTH_4: u8 = 1 << 1;
const HIGH_SPEED: u8 = 1 << 2;
const DMA_32: u8 = 2 << 3;
const DMA_64: u8 = 3 << 3;
const WIDTH_8: u8 = 1 << 5;

// Transfers.
const USE_DMA: u16 = 1 << 0;
const COUNT_BLOCKS: u16 = 1 << 1;
/// The controller ends transfers of several blocks itself.
const STOP_AFTERWARDS: u16 = 1 << 2;
const FROM_CARD: u16 = 1 << 4;
const SEVERAL: u16 = 1 << 5;

/// Largest transfer in one command.
const MAX_BYTES: usize = 64 * 1024;
const ANSWER_MS: u64 = 1000;
/// A card may tidy up for a long time before it goes on.
const TRANSFER_MS: u64 = 10_000;
/// How long a card may take to start.
const START_MS: u64 = 1500;
const ATTEMPTS: usize = 3;

/// Bits in the state of a card that report a mistake.
const CARD_ERRORS: u32 = 0xfdf9_0000;
const CARD_SWITCH_ERROR: u32 = 1 << 7;

/// What a card answers to a command, as the controller wants to know it.
#[derive(Clone, Copy, PartialEq)]
enum Answer {
    None = 0x00,
    /// 48 bits with the state of the card.
    State = 0x1a,
    /// The same, and the card is busy for a while.
    StateBusy = 0x1b,
    /// 136 bits.
    Long = 0x09,
    /// 48 bits without a checksum.
    Plain = 0x02,
}

#[derive(Clone, Copy)]
struct Transfer {
    is_write: bool,
    block_size: usize,
    blocks: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Error {
    /// There is no card, or it does not know the command.
    NoAnswer,
    /// The bits of the controller.
    Controller(u32),
    /// The state of the card.
    Card(u32),
    TimedOut,
    /// It does not make sense.
    Strange,
}

/// What the controller reads and writes by itself. The kernel heap, where this is, is contiguous
/// in physical memory.
#[repr(C, align(4096))]
struct Shared {
    data: [u8; MAX_BYTES],
    descriptors: [u8; 64],
}

#[derive(Clone, Copy, PartialEq)]
enum Dma {
    None,
    Bits32,
    Bits64,
}

struct Slot {
    registers: usize,
    capabilities: u32,
    /// Whether the clock can be divided by any number.
    has_fine_clock: bool,
    has_interrupts: bool,
    dma: Dma,
    control: u8,
    /// Goes up with each card, so that nothing meant for one reaches the next.
    generation: u64,
    /// The controller itself does not answer.
    is_lost: bool,
    card: Option<Card>,
    shared: Box<Shared>,
}

#[derive(Clone)]
struct Card {
    /// Whether places are numbers of sectors instead of bytes.
    has_sectors: bool,
    /// The number that the card listens to, in the upper half.
    address: u32,
    sectors: u64,
    is_protected: bool,
    model: String,
}

/// A place for cards that can be changed at any time.
struct Reader {
    slot: Arc<Mutex<Slot>>,
    registers: usize,
    /// The name of the disk for the card inside.
    name: Option<String>,
    /// The card inside does not work, and nobody has pulled it out yet.
    is_refused: bool,
}

static READERS: SpinLock<Vec<Reader>> = SpinLock::new(Vec::new());

/// The disk that a card is.
struct CardDisk {
    slot: Arc<Mutex<Slot>>,
    generation: u64,
}

/// Starts a controller, and returns the names of its disks.
pub fn start(device: &pci::PciDevice) -> Result<String, &'static str> {
    pci::enable_bus_master(device);
    device.keep_caches_in_step();
    let has_interrupts = device.enable_messages(interrupt);
    let (first, count) = device.card_slots();
    let mut names = Vec::new();
    let mut result = Err("it has no memory");
    for bar in (first..6).take(count) {
        let Some(physical) = device.memory_bar(bar) else {
            continue;
        };
        let registers = paging::map_device(physical, REGISTERS_SIZE, DeviceMemory::Uncached)
            .map_err(|_| "its memory cannot be mapped")?;
        match Slot::new(registers, has_interrupts) {
            Ok(slot) => {
                names.extend(add_slot(slot));
                result = Ok(());
            }
            Err(error) => result = result.or(Err(error)),
        }
    }
    result.map(|()| names.join(" "))
}

fn interrupt() {
    sched::notify(Event::Disk);
}

fn add_slot(mut slot: Slot) -> Option<String> {
    let (is_fixed, registers) = (slot.is_fixed(), slot.registers);
    let is_empty = !is_fixed && !has_card(registers);
    let found = if is_empty { None } else { slot.open_card() };
    let is_lost = slot.is_lost;
    let slot = Arc::new(Mutex::new(Rank::DiskDriver, slot));
    if is_lost {
        // The controller may still use this memory.
        mem::forget(slot.clone());
    }
    let name = found.map(|(card, generation)| add_disk(&slot, card, generation));
    if !is_fixed {
        READERS.lock().push(Reader {
            slot,
            registers,
            name: name.clone(),
            is_refused: !is_empty && name.is_none(),
        });
    }
    name
}

fn add_disk(slot: &Arc<Mutex<Slot>>, card: Card, generation: u64) -> String {
    let name = block::add(Found {
        bus: Bus::Card,
        sectors: card.sectors,
        model: card.model,
        identity: None,
        driver: Box::new(CardDisk {
            slot: slot.clone(),
            generation,
        }),
    });
    if card.is_protected {
        block::set_read_only(&name, true);
    }
    name
}

/// Starts looking for cards that are put in and pulled out, if there is a place for them.
pub fn watch() {
    if !READERS.lock().is_empty() && !sched::start_server(serve) {
        crate::println!("No memory for the thread that looks for cards.");
    }
}

/// Reading one register each second costs nothing, and works with all controllers.
extern "C" fn serve(_: usize) {
    const INTERVAL_NANOS: u64 = 1_000_000_000;
    loop {
        sched::pause(INTERVAL_NANOS);
        let count = READERS.lock().len();
        for index in 0..count {
            look(index);
        }
    }
}

/// Finds out whether somebody has changed the card of a reader.
fn look(index: usize) {
    let (slot, registers, name, was_refused) = {
        let reader = &READERS.lock()[index];
        let name = reader.name.clone();
        (
            reader.slot.clone(),
            reader.registers,
            name,
            reader.is_refused,
        )
    };
    let is_full = has_card(registers);
    let (name, is_refused) = match name {
        // One that was changed quickly is a new one, too.
        Some(name) => {
            if is_full && slot.lock().still_has_card() {
                return;
            }
            slot.lock().card = None;
            block::remove(&name);
            (None, false)
        }
        None if is_full && !was_refused => {
            let found = slot.lock().open_card();
            let name = found.map(|(card, generation)| add_disk(&slot, card, generation));
            let is_refused = name.is_none();
            (name, is_refused)
        }
        None if !is_full && was_refused => (None, false),
        None => return,
    };
    {
        let reader = &mut READERS.lock()[index];
        reader.name = name;
        reader.is_refused = is_refused;
    }
    crate::fs::refresh_block_devices();
}

fn has_card(registers: usize) -> bool {
    let state = read32(registers + PRESENT_STATE);
    // All bits are set if the controller itself is gone.
    state != u32::MAX && state & (INSERTED | STABLE) == INSERTED | STABLE
}

impl Slot {
    fn new(registers: usize, has_interrupts: bool) -> Result<Self, &'static str> {
        let capabilities = read32(registers + CAPABILITIES);
        let version = read16(registers + VERSION) & 0xff;
        // SAFETY: zeros are valid for all of its fields.
        let shared = unsafe { Box::<Shared>::new_zeroed().assume_init() };
        let has_adma = capabilities >> 19 & 1 != 0;
        let is_low = address(&*shared) + size_of::<Shared>() as u64 <= 1 << 32;
        let dma = match has_adma {
            true if capabilities >> 28 & 1 != 0 => Dma::Bits64,
            true if is_low => Dma::Bits32,
            _ => Dma::None,
        };
        let slot = Self {
            registers,
            capabilities,
            has_fine_clock: version >= 2,
            has_interrupts,
            dma,
            control: 0,
            generation: 0,
            is_lost: false,
            card: None,
            shared,
        };
        if slot.base_clock() == 0 {
            return Err("it does not say how fast its clock is");
        }
        if !slot.reset(RESET_ALL) {
            return Err("it does not start");
        }
        Ok(slot)
    }

    /// Whether its chip is part of the computer, so that nobody can change it.
    fn is_fixed(&self) -> bool {
        self.capabilities >> 30 == 1
    }

    /// In Hz.
    fn base_clock(&self) -> u32 {
        let mask = if self.has_fine_clock { 0xff } else { 0x3f };
        (self.capabilities >> 8 & mask) * 1_000_000
    }

    fn reset(&self, what: u8) -> bool {
        write8(self.registers + SOFTWARE_RESET, what);
        sched::poll_until(100, || read8(self.registers + SOFTWARE_RESET) & what == 0)
    }

    fn set_clock(&self, wanted: u32) -> Result<(), Error> {
        const RUN: u16 = 1 << 0;
        const IS_STABLE: u16 = 1 << 1;
        const TO_CARD: u16 = 1 << 2;
        let register = self.registers + CLOCK_CONTROL;
        write16(register, 0);
        let half = clock_divider(self.base_clock(), wanted, self.has_fine_clock);
        let value = (half & 0xff) << 8 | (half >> 8 & 0b11) << 6 | RUN;
        write16(register, value);
        if !sched::poll_until(150, || read16(register) & IS_STABLE != 0) {
            return Err(Error::TimedOut);
        }
        write16(register, value | TO_CARD);
        Ok(())
    }

    fn set_control(&mut self, bits: u8) {
        self.control |= bits;
        write8(self.registers + HOST_CONTROL, self.control);
    }

    /// Finds out what is in the slot. Says nothing if a place for a chip is empty.
    fn open_card(&mut self) -> Option<(Card, u64)> {
        self.card = None;
        self.generation += 1;
        match self.identify() {
            Ok(card) => {
                self.card = Some(card.clone());
                Some((card, self.generation))
            }
            Err(Error::NoAnswer) if self.is_fixed() => None,
            Err(error) => {
                crate::println!("The card in a slot does not work: {:?}.", error);
                None
            }
        }
    }

    fn identify(&mut self) -> Result<Card, Error> {
        const SLOW: u32 = 400_000;
        if !self.reset(RESET_ALL) {
            return Err(Error::TimedOut);
        }
        let registers = self.registers;
        write8(registers + POWER_CONTROL, 0);
        pause(2);
        // The highest voltage that it has: 3.3, 3.0, or 1.8 V.
        let voltage = match self.capabilities >> 24 & 0b111 {
            bits if bits & 0b001 != 0 => 7,
            bits if bits & 0b010 != 0 => 6,
            _ => 5,
        };
        write8(registers + POWER_CONTROL, voltage << 1);
        write8(registers + POWER_CONTROL, voltage << 1 | 1);
        write8(registers + TIMEOUT_CONTROL, 0xe);
        write16(registers + HOST_CONTROL_2, 0);
        self.control = match self.dma {
            Dma::None => 0,
            Dma::Bits32 => DMA_32,
            Dma::Bits64 => DMA_64,
        };
        self.set_control(0);
        write32(registers + STATUS, u32::MAX);
        write32(registers + STATUS_ENABLE, WANTED);
        let signals = if self.has_interrupts { WANTED } else { 0 };
        write32(registers + SIGNAL_ENABLE, signals);
        self.set_clock(SLOW)?;
        // The card needs some of its clock before the first command.
        pause(2);

        self.command(0, 0, Answer::None, None)?;
        let is_fixed = self.is_fixed();
        let result = match is_fixed {
            true => self.identify_chip(),
            false => self.identify_card(),
        };
        match result {
            // Some chips are on cards, and some cards are soldered in.
            Err(Error::NoAnswer) => {
                self.command(0, 0, Answer::None, None)?;
                match is_fixed {
                    true => self.identify_card(),
                    false => self.identify_chip(),
                }
            }
            result => result,
        }
    }

    /// An SD card.
    fn identify_card(&mut self) -> Result<Card, Error> {
        const CHECK: u32 = 0x1aa;
        const LARGE: u32 = 1 << 30;
        const IS_READY: u32 = 1 << 31;
        const VOLTAGES: u32 = 0x00ff_8000;
        let is_new = match self.command(8, CHECK, Answer::State, None) {
            Ok(answer) if answer[0] & 0xfff == CHECK => true,
            Ok(_) => return Err(Error::Strange),
            Err(_) => false,
        };
        let wanted = VOLTAGES | if is_new { LARGE } else { 0 };
        let mut last = Err(Error::TimedOut);
        let is_ready = sched::poll_until(START_MS, || {
            last = self.special(0, 41, wanted, Answer::Plain, None);
            last.map_or(true, |answer| answer[0] & IS_READY != 0)
        });
        let state = last?[0];
        if !is_ready {
            return Err(Error::TimedOut);
        }
        let identity = long(self.command(2, 0, Answer::Long, None)?);
        let address = self.command(3, 0, Answer::State, None)?[0] & 0xffff_0000;
        let data = long(self.command(9, address, Answer::Long, None)?);
        self.command(7, address, Answer::StateBusy, None)?;
        let has_sectors = state & LARGE != 0;
        if !has_sectors {
            self.command(16, SECTOR as u32, Answer::State, None)?;
        }

        // What it can do: 4 lines, and commands to switch.
        let small = |block_size| Transfer {
            is_write: false,
            block_size,
            blocks: 1,
        };
        self.special(address, 51, 0, Answer::State, Some(small(8)))?;
        let [version, widths, ..] = self.shared.data;
        if widths & 0b100 != 0 {
            self.special(address, 6, 0b10, Answer::State, None)?;
            self.set_control(WIDTH_4);
        }
        let mut clock = 25_000_000;
        if version & 0xf != 0 && self.capabilities >> 21 & 1 != 0 {
            const TO_HIGH_SPEED: u32 = 0x80ff_fff1;
            let answer = self.command(6, TO_HIGH_SPEED, Answer::State, Some(small(64)));
            if answer.is_ok() && self.shared.data[16] & 0xf == 1 {
                self.set_control(HIGH_SPEED);
                clock = 50_000_000;
            }
        }
        self.set_clock(clock)?;
        let has_switch = read32(self.registers + PRESENT_STATE) & WRITABLE == 0;
        Ok(Card {
            has_sectors,
            address,
            sectors: card_sectors(data).ok_or(Error::Strange)?,
            is_protected: has_switch && !self.is_fixed() || bits(data, 12, 2) != 0,
            model: format!("SD card {}", text(identity, 5)).trim_end().into(),
        })
    }

    /// An eMMC chip, or an old MMC card.
    fn identify_chip(&mut self) -> Result<Card, Error> {
        /// Sectors, and 1.8 V or 2.7 to 3.6 V.
        const WANTED: u32 = 0x40ff_8080;
        const LARGE: u32 = 1 << 30;
        const IS_READY: u32 = 1 << 31;
        const ADDRESS: u32 = 1 << 16;
        let mut last = Err(Error::TimedOut);
        let is_ready = sched::poll_until(START_MS, || {
            last = self.command(1, WANTED, Answer::Plain, None);
            last.map_or(true, |answer| answer[0] & IS_READY != 0)
        });
        let state = last?[0];
        if !is_ready {
            return Err(Error::TimedOut);
        }
        let identity = long(self.command(2, 0, Answer::Long, None)?);
        self.command(3, ADDRESS, Answer::State, None)?;
        let data = long(self.command(9, ADDRESS, Answer::Long, None)?);
        self.command(7, ADDRESS, Answer::StateBusy, None)?;
        self.set_clock(25_000_000)?;
        let mut card = Card {
            has_sectors: state & LARGE != 0,
            address: ADDRESS,
            sectors: 0,
            is_protected: bits(data, 12, 2) != 0,
            model: format!("eMMC {}", text(identity, 6)).trim_end().into(),
        };
        // Version 4 has a longer description, and can switch.
        if bits(data, 122, 4) < 4 {
            card.sectors = old_sectors(data).ok_or(Error::Strange)?;
            self.command(16, SECTOR as u32, Answer::State, None)?;
            return Ok(card);
        }
        const TIMING: u32 = 185;
        const WIDTH: u32 = 183;
        let description = Transfer {
            is_write: false,
            block_size: 512,
            blocks: 1,
        };
        self.command(8, 0, Answer::State, Some(description))?;
        let field = |at: usize| self.shared.data[at];
        let count = u32::from_le_bytes([field(212), field(213), field(214), field(215)]);
        let is_fast = field(196) & 0b10 != 0 && self.capabilities >> 21 & 1 != 0;
        card.sectors = match count {
            0 => old_sectors(data).ok_or(Error::Strange)?,
            count => count.into(),
        };
        if !card.has_sectors {
            self.command(16, SECTOR as u32, Answer::State, None)?;
        }
        if is_fast {
            self.switch(TIMING, 1)?;
            self.set_control(HIGH_SPEED);
            self.set_clock(52_000_000)?;
        }
        if self.capabilities >> 18 & 1 != 0 {
            self.switch(WIDTH, 2)?;
            self.set_control(WIDTH_8);
        } else {
            self.switch(WIDTH, 1)?;
            self.set_control(WIDTH_4);
        }
        // Only a transfer shows whether all lines are connected.
        let before = self.shared.data[212..216].to_vec();
        self.command(8, 0, Answer::State, Some(description))?;
        if self.shared.data[212..216] != before {
            return Err(Error::Strange);
        }
        Ok(card)
    }

    /// Changes a byte in the description of a chip.
    fn switch(&mut self, index: u32, value: u32) -> Result<(), Error> {
        const WRITE_BYTE: u32 = 3;
        let argument = WRITE_BYTE << 24 | index << 16 | value << 8;
        self.command(6, argument, Answer::StateBusy, None)?;
        let state = self.command(13, 1 << 16, Answer::State, None)?[0];
        match state & CARD_SWITCH_ERROR {
            0 => Ok(()),
            _ => Err(Error::Card(state)),
        }
    }

    /// A command that only SD cards know.
    fn special(
        &mut self,
        address: u32,
        index: u16,
        argument: u32,
        answer: Answer,
        transfer: Option<Transfer>,
    ) -> Result<[u32; 4], Error> {
        self.command(55, address, Answer::State, None)?;
        self.command(index, argument, answer, transfer)
    }

    /// Runs a command, with a transfer from or to `shared.data`.
    fn command(
        &mut self,
        index: u16,
        argument: u32,
        answer: Answer,
        transfer: Option<Transfer>,
    ) -> Result<[u32; 4], Error> {
        if self.is_lost {
            return Err(Error::TimedOut);
        }
        let result = self.try_command(index, argument, answer, transfer);
        if result.is_err() && !self.reset(RESET_LINES) {
            // It may still use the shared memory, which therefore has to stay.
            crate::println!("A controller for cards does not answer any more.");
            self.is_lost = true;
        }
        result
    }

    fn try_command(
        &mut self,
        index: u16,
        argument: u32,
        answer: Answer,
        transfer: Option<Transfer>,
    ) -> Result<[u32; 4], Error> {
        const HAS_DATA: u16 = 1 << 5;
        let registers = self.registers;
        let uses_data = transfer.is_some() || answer == Answer::StateBusy;
        let busy = COMMAND_BUSY | if uses_data { DATA_BUSY } else { 0 };
        let is_idle = || read32(registers + PRESENT_STATE) & busy == 0;
        if !sched::poll_until(TRANSFER_MS, is_idle) {
            return Err(Error::TimedOut);
        }
        write32(registers + STATUS, u32::MAX);
        if let Some(transfer) = transfer {
            self.prepare(transfer);
        } else {
            write16(registers + TRANSFER_MODE, 0);
        }
        write32(registers + ARGUMENT, argument);
        fence(Ordering::SeqCst);
        let data = if transfer.is_some() { HAS_DATA } else { 0 };
        write16(registers + COMMAND, index << 8 | data | answer as u16);

        self.wait(COMMAND_DONE, ANSWER_MS)?;
        let response = [0, 4, 8, 12].map(|at| read32(registers + RESPONSE + at));
        match transfer {
            Some(transfer) if self.dma == Dma::None => {
                self.copy(transfer)?;
                self.wait(TRANSFER_DONE, TRANSFER_MS)?;
            }
            Some(_) => self.wait(TRANSFER_DONE, TRANSFER_MS)?,
            None if uses_data => self.wait(TRANSFER_DONE, TRANSFER_MS)?,
            None => {}
        }
        fence(Ordering::SeqCst);
        let has_state = matches!(answer, Answer::State | Answer::StateBusy);
        // These two answer with something else.
        if has_state && !matches!(index, 3 | 8) && response[0] & CARD_ERRORS != 0 {
            return Err(Error::Card(response[0]));
        }
        Ok(response)
    }

    /// Waits until the controller announces something, and takes it.
    fn wait(&self, wanted: u32, limit_ms: u64) -> Result<(), Error> {
        let register = self.registers + STATUS;
        let mut status = 0;
        let is_done = sched::wait_for_disk(limit_ms, self.has_interrupts, || {
            status = read32(register);
            status & (wanted | ERROR) != 0
        });
        if status == u32::MAX || !is_done {
            return Err(Error::TimedOut);
        }
        if status & ERROR != 0 {
            write32(register, status);
            return Err(match status & COMMAND_TIMEOUT {
                0 => Error::Controller(status),
                _ => Error::NoAnswer,
            });
        }
        write32(register, wanted);
        Ok(())
    }

    fn prepare(&mut self, transfer: Transfer) {
        const VALID: u8 = 1 << 0;
        const LAST: u8 = 1 << 1;
        const TRANSFER: u8 = 1 << 5;
        /// The length has 16 bits, and 0 means different things to different controllers.
        const PIECE: usize = MAX_BYTES / 2;
        let registers = self.registers;
        let size = transfer.block_size * transfer.blocks;
        let mut mode = COUNT_BLOCKS;
        if self.dma != Dma::None {
            let start = address(&raw const self.shared.data);
            let entry_size = if self.dma == Dma::Bits64 { 12 } else { 8 };
            for (index, at) in (0..size).step_by(PIECE).enumerate() {
                let length = (size - at).min(PIECE);
                let end = if at + length == size { LAST } else { 0 };
                let entry = &mut self.shared.descriptors[index * entry_size..][..entry_size];
                entry[..2].copy_from_slice(&[VALID | TRANSFER | end, 0]);
                entry[2..4].copy_from_slice(&(length as u16).to_le_bytes());
                let place = (start + at as u64).to_le_bytes();
                entry[4..].copy_from_slice(&place[..entry_size - 4]);
            }
            let table = address(&raw const self.shared.descriptors);
            write32(registers + DESCRIPTORS, table as u32);
            if self.dma == Dma::Bits64 {
                write32(registers + DESCRIPTORS + 4, (table >> 32) as u32);
            }
            mode |= USE_DMA;
        }
        if !transfer.is_write {
            mode |= FROM_CARD;
        }
        if transfer.blocks > 1 {
            mode |= SEVERAL | STOP_AFTERWARDS;
        }
        write16(registers + BLOCK_SIZE, transfer.block_size as u16);
        write16(registers + BLOCK_COUNT, transfer.blocks as u16);
        write16(registers + TRANSFER_MODE, mode);
    }

    /// Moves the data itself, for controllers that cannot reach the memory.
    fn copy(&mut self, transfer: Transfer) -> Result<(), Error> {
        let port = self.registers + DATA;
        for block in 0..transfer.blocks {
            let is_ready = if transfer.is_write {
                CAN_WRITE
            } else {
                CAN_READ
            };
            self.wait(is_ready, TRANSFER_MS)?;
            let start = block * transfer.block_size;
            let data = &mut self.shared.data[start..start + transfer.block_size];
            for word in data.as_chunks_mut::<4>().0 {
                if transfer.is_write {
                    write32(port, u32::from_le_bytes(*word));
                } else {
                    *word = read32(port).to_le_bytes();
                }
            }
        }
        Ok(())
    }

    /// Reads or writes sectors of the card with this generation.
    fn transfer(
        &mut self,
        generation: u64,
        is_write: bool,
        sector: u64,
        blocks: usize,
    ) -> Result<(), BlockError> {
        let mut last = Error::NoAnswer;
        for _ in 0..ATTEMPTS {
            let card = match &self.card {
                Some(card) if generation == self.generation => card,
                _ => return Err(BlockError::IoError),
            };
            let (address, has_sectors) = (card.address, card.has_sectors);
            let place = if has_sectors { sector } else { sector * 512 };
            let place = u32::try_from(place).map_err(|_| BlockError::IoError)?;
            let index = match (is_write, blocks) {
                (false, 1) => 17,
                (false, _) => 18,
                (true, 1) => 24,
                (true, _) => 25,
            };
            let transfer = Transfer {
                is_write,
                block_size: SECTOR,
                blocks,
            };
            let result = self.command(index, place, Answer::State, Some(transfer));
            // Writing goes on after the transfer, and only this tells whether it worked.
            let result = match result {
                Ok(_) if is_write => self.wait_until_written(address, blocks > 1),
                result => result.map(|_| ()),
            };
            match result {
                Ok(()) => return Ok(()),
                Err(error) => last = error,
            }
            if self.is_lost || !self.is_fixed() && !has_card(self.registers) {
                return Err(BlockError::IoError);
            }
            // The card may still wait for the rest of the transfer.
            let _ = self.command(12, 0, Answer::StateBusy, None);
            let _ = self.command(13, address, Answer::State, None);
        }
        let verb = if is_write { "writing" } else { "reading" };
        crate::println!("Card: {} sector {} failed: {:?}.", verb, sector, last);
        Err(BlockError::IoError)
    }

    fn wait_until_written(&mut self, address: u32, was_stopped: bool) -> Result<(), Error> {
        const IS_READY: u32 = 1 << 8;
        const DOING: u32 = 0xf << 9;
        const PROGRAMMING: u32 = 7 << 9;
        // The answer to the command with which the controller ended the transfer
        if was_stopped {
            let state = read32(self.registers + RESPONSE + 12);
            if state & CARD_ERRORS != 0 {
                return Err(Error::Card(state));
            }
        }
        let mut last = Err(Error::TimedOut);
        let is_done = sched::poll_until(TRANSFER_MS, || {
            last = self.command(13, address, Answer::State, None);
            last.map_or(true, |answer| {
                answer[0] & IS_READY != 0 && answer[0] & DOING != PROGRAMMING
            })
        });
        last?;
        if is_done {
            Ok(())
        } else {
            Err(Error::TimedOut)
        }
    }

    /// Asks the card, because another one in the slot does not know its address.
    fn still_has_card(&mut self) -> bool {
        let Some(address) = self.card.as_ref().map(|card| card.address) else {
            return false;
        };
        (0..ATTEMPTS).any(|_| self.command(13, address, Answer::State, None).is_ok())
    }
}

impl block::Driver for CardDisk {
    fn read(&mut self, sector: u64, output: &mut [u8]) -> Result<(), BlockError> {
        let mut slot = self.slot.lock();
        for (index, chunk) in output.chunks_mut(MAX_BYTES).enumerate() {
            let first = sector + (index * MAX_BYTES / SECTOR) as u64;
            slot.transfer(self.generation, false, first, chunk.len() / SECTOR)?;
            chunk.copy_from_slice(&slot.shared.data[..chunk.len()]);
        }
        Ok(())
    }

    fn write(&mut self, sector: u64, input: &[u8]) -> Result<(), BlockError> {
        let mut slot = self.slot.lock();
        for (index, chunk) in input.chunks(MAX_BYTES).enumerate() {
            let first = sector + (index * MAX_BYTES / SECTOR) as u64;
            slot.shared.data[..chunk.len()].copy_from_slice(chunk);
            slot.transfer(self.generation, true, first, chunk.len() / SECTOR)?;
        }
        Ok(())
    }

    /// Each write waits until the card has stored it. The memory for writes that some chips have
    /// is off, unless somebody turns it on.
    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}

/// Also works before threads can sleep.
fn pause(millis: u64) {
    sched::poll_until(millis, || false);
}

/// Half of the number that divides the clock, so that it is not faster than wanted. 0 does not
/// change it.
fn clock_divider(base: u32, wanted: u32, is_fine: bool) -> u16 {
    if base <= wanted {
        return 0;
    }
    let half = base.div_ceil(wanted * 2);
    if is_fine {
        half.min(0x3ff) as u16
    } else {
        half.next_power_of_two().min(0x80) as u16
    }
}

/// The 128 bits of a long answer. The controller leaves out the last 8, which are a checksum.
fn long(answer: [u32; 4]) -> u128 {
    let words = answer.iter().rev();
    words.fold(0, |value, word| value << 32 | u128::from(*word)) << 8
}

fn bits(value: u128, from: u32, count: u32) -> u32 {
    (value >> from & ((1 << count) - 1)) as u32
}

/// The name of the product in the identity of a card, whose last letter is at bit 64, or at 56
/// for eMMC, which has one more.
fn text(identity: u128, count: usize) -> String {
    let letters = identity.to_be_bytes();
    let is_letter = |byte: &&u8| byte.is_ascii_graphic();
    let name = letters[3..3 + count].iter().take_while(is_letter);
    name.map(|byte| char::from(*byte)).collect()
}

/// The size of an SD card.
fn card_sectors(data: u128) -> Option<u64> {
    match bits(data, 126, 2) {
        0 => old_sectors(data),
        1 => Some((u64::from(bits(data, 48, 22)) + 1) * 1024),
        _ => None,
    }
}

/// The size of cards up to 2 GB.
fn old_sectors(data: u128) -> Option<u64> {
    let block_shift = bits(data, 80, 4);
    let blocks = (u64::from(bits(data, 62, 12)) + 1) << (bits(data, 47, 3) + 2);
    (9..=11)
        .contains(&block_shift)
        .then(|| blocks << (block_shift - 9))
}

pub fn self_test() -> bool {
    // The registers of a card with 16 GB, and of one with 1 GB.
    let large = 0x400e_0032_5b59_0000_7534_7f80_0a40_0000;
    let small = 0x002e_0032_5b5a_83a9_ffff_ff80_1680_0000;
    let identity = 0x0353_4453_4c31_3647_8012_3456_7801_2300;
    card_sectors(large) == Some((0x7534 + 1) * 1024)
        && card_sectors(small) == Some((0xea7 + 1 << 9) * 2)
        && card_sectors(3 << 126).is_none()
        && text(identity, 5) == "SL16G"
        && long([0x3344_5566, 0, 0, 0x0012_3456]) == 0x1234_5600_0000_0000_0000_0033_4455_6600
        && clock_divider(200_000_000, 400_000, true) == 250
        && clock_divider(200_000_000, 52_000_000, true) == 2
        && clock_divider(50_000_000, 400_000, false) == 64
        && clock_divider(50_000_000, 50_000_000, true) == 0
}

/// Where the controller finds something.
fn address<T>(place: *const T) -> u64 {
    virt_to_phys(place as usize) as u64
}

macro_rules! access {
    ($read:ident, $write:ident, $kind:ty) => {
        fn $read(address: usize) -> $kind {
            // SAFETY: only called for the mapped registers of a controller.
            unsafe { ptr::read_volatile(address as *const $kind) }
        }

        fn $write(address: usize, value: $kind) {
            // SAFETY: as above.
            unsafe { ptr::write_volatile(address as *mut $kind, value) };
        }
    };
}

access!(read8, write8, u8);
access!(read16, write16, u16);
access!(read32, write32, u32);
