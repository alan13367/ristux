//! The registers of the part that computes, their first values, and keeping it awake.
//!
//! Numbers and values are those of Linux (`xe` and `i915`) for graphics 12.0, and of Intel's manual
//! for Tiger Lake, volume 2c.

use core::ptr;

use super::ENGINES;
use crate::time;

pub const SIZE: usize = 0x20_0000;

// Each engine has these after its own base.
pub const ACTIVE_HEAD: usize = 0x74;
pub const ACTIVE_HEAD_HIGH: usize = 0x5c;
pub const LAST_COMMAND: usize = 0x68;
pub const NOT_DONE: usize = 0x6c;
pub const STATUS_PAGE: usize = 0x80;
const STATUS_MASK: usize = 0x98;
const MODE: usize = 0x9c;
const STOP: u32 = 1 << 8;
pub const ERRORS: usize = 0xb0;
const ERROR_MASK: usize = 0xb4;
const COMMAND_CACHE: usize = 0xc4;
const RESET: usize = 0xd0;
const RESET_REQUEST: u32 = 1 << 0;
const RESET_READY: u32 = 1 << 1;
const RESET_BROKEN: u32 = 1 << 2;
pub const LIST_STATUS: usize = 0x234;
const GRAPHICS_MODE: usize = 0x29c;
const NO_OLD_MODE: u32 = 1 << 3;
const ALLOWED: usize = 0x4d0;
const ALLOWED_COUNT: usize = 12;
const ALLOW_READING: u32 = 1 << 28;
const ALLOW_FOUR: u32 = 1;
pub const LIST: usize = 0x510;
pub const LIST_CONTROL: usize = 0x550;

const PAGE_KINDS: usize = 0x4800;
const CACHES: usize = 0x4000;
const INNER_CACHES: usize = 0xb020;
const STEERING: usize = 0xfdc;
const RESET_DOMAINS: usize = 0x941c;
const CLOCKS: usize = 0xd00;
const TLB_DONE_MS: u64 = 4;

/// What has to be awake, and where it says so.
const DOMAINS: [(usize, usize); 4] = [
    (0xa188, 0x13_0044),
    (0xa278, 0xd84),
    (0xa540, 0xd50),
    (0xa560, 0xd70),
];

const MASTER_INTERRUPT: usize = 0x19_0010;
const MASTER_ON: u32 = 1 << 31;
const INTERRUPTS: usize = 0x19_0018;
const IDENTITY: usize = 0x19_0060;
const IDENTITY_IS_VALID: u32 = 1 << 31;
const SELECTOR: usize = 0x19_0070;
/// A command asked for it, the engine found an error, or it has changed to another context.
const ENGINE_INTERRUPTS: u32 = 1 << 0 | 1 << 3 | 1 << 8;

const FREQUENCY_WISH: usize = 0xa008;
const FREQUENCIES: usize = 0x14_5998;
/// Whether wishes for a speed count, and how the hardware finds out how busy it is
const SPEED_CONTROL: usize = 0xa024;
const FOLLOWS_WISHES: u32 = 2 << 9 | 1 << 8 | 1 << 7 | 2 << 3 | 2;
const SPEED_PATIENCE: usize = 0xa070;

pub struct Registers(usize);

/// What the fuses and clocks say.
#[derive(Clone, Copy, Debug)]
pub struct Facts {
    pub subslices: u32,
    pub units: u32,
    /// How often the time of an engine goes up in a second.
    pub ticks: u32,
    /// The bits for the clock in the register, which tell programs the length of a tick.
    pub lowest: u32,
    pub highest: u32,
}

impl Registers {
    /// The address has to stay mapped for ever, with `SIZE` bytes.
    pub fn new(start: usize) -> Self {
        Self(start)
    }

    pub fn read(&self, at: usize) -> u32 {
        assert!(at < SIZE && at.is_multiple_of(4));
        // SAFETY: the registers are mapped up to `SIZE`.
        unsafe { ptr::read_volatile((self.0 + at) as *const u32) }
    }

    pub fn write(&self, at: usize, value: u32) {
        assert!(at < SIZE && at.is_multiple_of(4));
        // SAFETY: as in `read`.
        unsafe { ptr::write_volatile((self.0 + at) as *mut u32, value) };
    }

    fn change(&self, at: usize, clear: u32, set: u32) {
        self.write(at, self.read(at) & !clear | set);
    }

