//! What an engine has to know to work for somebody: its registers, and a ring with commands.
//!
//! The layout is that of Linux (`xe_lrc.c`) for graphics 12.0.

use super::{
    ENGINES, RENDER, VIDEO, VIDEO_CHANGE,
    memory::{CommonBlock, CommonTable},
    registers::turn_on,
};

/// The first page is for the engine to report to, and has free places.
const REPORT: usize = 0;
const DONE: usize = REPORT + 512;
const STARTED: usize = DONE + 8;
const REGISTERS: usize = 0x1000;

// Numbers of values among the registers
const CONTROL: usize = 0x03;
const HEAD: usize = 0x05;
const TAIL: usize = 0x07;
const START: usize = 0x09;
const LENGTH: usize = 0x0b;
const FIRST_COMMANDS: usize = 0x15;
const FIRST_COMMANDS_PLACE: usize = 0x17;
const TIME: usize = 0x23;
const ROOT_HIGH: usize = 0x31;
const ROOT_LOW: usize = 0x33;

const NO_RESTORE: u32 = 1 << 0;
const NO_WAITING_SWITCH: u32 = 1 << 3;

// Commands
const NOOP: u32 = 0;
const USER_INTERRUPT: u32 = 0x02 << 23;
const CHECK: u32 = 0x05 << 23;
const SWITCHING: u32 = 0x08 << 23;
const END: u32 = 0x0a << 23;
const WAIT_FOR_REGISTER: u32 = 0x1c << 23 | 3 | 1 << 16 | 1 << 15 | 4 << 12;
const STORE: u32 = 0x20 << 23;
const LOAD_REGISTERS: u32 = 0x22 << 23;
const OWN_REGISTERS: u32 = 1 << 19;
const POSTED: u32 = 1 << 12;
const FLUSH: u32 = 0x26 << 23 | 2;
const FLUSH_AND_STORE: u32 = FLUSH | 1 << 14;
const FORGET_PAGES: u32 = 1 << 18;
const LOAD_REGISTER: u32 = 0x29 << 23 | 2;
const BATCH: u32 = 0x31 << 23 | 1;
const OF_PROGRAM: u32 = 1 << 8;
const PIPE: u32 = 0x3 << 29 | 0x3 << 27 | 0x2 << 24 | 4;
const COMMON: u32 = 1 << 22;

/// Which registers are in a context: how many follow with one command, or how many values stay
/// empty.
enum Part {
    Skip(usize),
    /// With whether the engine need not wait for the last write.
    Load(&'static [u16], bool),
}

const FIRST: &[u16] = &[
    0x244, 0x034, 0x030, 0x038, 0x03c, 0x168, 0x140, 0x110, 0x1c0, 0x1c4, 0x1c8, 0x180, 0x2b4,
];
const SECOND: &[u16] = &[
    0x3a8, 0x28c, 0x288, 0x284, 0x280, 0x27c, 0x278, 0x274, 0x270,
];
const OTHERS: &[u16] = &[
    0x588, 0x588, 0x588, 0x588, 0x588, 0x588, 0x028, 0x09c, 0x0c0, 0x178, 0x17c, 0x358, 0x170,
    0x150, 0x154, 0x158, 0x41c, 0x600, 0x604, 0x608, 0x60c, 0x610, 0x614, 0x618, 0x61c, 0x620,
    0x624, 0x628, 0x62c, 0x630, 0x634, 0x638, 0x63c, 0x640, 0x644, 0x648, 0x64c, 0x650, 0x654,
    0x658, 0x65c, 0x660, 0x664, 0x668, 0x66c, 0x670, 0x674, 0x678, 0x67c, 0x068, 0x084,
];
const SIMPLE_PARTS: &[Part] = &[
    Part::Skip(1),
    Part::Load(FIRST, true),
    Part::Skip(5),
    Part::Load(SECOND, true),
];
const RENDER_PARTS: &[Part] = &[
    Part::Skip(1),
    Part::Load(FIRST, true),
    Part::Skip(5),
    Part::Load(SECOND, true),
    Part::Load(&[0x1b0, 0x5a8, 0x5ac], true),
    Part::Skip(6),
    Part::Load(&[0x0c8], false),
    Part::Skip(13),
    Part::Load(OTHERS, true),
    Part::Skip(1),
];

/// Where the values for some registers are, which the engine loads again after a switch.
const GENERAL: u16 = 0x600;
const COMMAND_CACHE: u16 = 0x84;

pub struct Context {
    memory: CommonBlock,
    engine: usize,
    ring: usize,
    ring_len: usize,
    tail: usize,
    /// Where the engine was when somebody last looked.
    head: usize,
}

/// One piece of work, as the ring gets it.
pub struct Work<'a> {
    pub number: u32,
    /// Commands of the program, at its addresses.
    pub batches: &'a [u64],
    /// What to write at an address of the program at the end, which others wait for.
    pub writes: &'a [(u64, u64)],
    /// Whether the engine still knows where pages were.
    pub forget_pages: bool,
}

