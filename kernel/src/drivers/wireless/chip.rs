//! The registers of the chips of Intel, and how the firmware starts.

use core::{
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{
    arch::x86_64::tsc,
    drivers::pci::{self, PciDevice},
    memory::paging::{self, DeviceMemory},
    sched::{self, Event},
    time::uptime_nanos,
};

pub const SIZE: usize = 0x3000;

const SETTINGS: usize = 0x000;
/// Starting by itself, which shares the address with `SETTINGS`.
const START: usize = 0x000;
const PATIENCE: usize = 0x004;
const EVENTS: usize = 0x008;
const EVENT_MASK: usize = 0x00c;
const MEMORY_EVENTS: usize = 0x010;
const RESET: usize = 0x020;
const POWER: usize = 0x024;
const VERSION: usize = 0x028;
const LINK: usize = 0x03c;
const CLEAR_REQUESTS: usize = 0x05c;
const MAILBOX: usize = 0x088;
const SHADOWS: usize = 0x0a8;
const LAST_LATENCY: usize = 0x0dc;
const LINK_SLEEP: usize = 0x100;
const OVERVIEW: usize = 0x118;
const LOADER: usize = 0x120;
const LOADER_SIZE: usize = 0x128;
const MEMORY_LIMITS: usize = 0x240;
const LINK_POWER: usize = 0x250;
const ADDRESS: usize = 0x380;
const MEMORY_ADDRESS: usize = 0x40c;
const MEMORY_DATA: usize = 0x41c;
const INNER_WRITE: usize = 0x444;
const INNER_READ: usize = 0x448;
const INNER_INPUT: usize = 0x44c;
const INNER_OUTPUT: usize = 0x450;
const QUEUES: usize = 0x460;
const BUFFERS: usize = 0x1c80;
const EVENTS_IN_TABLE: usize = 0x2808;

/// In `SETTINGS`.
const WAKES_LINK: u32 = 1 << 19;
const IS_READY: u32 = 1 << 22;
const PREPARE: u32 = 1 << 27;
const WAKES_COMPUTER: u32 = 1 << 28;
/// In `POWER`.
const CLOCK_RUNS: u32 = 1 << 0;
const IS_SET_UP: u32 = 1 << 2;
const STAY_AWAKE: u32 = 1 << 3;
const FALLS_ASLEEP: u32 = 1 << 4;
const RADIO_ALLOWED: u32 = 1 << 27;
/// In `RESET`.
const RESET_ALL: u32 = 1 << 7;
const HAS_STOPPED: u32 = 1 << 8;
const STOP_MEMORY: u32 = 1 << 9;

/// Registers inside, which have addresses of their own.
const INNER: u32 = 0x30_0000;
const INTERRUPTS: u32 = INNER + 0xa0_5c00;
const DOORBELL: u32 = INNER + 0xa0_5c04;
const RUN: u32 = INNER + 0xa0_5c44;
const RECEIVING_STATE: u32 = INNER + 0xa0_7824;
const RECEIVING: u32 = INNER + 0xa0_7880;

/// What the chip can tell with an interrupt.
pub const ALIVE: u32 = 1 << 0;
const COMMAND_ANSWER: u32 = 1 << 3;
pub const TOO_HOT: u32 = 1 << 6;
pub const SWITCHED: u32 = 1 << 7;
pub const FIRMWARE_FAILED: u32 = 1 << 25;
const LATE: u32 = 1 << 28;
/// In `EVENTS_IN_TABLE`.
const LOADER_IS_READ: u32 = 1 << 1;
pub const CHIP_FAILED: u32 = 1 << 29;
const RECEIVED: u32 = 1 << 31;
const ALL: u32 = ALIVE | COMMAND_ANSWER | TOO_HOT | SWITCHED | FIRMWARE_FAILED | LATE
    | CHIP_FAILED | RECEIVED;

/// The registers of the chip that interrupts, or 0. There is one in a computer.
static INTERRUPTING: AtomicUsize = AtomicUsize::new(0);

/// The registers. They stay mapped, and any thread may use those that need no order.
#[derive(Clone, Copy)]
pub struct Chip(usize);

impl Chip {
    pub fn new(device: &PciDevice) -> Result<Self, &'static str> {
        let physical = device.memory_bar(0).ok_or("it has no memory")?;
        pci::enable_bus_master(device);
        device.keep_caches_in_step();
        let registers = paging::map_device(physical, SIZE, DeviceMemory::Uncached)
            .map_err(|_| "its memory cannot be mapped")?;
        Ok(Self(registers))
    }

    /// Registers that are in ordinary memory, for the stand-in.
    pub fn at(registers: usize) -> Self {
        Self(registers)
    }

    pub fn version(self) -> u32 {
        self.read(VERSION)
    }

    /// Which kind of chip it is: what takes the commands, without the radio.
    pub fn kind(self) -> u32 {
        self.version() & 0xfff0
    }

    /// Whether no switch or key on the computer has turned the radio off.
    pub fn is_radio_allowed(self) -> bool {
        self.read(POWER) & RADIO_ALLOWED != 0
    }

    /// Wakes the chip up, and makes it forget everything.
    pub fn prepare(self) -> Result<(), &'static str> {
        if !self.take() {
            self.set(LINK_POWER, 1 << 31);
            tsc::delay_us(1_000);
            let is_taken = (0..10).any(|_| {
                self.set(SETTINGS, PREPARE);
                sched::poll_until(150, || self.take())
            });
            if !is_taken {
                return Err("somebody else uses it");
            }
        }
        self.reset();
        self.set_up()?;
        // It would send interrupts of another kind.
        self.with_inside(|| self.write_inside(INTERRUPTS, 1 << 24))
    }

    /// Whether it belongs to the driver now, and not to the management controller.
    fn take(self) -> bool {
        self.set(SETTINGS, IS_READY);
        let is_taken = poll_us(50, || self.read(SETTINGS) & IS_READY != 0);
        if is_taken {
            self.set(MAILBOX, 1 << 5);
        }
        is_taken
    }

    fn reset(self) {
        self.set(RESET, RESET_ALL);
        sched::pause(5_000_000);
    }

    fn set_up(self) -> Result<(), &'static str> {
        self.set(LINK_SLEEP, 1 << 23);
        self.set(MEMORY_LIMITS, 0xffff_0000);
        self.set(SETTINGS, WAKES_LINK);
        self.set(LINK, 1 << 1);
        self.set(POWER, IS_SET_UP);
        match sched::poll_until(25, || self.read(POWER) & CLOCK_RUNS != 0) {
            true => Ok(()),
            false => Err("its clock does not start"),
        }
    }

    /// Lets the firmware start. The addresses are those of the overview and of the loader.
    pub fn start(self, overview: u64, loader: u64, loader_len: usize) -> Result<(), &'static str> {
        const REFUSES_RADIO: u32 = 1 << 1;
        const REFUSES_COMMANDS: u32 = 1 << 2;

        self.write(EVENT_MASK, 0);
        self.write(EVENTS, u32::MAX);
        self.write(MEMORY_EVENTS, u32::MAX);
        self.write(CLEAR_REQUESTS, REFUSES_RADIO);
        self.write(CLEAR_REQUESTS, REFUSES_COMMANDS);
        self.write(EVENTS, u32::MAX);
        self.set_up()?;
        // Interrupts wait up to 2 ms for more.
        self.write_byte(PATIENCE, 0x40);
        self.set(SHADOWS, 0x800f_ffff);
        self.write(EVENTS_IN_TABLE, LOADER_IS_READ);

        self.write_long(OVERVIEW, overview);
        self.write_long(LOADER, loader);
        self.write(LOADER_SIZE, loader_len as u32);
        self.set(START, 1 << 1);
        self.with_inside(|| self.write_inside(RUN, 1))?;
        self.keep_busy_until_loaded();
        self.listen();
        Ok(())
    }

    /// The chip can miss that the computer falls asleep while it reads the loader, and then stops.
    /// That takes 20 to 30 ms, so this thread keeps both awake. Interrupts stay on.
    fn keep_busy_until_loaded(self) {
        const LONGEST: u64 = 100_000_000;
        let end = uptime_nanos() + LONGEST;
        while uptime_nanos() < end && self.read(EVENTS_IN_TABLE) & LOADER_IS_READ == 0 {
            self.read(LAST_LATENCY);
        }
    }

    /// Ends everything that the chip does. It does not use the memory of the computer afterwards.
    pub fn stop(self, device: &PciDevice) {
        self.write(EVENT_MASK, 0);
        self.write(EVENTS, u32::MAX);
        let _ = self.with_inside(|| {
            self.write_inside(RECEIVING, 0);
            sched::poll_until(10, || self.read_inside(RECEIVING_STATE) >> 31 != 0);
        });
        self.set(LINK_POWER, 1 << 31);
        self.set(SETTINGS, PREPARE | WAKES_COMPUTER);
        tsc::delay_us(1_000);
        self.clear(LINK_POWER, 1 << 31);
        sched::pause(5_000_000);
        self.set(RESET, STOP_MEMORY);
        if !poll_us(100, || self.read(RESET) & HAS_STOPPED != 0) {
            // It must not write to memory that others get.
            pci::disable_bus_master(device);
        }
        self.clear(POWER, IS_SET_UP);
        self.reset();
        pci::enable_bus_master(device);
    }

    /// Lets the firmware go on without a file about the computer.
    pub fn go_on_without_data(self) -> Result<(), &'static str> {
        self.with_inside(|| self.write_inside(DOORBELL, 1 << 20))
    }

    /// The address that the maker has given it.
    pub fn address(self) -> Result<[u8; 6], &'static str> {
        // The maker of the computer can have changed the one of the maker of the chip.
        const PLACES: [usize; 2] = [ADDRESS + 8, ADDRESS];
        let addresses = self.with_inside(|| {
            PLACES.map(|place| {
                let [a, b, c, d] = self.read(place).to_be_bytes();
                let [.., e, f] = self.read(place + 4).to_be_bytes();
                [a, b, c, d, e, f]
            })
        })?;
        const BROKEN: [[u8; 6]; 3] = [[0; 6], [0xff; 6], [2, 0xcc, 0xaa, 0xff, 0xee, 0]];
        addresses
            .into_iter()
            .find(|address| !BROKEN.contains(address) && address[0] & 1 == 0)
            .ok_or("it has no address")
    }

    /// Reads the memory of the firmware, for what it says about its errors.
    pub fn read_memory<const N: usize>(self, address: u32) -> Option<[u32; N]> {
        self.with_inside(|| {
            self.write(MEMORY_ADDRESS, address);
            [(); N].map(|()| self.read(MEMORY_DATA))
        })
        .ok()
    }

    /// Tells the chip that a queue has something new, up to before this entry.
    /// The number of an entry counts up to 65535, however long the ring is.
    pub fn ring(self, queue: u16, next: u16) {
        self.write(QUEUES, u32::from(queue) << 16 | u32::from(next));
    }

    /// Gives it buffers up to this one, which has to be a multiple of 8.
    pub fn offer_buffers(self, end: usize) {
        self.write(BUFFERS, end as u32);
    }

    /// Takes interrupts from now on.
    pub fn use_interrupts(self, device: &PciDevice) -> bool {
        INTERRUPTING.store(self.0, Ordering::Release);
        device.enable_messages(interrupt)
    }

    /// Asks for an interrupt when something happens, also if it already has.
    pub fn listen(self) {
        self.write(EVENT_MASK, ALL);
    }

    /// What has happened since the last time.
    pub fn take_events(self) -> u32 {
        let events = self.read(EVENTS);
        // Nobody answers, or the chip sleeps.
        if events == u32::MAX || events & 0xffff_fff0 == 0xa5a5_a5a0 {
            return 0;
        }
        self.write(EVENTS, events);
        if events & (RECEIVED | COMMAND_ANSWER) != 0 {
            const RECEIVED_ANYWHERE: u32 = 1 << 30 | 1 << 17 | 1 << 16;
            self.write(MEMORY_EVENTS, RECEIVED_ANYWHERE);
        }
        events
    }

    /// Keeps the chip awake, because what is inside can only be reached then.
    fn with_inside<T>(self, work: impl FnOnce() -> T) -> Result<T, &'static str> {
        self.set(POWER, STAY_AWAKE);
        tsc::delay_us(2);
        let is_awake = sched::poll_until(150, || {
            self.read(POWER) & (CLOCK_RUNS | FALLS_ASLEEP) == CLOCK_RUNS
        });
        let result = is_awake.then(work);
        self.clear(POWER, STAY_AWAKE);
        result.ok_or("it does not wake up")
    }

    fn write_inside(self, register: u32, value: u32) {
        self.write(INNER_WRITE, inner_address(register));
        self.write(INNER_INPUT, value);
    }

    fn read_inside(self, register: u32) -> u32 {
        self.write(INNER_READ, inner_address(register));
        self.read(INNER_OUTPUT)
    }

    fn set(self, register: usize, bits: u32) {
        self.write(register, self.read(register) | bits);
    }

    fn clear(self, register: usize, bits: u32) {
        self.write(register, self.read(register) & !bits);
    }

    fn read(self, register: usize) -> u32 {
        assert!(register + 4 <= SIZE);
        // SAFETY: `new` has mapped the registers for ever, and this is one of them.
        unsafe { ptr::read_volatile((self.0 + register) as *const u32) }
    }

    fn write(self, register: usize, value: u32) {
        assert!(register + 4 <= SIZE);
        // SAFETY: as in `read`.
        unsafe { ptr::write_volatile((self.0 + register) as *mut u32, value) }
    }

    fn write_byte(self, register: usize, value: u8) {
        assert!(register < SIZE);
        // SAFETY: as in `read`.
        unsafe { ptr::write_volatile((self.0 + register) as *mut u8, value) }
    }

    fn write_long(self, register: usize, value: u64) {
        self.write(register, value as u32);
        self.write(register + 4, (value >> 32) as u32);
    }
}

/// With the bits that ask for all four bytes.
fn inner_address(register: u32) -> u32 {
    3 << 24 | register & 0xff_ffff
}

/// The thread asks for the next interrupt when it has looked at everything.
fn interrupt() {
    let registers = INTERRUPTING.load(Ordering::Acquire);
    if registers != 0 {
        Chip(registers).write(EVENT_MASK, 0);
        sched::notify(Event::Wireless);
    }
}

fn poll_us(limit: u64, mut is_done: impl FnMut() -> bool) -> bool {
    (0..limit).any(|_| {
        tsc::delay_us(1);
        is_done()
    })
}