    /// For registers whose upper half says which bits of the lower one count.
    fn turn_on(&self, at: usize, bits: u32) {
        self.write(at, turn_on(bits));
    }

    /// Waits without giving the CPU away.
    pub fn wait(&self, at: usize, mask: u32, value: u32, limit_us: u64) -> bool {
        let end = time::uptime_nanos() + limit_us * 1000;
        loop {
            if self.read(at) & mask == value {
                return true;
            }
            if time::uptime_nanos() > end {
                return self.read(at) & mask == value;
            }
            core::hint::spin_loop();
        }
    }

    /// Keeps all parts awake until `let_sleep`.
    pub fn keep_awake(&self) -> bool {
        const BIT: u32 = 1;
        DOMAINS.iter().all(|&(wish, answer)| {
            self.turn_on(wish, BIT);
            self.wait(answer, BIT, BIT, 50_000)
        })
    }

    pub fn let_sleep(&self) {
        for &(wish, _) in DOMAINS.iter().rev() {
            self.write(wish, 1 << 16);
        }
    }

    pub fn facts(&self) -> Facts {
        const SUBSLICES: usize = 0x913c;
        const MISSING_UNITS: usize = 0x9134;
        let subslices = self.read(SUBSLICES);
        // Each bit stands for two units.
        let pairs = !self.read(MISSING_UNITS) & 0xff;
        let clocks = self.read(CLOCKS);
        let crystal = match clocks >> 3 & 0b111 {
            0 => 24_000_000,
            1 => 19_200_000,
            2 => 38_400_000,
            _ => 25_000_000,
        };
        let speeds = self.read(FREQUENCIES);
        Facts {
            subslices,
            units: pairs,
            ticks: crystal >> (3 - (clocks >> 1 & 0b11)),
            // The register counts in steps of 50 MHz, and the wish in thirds of them.
            lowest: (speeds >> 16 & 0xff) * 3,
            highest: (speeds & 0xff) * 3,
        }
    }

    /// What went wrong with an address since the last time: from bit 12 on the engine, from bit 1 on
    /// the kind of the mistake.
    pub fn take_fault(&self) -> u32 {
        const FAULT: usize = 0xcec4;
        let fault = self.read(FAULT);
        if fault & 1 != 0 {
            self.write(FAULT, fault & !1);
        }
        fault
    }

    /// The clock of an engine, which has 36 bits.
    pub fn ticks_of(&self, engine: usize) -> u64 {
        const LOWER: usize = 0x358;
        const UPPER: usize = 0x35c;
        let base = super::ENGINES[engine].base;
        loop {
            let upper = self.read(base + UPPER);
            let lower = self.read(base + LOWER);
            // Otherwise, the lower half has begun again in between.
            if self.read(base + UPPER) == upper {
                return u64::from(upper & 0xf) << 32 | u64::from(lower);
            }
        }
    }

    /// Asks for a speed, in thirds of 50 MHz.
    pub fn set_speed(&self, speed: u32) {
        self.write(SPEED_PATIENCE, 10);
        // Without this, it stays as slow as the firmware has left it.
        self.write(SPEED_CONTROL, FOLLOWS_WISHES);
        self.write(FREQUENCY_WISH, speed << 23);
    }

    /// Stops everything, also what the firmware has left. The picture on the screen stays.
    pub fn reset_all(&self) -> bool {
        self.reset_domains(1)
    }

    fn reset_domains(&self, bits: u32) -> bool {
        // As on Linux, a second one makes sure that the first is over.
        let is_done = (0..2).all(|_| {
            self.write(RESET_DOMAINS, bits);
            self.wait(RESET_DOMAINS, bits, 0, 2000)
        });
        let end = time::uptime_nanos() + 50_000;
        while time::uptime_nanos() < end {
            core::hint::spin_loop();
        }
        is_done
    }

    /// Stops one engine, whatever it does, and sets it up again.
    pub fn reset_engine(&self, engine: usize, status_page: u32) -> bool {
        let base = ENGINES[engine].base;
        self.turn_on(base + MODE, STOP);
        self.wait(base + MODE, 1 << 9, 1 << 9, 1000);
        let state = self.read(base + RESET);
        if state & RESET_BROKEN != 0 {
            self.turn_on(base + RESET, RESET_BROKEN);
            self.wait(base + RESET, RESET_BROKEN, 0, 700);
        } else if state & RESET_READY == 0 {
            self.turn_on(base + RESET, RESET_REQUEST);
            // If it does not answer, only force helps.
            self.wait(base + RESET, RESET_READY, RESET_READY, 700);
        }
        let is_done = self.reset_domains(ENGINES[engine].reset);
        self.write(base + RESET, RESET_REQUEST << 16);
        self.set_up_engine(engine, status_page);
        is_done
    }