/// The most values that a piece of work without batches and writes takes in the ring.
const MOST: usize = 96;

impl Context {
    /// Pages with registers, with the first page
    fn image_len(engine: usize) -> usize {
        if engine == RENDER {
            15 * 4096
        } else {
            3 * 4096
        }
    }

    /// `first` is what the engine has saved after its own first work. Without it, this is for that
    /// work.
    pub fn new(
        table: &'static CommonTable,
        engine: usize,
        root: u64,
        first: Option<&[u8]>,
    ) -> Option<Self> {
        let image_len = Self::image_len(engine);
        let ring_len = if engine == RENDER { 0x8000 } else { 0x4000 };
        let commands = image_len;
        let ring = image_len + 0x1000;
        let memory = CommonBlock::new(table, ring + ring_len)?;
        match first {
            Some(first) => memory.block.write(REGISTERS, first),
            None => write_registers(&memory, engine),
        }
        let context = Self {
            memory,
            engine,
            ring,
            ring_len,
            tail: 0,
            head: 0,
        };
        let restore = if first.is_some() {
            NO_RESTORE << 16
        } else {
            turn_on(NO_RESTORE)
        };
        context.set(CONTROL, turn_on(NO_WAITING_SWITCH) | restore);
        context.set(START, context.memory.address + ring as u32);
        context.set(HEAD, 0);
        context.set(TAIL, 0);
        context.set(LENGTH, (ring_len - 0x1000) as u32 | 1);
        context.set(TIME, 0);
        context.set(ROOT_HIGH, (root >> 32) as u32);
        context.set(ROOT_LOW, root as u32);
        context.write_first_commands(commands);
        Some(context)
    }

    /// What the engine saved, for new contexts.
    pub fn image(&self) -> alloc::vec::Vec<u8> {
        let mut image = alloc::vec![0; Self::image_len(self.engine) - REGISTERS];
        self.memory.block.read(REGISTERS, &mut image);
        image
    }

    /// Commands that the engine runs in the middle of loading this context.
    fn write_first_commands(&self, at: usize) {
        const AFTER_REGISTERS: u32 = 0xd << 6;
        let mut commands = Commands::new();
        if self.engine == RENDER {
            // 16010904313: the time can be wrong after loading, so it is loaded thrice.
            let time = self.memory.address + (REGISTERS + TIME * 4) as u32;
            for flags in [1 << 21, 1 << 21, 0] {
                commands.add(&[
                    LOAD_REGISTER | COMMON | OWN_REGISTERS | flags,
                    0x3a8,
                    time,
                    0,
                ]);
            }
            // 1607983814: the same for the way in which commands are cached
            let cache = self.memory.address + (REGISTERS + self.place(COMMAND_CACHE) * 4) as u32;
            let general = self.memory.address + (REGISTERS + self.place(GENERAL) * 4) as u32;
            let load = LOAD_REGISTER | COMMON | OWN_REGISTERS;
            commands.add(&[load, GENERAL.into(), cache, 0]);
            let copy = 0x2a << 23 | 1 | 1 << 18 | OWN_REGISTERS;
            commands.add(&[copy, GENERAL.into(), COMMAND_CACHE.into()]);
            commands.add(&[load, GENERAL.into(), general, 0]);
            // 18022495364
            commands.add(&[LOAD_REGISTERS | OWN_REGISTERS | 1, 0xd8, turn_on(1 << 6)]);
        }
        self.add_forgetting_compression(&mut commands);
        while !commands.values().len().is_multiple_of(16) {
            commands.add(&[NOOP]);
        }
        let lines = commands.values().len() / 16;
        if lines == 0 {
            return;
        }
        for (index, value) in commands.values().iter().enumerate() {
            self.memory.write(at + index * 4, *value);
        }
        self.set(
            FIRST_COMMANDS,
            self.memory.address + at as u32 | lines as u32,
        );
        self.set(FIRST_COMMANDS_PLACE, AFTER_REGISTERS);
    }

    /// 1809175790: the engine can remember a table about compressed pictures too long.
    fn add_forgetting_compression(&self, commands: &mut Commands) {
        let register = match self.engine {
            RENDER => 0x4208,
            VIDEO => 0x4218,
            VIDEO_CHANGE => 0x4238,
            _ => return,
        };
        commands.add(&[LOAD_REGISTERS | 1 << 17 | 1, register, 1]);
        commands.add(&[WAIT_FOR_REGISTER, 0, register, 0, 0]);
    }

    /// The number of the value for a register among all.
    fn place(&self, register: u16) -> usize {
        let mut at = 0;
        for part in parts(self.engine) {
            match part {
                Part::Skip(count) => at += count,
                Part::Load(registers, _) => {
                    if let Some(index) = registers.iter().position(|&other| other == register) {
                        return at + 2 + index * 2;
                    }
                    at += 1 + registers.len() * 2;
                }
            }
        }
        unreachable!("the register is in the list")
    }

    fn set(&self, index: usize, value: u32) {
        self.memory.write(REGISTERS + index * 4, value);
    }

    /// The number of the last work that is done.
    pub fn done(&self) -> u32 {
        self.memory.read(DONE)
    }

    pub fn set_done(&self, number: u32) {
        self.memory.write(DONE, number);
    }

    /// What an engine needs to load it. The number tells contexts apart.
    pub fn description(&self, number: u32) -> u64 {
        const VALID: u64 = 1 << 0;
        const LONG_ADDRESSES: u64 = 3 << 3;
        const HAS_TABLES: u64 = 1 << 8;
        let class = u64::from(ENGINES[self.engine].class) << 61;
        u64::from(self.memory.address)
            | VALID
            | LONG_ADDRESSES
            | HAS_TABLES
            | u64::from(number) << 37
            | class
    }

    /// Lets the engine see what is new in the ring, when it gets the context the next time.
    pub fn publish(&self) {
        self.set(TAIL, self.tail as u32);
    }

    /// After the engine was stopped, it continues behind everything that was in the ring.
    pub fn skip_all(&mut self) {
        self.head = self.tail;
        self.set(HEAD, self.tail as u32);
        self.set(TAIL, self.tail as u32);
        self.set(CONTROL, turn_on(NO_WAITING_SWITCH) | NO_RESTORE << 16);
    }

    /// Notes that everything up to a position in the ring is done.
    pub fn free_to(&mut self, position: usize) {
        self.head = position;
    }

    pub fn has_room(&self, work: &Work) -> bool {
        let needed = (MOST + work.batches.len() * 4 + work.writes.len() * 6) * 4;
        let used = (self.tail + self.ring_len - self.head) % self.ring_len;
        // The end is filled up when something does not fit there.
        used + needed * 2 + 64 < self.ring_len
    }