    /// The first values of everything that the engines share.
    pub fn set_up(&self) {
        // Registers that exist once in each part are read from the first one that is there.
        let first = self.read(0x913c).trailing_zeros() & 0b111;
        self.change(STEERING, 0b1111 << 27 | 0b111 << 24, first << 24);
        // 14011059788
        self.change(0x9550, 0, 1 << 9);
        // 14015795083
        self.change(0x9424, 1 << 1, 0);
        // The kinds of pages: cached, write-combining, write-through, and uncached
        for (index, kind) in [3, 1, 2, 0, 3, 3, 3, 3].into_iter().enumerate() {
            self.write(PAGE_KINDS + index * 4, kind);
        }
        for index in 0..64 {
            self.write(CACHES + index * 4, cache_rule(index).0);
        }
        for index in 0..32 {
            let [low, high] = [cache_rule(index * 2).1, cache_rule(index * 2 + 1).1];
            self.write(INNER_CACHES + index * 4, low | high << 16);
        }
    }

    pub fn set_up_engine(&self, engine: usize, status_page: u32) {
        /// The rule for what goes past the caches.
        const UNCACHED: u32 = 3;
        let base = ENGINES[engine].base;
        if engine == super::RENDER {
            // 22010931296, 18011464164, 14010919138
            self.change(base + 0xa0, 0, 1 << 19);
            // 1409804808, 1606931601
            self.turn_on(0xe4f4, 1 << 8 | 1 << 14);
            // 14010229206, 1409085225
            self.turn_on(0xe48c, 1 << 9);
            // 14010826681, 1606700617, 22010271021, 18019627453
            self.turn_on(base + 0xec, 1 << 1);
            // 1406941453, and programs may choose where indirect state is
            self.turn_on(0xe18c, 1 << 15 | 1 << 0);
            // Programs choose how finely they can be interrupted.
            self.turn_on(base + 0xe0, 1 << 14);
            // Which bank of the cache an address belongs to
            self.change(0xb004, 1 << 7, 0);
        }
        if engine == super::VIDEO {
            // 14011060649
            self.change(base + 0x3f10, 0, 1 << 22);
        }
        let caches = UNCACHED << 1 | UNCACHED << 8;
        self.write(base + COMMAND_CACHE, (0x3f << 1 | 0x3f << 8) << 16 | caches);
        // The registers that programs may use although they change more than their own work. The
        // others get one that nobody notices.
        let allowed: &[u32] = match engine {
            super::RENDER => &[0x2348 | ALLOW_READING | ALLOW_FOUR, 0x7010, 0x7018, 0x7304],
            _ => &[],
        };
        for index in 0..ALLOWED_COUNT {
            let time = (base + 0x3a8) as u32 | ALLOW_READING;
            let other = if engine == super::RENDER {
                (base + 0x94) as u32
            } else {
                time
            };
            let value = allowed.get(index).copied().unwrap_or(other);
            self.write(base + ALLOWED + index * 4, value);
        }
        self.write(base + STATUS_MASK, !0);
        self.turn_on(base + GRAPHICS_MODE, NO_OLD_MODE);
        self.write(base + MODE, STOP << 16);
        self.write(base + STATUS_PAGE, status_page);
        self.read(base + STATUS_PAGE);
        // Commands that do not exist
        self.write(base + ERRORS, self.read(base + ERRORS));
        self.write(base + ERROR_MASK, !1);
    }

    /// Makes the engines forget where pages were.
    pub fn forget_pages(&self) -> bool {
        const ENGINE_BIT: u32 = 1;
        /// Render, copies, video, and changing video
        const TABLES: [usize; 4] = [0xced8, 0xcee4, 0xcedc, 0xcee0];
        self.write(TABLES[0], ENGINE_BIT);
        self.write(TABLES[1], ENGINE_BIT);
        self.turn_on(TABLES[2], ENGINE_BIT);
        self.turn_on(TABLES[3], ENGINE_BIT);
        // 2207587034
        self.write(0xceec, 1);
        TABLES
            .iter()
            .all(|&at| self.wait(at, ENGINE_BIT, 0, TLB_DONE_MS * 1000))
    }

    pub fn allow_interrupts(&self) {
        let both = ENGINE_INTERRUPTS << 16 | ENGINE_INTERRUPTS;
        let first = !(ENGINE_INTERRUPTS << 16);
        self.write(0x19_0030, both);
        self.write(0x19_0034, both);
        // Render, copies, video, and changing video
        for at in [0x19_0090, 0x19_00a0, 0x19_00a8, 0x19_00d0] {
            self.write(at, first);
        }
        self.write(MASTER_INTERRUPT, MASTER_ON);
    }

    /// Takes the interrupts, and returns a bit for each engine that has one, and whether the display
    /// has one, too.
    pub fn take_interrupts(&self) -> (u32, bool) {
        const OF_DISPLAY: u32 = 1 << 16;
        self.write(MASTER_INTERRUPT, 0);
        let master = self.read(MASTER_INTERRUPT);
        let mut engines = 0;
        for bank in 0..2 {
            if master & 1 << bank == 0 {
                continue;
            }
            let waiting = self.read(INTERRUPTS + bank * 4);
            for bit in (0..32).filter(|bit| waiting & 1 << bit != 0) {
                self.write(SELECTOR + bank * 4, 1 << bit);
                if !self.wait(
                    IDENTITY + bank * 4,
                    IDENTITY_IS_VALID,
                    IDENTITY_IS_VALID,
                    100,
                ) {
                    continue;
                }
                let identity = self.read(IDENTITY + bank * 4);
                self.write(IDENTITY + bank * 4, IDENTITY_IS_VALID);
                let (class, instance) = (identity >> 16 & 0b111, identity >> 20 & 0x3f);
                let found = ENGINES.iter().position(|engine| engine.class == class);
                if let (Some(engine), 0) = (found, instance) {
                    engines |= 1 << engine;
                }
            }
            self.write(INTERRUPTS + bank * 4, waiting);
        }
        (engines, master & OF_DISPLAY != 0)
    }

    /// Allows the next ones after `take_interrupts`.
    pub fn end_interrupts(&self) {
        self.write(MASTER_INTERRUPT, MASTER_ON);
    }
}

/// A value for a register whose upper half says which bits count.
pub const fn turn_on(bits: u32) -> u32 {
    bits << 16 | bits
}

/// How the caches treat memory that a program uses with this number: for the last one, which the
/// CPU has too, and for the one of the GPU alone. Programs know the numbers.
fn cache_rule(index: usize) -> (u32, u32) {
    const UNCACHED: u32 = 1;
    const CACHED: u32 = 3;
    const LAST_CACHE: u32 = 1 << 2;
    const OTHERS: u32 = 1 << 6;
    let age = |age: u32| CACHED | LAST_CACHE | age << 4;
    let skip = |rule: u32| rule << 8;
    let half = |rule: u32| rule << 8 | 1 << 7;
    let (last, inner) = match index {
        3 | 51 => (UNCACHED | LAST_CACHE, UNCACHED),
        4 | 49 | 61 => (UNCACHED | LAST_CACHE, CACHED),
        5 | 50 | 60 | 62 | 63 => (age(3), UNCACHED),
        6 => (age(1), UNCACHED),
        7 => (age(1), CACHED),
        8 => (age(2), UNCACHED),
        9 => (age(2), CACHED),
        10 => (age(3) | OTHERS, UNCACHED),
        11 => (age(3) | OTHERS, CACHED),
        12 => (age(1) | OTHERS, UNCACHED),
        13 => (age(1) | OTHERS, CACHED),
        14 => (age(2) | OTHERS, UNCACHED),
        15 => (age(2) | OTHERS, CACHED),
        18 => (age(3) | 3 << 17, CACHED),
        19 => (age(3) | skip(7), CACHED),
        20 => (age(3) | skip(3), CACHED),
        21 => (age(3) | skip(1), CACHED),
        22 => (age(3) | half(3), CACHED),
        23 => (age(3) | half(7), CACHED),
        // 2 and 48, and those without a meaning
        _ => (age(3), CACHED),
    };
    (last, inner << 4)
}