    /// Puts work into the ring, and returns the position behind it.
    pub fn add(&mut self, work: &Work) -> usize {
        let mut commands = Commands::new();
        let at = |place: usize| self.memory.address + place as u32;
        let store_started = [STORE | COMMON | 2, at(STARTED), 0, work.number];
        match self.engine {
            RENDER => {
                const CHANGES: u32 = 1 << 28 | 1 << 20 | 1 << 13 | 1 << 12 | 1 << 7 | 1 << 5 | 1;
                const READ: u32 = 1 << 29
                    | 1 << 20
                    | 1 << 11
                    | 1 << 10
                    | 1 << 4
                    | 1 << 3
                    | 1 << 2
                    | 1 << 14
                    | 1 << 21;
                /// In the first page of the context
                const NOWHERE: u32 = 0x34 * 4;
                let write_back = [PIPE | 1 << 9, CHANGES, 0, 0, 0, 0];
                commands.add(&write_back);
                commands.add(&[CHECK | 1 << 8 | 1]);
                let pages = if work.forget_pages { 1 << 18 } else { 0 };
                commands.add(&[PIPE | 1 << 10, READ | pages, NOWHERE, 0, 0, 0]);
                self.add_forgetting_compression(&mut commands);
                commands.add(&[CHECK | 1 << 8]);
                commands.add(&store_started);
                add_batches(&mut commands, work);
                commands.add(&write_back);
                add_writes(&mut commands, work);
                let store = 1 << 24 | 1 << 14 | 1 << 7 | 1 << 20;
                commands.add(&[PIPE, store, at(DONE), 0, work.number, 0]);
            }
            _ => {
                commands.add(&[CHECK | 1 << 8 | 1]);
                self.add_forgetting_compression(&mut commands);
                if work.forget_pages {
                    let flush = FLUSH_AND_STORE | FORGET_PAGES;
                    commands.add(&[flush, at(STARTED) | 1 << 2, 0, work.number]);
                }
                commands.add(&[CHECK | 1 << 8]);
                commands.add(&store_started);
                add_batches(&mut commands, work);
                if !work.writes.is_empty() {
                    commands.add(&[FLUSH, 0, 0, 0]);
                    add_writes(&mut commands, work);
                }
                commands.add(&[FLUSH_AND_STORE, at(DONE) | 1 << 2, 0, work.number]);
            }
        }
        commands.add(&[USER_INTERRUPT, SWITCHING | 1, CHECK]);
        // The end of the ring has to be at an even value.
        if !commands.values().len().is_multiple_of(2) {
            commands.add(&[NOOP]);
        }
        self.put(commands.values());
        self.tail
    }

    /// Registers that belong to a context, for the work that makes the first one.
    pub fn add_values(&mut self, values: &[(u32, u32)]) {
        let mut commands = Commands::new();
        for &(register, value) in values {
            commands.add(&[LOAD_REGISTERS | 1, register, value]);
        }
        if !commands.values().len().is_multiple_of(2) {
            commands.add(&[NOOP]);
        }
        self.put(commands.values());
    }

    fn put(&mut self, values: &[u32]) {
        let len = values.len() * 4;
        if self.tail + len > self.ring_len {
            while self.tail < self.ring_len {
                self.memory.write(self.ring + self.tail, NOOP);
                self.tail += 4;
            }
            self.tail = 0;
        }
        for (index, value) in values.iter().enumerate() {
            self.memory.write(self.ring + self.tail + index * 4, *value);
        }
        self.tail = (self.tail + len) % self.ring_len;
    }
}

fn add_batches(commands: &mut Commands, work: &Work) {
    commands.add(&[SWITCHING | 1]);
    for &batch in work.batches {
        commands.add(&[BATCH | OF_PROGRAM, batch as u32, (batch >> 32) as u32]);
    }
    // Nobody may come between the end and the news about it.
    commands.add(&[SWITCHING]);
}

fn add_writes(commands: &mut Commands, work: &Work) {
    for &(address, value) in work.writes {
        let (low, high) = (address as u32, (address >> 32) as u32);
        let store = STORE | 1 << 21 | 3;
        commands.add(&[store, low, high, value as u32, (value >> 32) as u32]);
    }
}

fn parts(engine: usize) -> &'static [Part] {
    if engine == RENDER {
        RENDER_PARTS
    } else {
        SIMPLE_PARTS
    }
}

fn write_registers(memory: &CommonBlock, engine: usize) {
    let base = ENGINES[engine].base as u32;
    let mut at = REGISTERS;
    let mut put = |value: Option<u32>| {
        if let Some(value) = value {
            memory.write(at, value);
        }
        at += 4;
    };
    for part in parts(engine) {
        match part {
            Part::Skip(count) => (0..*count).for_each(|_| put(None)),
            Part::Load(list, is_posted) => {
                let posted = if *is_posted { POSTED } else { 0 };
                let count = list.len() as u32 * 2 - 1;
                put(Some(LOAD_REGISTERS | OWN_REGISTERS | posted | count));
                for &register in *list {
                    put(Some(base + u32::from(register)));
                    put(None);
                }
            }
        }
    }
    put(Some(END | 1));
}

/// Values on their way into a ring.
struct Commands {
    values: alloc::vec::Vec<u32>,
}

impl Commands {
    fn new() -> Self {
        Self {
            values: alloc::vec::Vec::with_capacity(MOST),
        }
    }

    fn add(&mut self, values: &[u32]) {
        self.values.extend_from_slice(values);
    }

    fn values(&self) -> &[u32] {
        &self.values
    }
}
