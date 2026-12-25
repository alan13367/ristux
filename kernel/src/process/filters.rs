//! Filters that a program puts between itself and the kernel (`seccomp`).
//!
//! A filter is a small program in the classic instructions of BPF. It sees the number and the
//! arguments of a call, and says what happens with it. A thread can only add filters, and new
//! threads and programs keep them. They come in addition to sandboxes, which the kernel understands
//! itself: a browser uses filters to give up what the part that shows pages never needs.

use alloc::{sync::Arc, vec::Vec};

use super::{Pid, current_pid, with_table};
use crate::{
    arch::x86_64::idt::TrapFrame,
    sched::{self, Thread},
};

/// What a filter reads: number, architecture, address of the instruction, and six arguments.
const DATA_WORDS: usize = 16;
const DATA_SIZE: u32 = DATA_WORDS as u32 * 4;
/// `AUDIT_ARCH_X86_64`
pub const ARCHITECTURE: u32 = 0xc000_003e;
pub const MOST_INSTRUCTIONS: usize = 4096;
/// Of all filters of a thread, of which each counts four more.
const MOST_IN_ALL: usize = 32768;
/// Numbers of calls for which the answer is kept if it depends on nothing else.
const KNOWN: usize = 512;
const PLACES: usize = 16;

const ACTION: u32 = 0xffff_0000;
const KILL_PROCESS: u32 = 0x8000_0000;
const KILL_THREAD: u32 = 0;
const TRAP: u32 = 0x0003_0000;
const ERRNO: u32 = 0x0005_0000;
const LOG: u32 = 0x7ffc_0000;
const ALLOW: u32 = 0x7fff_0000;
/// What filters can use here. Those that ask another program are missing.
pub const ACTIONS: [u32; 6] = [KILL_PROCESS, KILL_THREAD, TRAP, ERRNO, LOG, ALLOW];

/// What happens with a call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verdict {
    Allow,
    /// It fails with this number, or gives 0.
    Fail(u16),
    /// The thread gets `SIGSYS` with this number, and can do something else in its handler.
    Trap(u16),
    EndThread,
    EndProcess,
    /// The same as `EndThread` for a strict thread, which gets `SIGKILL`.
    Kill,
    /// Nobody is there whom it could ask.
    Missing,
}

impl Verdict {
    fn new(answer: u32) -> Self {
        let number = answer as u16;
        match answer & ACTION {
            ALLOW | LOG => Self::Allow,
            ERRNO => Self::Fail(number.min(4095)),
            TRAP => Self::Trap(number),
            KILL_THREAD => Self::EndThread,
            KILL_PROCESS => Self::EndProcess,
            0x7ff0_0000 | 0x7fc0_0000 => Self::Missing,
            // An unknown action is the strictest one.
            _ => Self::EndProcess,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Instruction {
    code: u16,
    /// How many instructions to skip if a comparison is true, and if not.
    if_true: u8,
    if_false: u8,
    value: u32,
}

impl Instruction {
    pub const SIZE: usize = 8;

    pub fn new(bytes: [u8; Self::SIZE]) -> Self {
        let [a, b, if_true, if_false, value @ ..] = bytes;
        Self {
            code: u16::from_le_bytes([a, b]),
            if_true,
            if_false,
            value: u32::from_le_bytes(value),
        }
    }
}

pub struct Filter {
    program: Vec<Instruction>,
    /// The one that was there before. All of them are asked.
    before: Option<Arc<Filter>>,
    /// Calls that this one and all before it allow, whatever the arguments are.
    allowed: [u64; KNOWN / 64],
    /// Whether it is the one that leaves only four calls. It is always the last.
    is_strict: bool,
    /// How many there are with those before.
    count: usize,
    instructions: usize,
}

impl Drop for Filter {
    fn drop(&mut self) {
        // One after the other, because there can be thousands, and the stack is small.
        let mut next = self.before.take();
        while let Some(mut filter) = next.and_then(Arc::into_inner) {
            next = filter.before.take();
        }
    }
}

impl Filter {
    /// Nothing if the program is not a valid one.
    fn new(program: Vec<Instruction>, is_strict: bool) -> Option<Self> {
        if !is_valid(&program) {
            return None;
        }
        let mut filter = Self {
            instructions: program.len() + 4,
            program,
            before: None,
            allowed: [0; KNOWN / 64],
            is_strict,
            count: 1,
        };
        for number in 0..KNOWN {
            let mut data = [0; DATA_WORDS];
            data[0] = number as u32;
            data[1] = ARCHITECTURE;
            if let (ALLOW, false) = run(&filter.program, &data) {
                filter.allowed[number / 64] |= 1 << (number % 64);
            }
        }
        Some(filter)
    }

    /// Puts it after another one. Returns false if that would be too many.
    fn follow(&mut self, before: Arc<Self>) -> bool {
        self.instructions += before.instructions;
        self.count += before.count;
        for (own, other) in self.allowed.iter_mut().zip(before.allowed) {
            *own &= other;
        }
        self.before = Some(before);
        self.instructions <= MOST_IN_ALL
    }

    fn allows_always(&self, number: u64) -> bool {
        let number = number as usize;
        number < KNOWN && self.allowed[number / 64] >> (number % 64) & 1 != 0
    }

    /// The strictest answer counts, and of equal ones that of the newest filter.
    fn ask(&self, data: &[u32; DATA_WORDS]) -> Verdict {
        // As numbers with a sign, the strictest action is the smallest.
        let rank = |answer: u32| (answer & ACTION) as i32;
        let mut strictest = run(&self.program, data).0;
        let mut next = self.before.as_deref();
        while let Some(filter) = next {
            let answer = run(&filter.program, data).0;
            if rank(answer) < rank(strictest) {
                strictest = answer;
            }
            next = filter.before.as_deref();
        }
        match Verdict::new(strictest) {
            Verdict::EndThread if self.is_strict => Verdict::Kill,
            verdict => verdict,
        }
    }

    /// Whether `other` is this one, or came before it.
    fn has(&self, other: &Arc<Self>) -> bool {
        let mut next = Some(self);
        while let Some(filter) = next {
            if core::ptr::eq(filter, Arc::as_ptr(other)) {
                return true;
            }
            next = filter.before.as_deref();
        }
        false
    }
}

/// Whether a program ends, reads only what is there, and has only known instructions.
fn is_valid(program: &[Instruction]) -> bool {
    if program.is_empty() || program.len() > MOST_INSTRUCTIONS {
        return false;
    }
    // Which places of the memory have a value, on every way to an instruction
    let mut known = alloc::vec![u16::MAX; program.len()];
    let mut here = 0u16;
    for (at, instruction) in program.iter().enumerate() {
        here &= known[at];
        let left = program.len() - at - 1;
        let value = instruction.value;
        let mut reach = |skipped: usize, here: u16| {
            if skipped < left {
                known[at + 1 + skipped] &= here;
            }
            skipped < left
        };
        let is_right = match instruction.code {
            // Loads
            0x20 => value < DATA_SIZE && value.is_multiple_of(4),
            0x00 | 0x01 | 0x80 | 0x81 => true,
            0x60 | 0x61 => (value as usize) < PLACES && here >> value & 1 != 0,
            // Stores
            0x02 | 0x03 => {
                let is_right = (value as usize) < PLACES;
                if is_right {
                    here |= 1 << value;
                }
                is_right
            }
            // Calculations
            0x34 => value != 0,
            0x64 | 0x74 => value < 32,
            0x04 | 0x0c | 0x14 | 0x1c | 0x24 | 0x2c | 0x3c | 0x44 | 0x4c | 0x54 | 0x5c | 0x6c
            | 0x7c | 0x84 | 0xa4 | 0xac | 0x07 | 0x87 => true,
            // Jumps, which only go forward
            0x05 => {
                let is_right = reach(value as usize, here);
                here = u16::MAX;
                is_right
            }
            0x15 | 0x1d | 0x25 | 0x2d | 0x35 | 0x3d | 0x45 | 0x4d => {
                let is_right = reach(instruction.if_true.into(), here)
                    && reach(instruction.if_false.into(), here);
                here = u16::MAX;
                is_right
            }
            // Answers
            0x06 | 0x16 => {
                here = u16::MAX;
                true
            }
            _ => false,
        };
        if !is_right {
            return false;
        }
    }
    matches!(program.last(), Some(last) if matches!(last.code, 0x06 | 0x16))
}

/// Runs a valid program. Returns the answer, and whether it depends on more than the number of
/// the call.
fn run(program: &[Instruction], data: &[u32; DATA_WORDS]) -> (u32, bool) {
    let (mut a, mut x) = (0u32, 0u32);
    let mut memory = [0u32; PLACES];
    let mut has_read_more = false;
    let mut at = 0;
    while let Some(instruction) = program.get(at) {
        at += 1;
        let value = instruction.value;
        // Calculations and comparisons are with the value or with X.
        let other = if instruction.code & 8 != 0 { x } else { value };
        let mut jump = |is_true: bool| {
            at += usize::from(match is_true {
                true => instruction.if_true,
                false => instruction.if_false,
            });
        };
        match instruction.code {
            0x20 => {
                has_read_more |= value >= 8;
                a = data[value as usize / 4 % DATA_WORDS];
            }
            0x00 => a = value,
            0x01 => x = value,
            0x80 => a = DATA_SIZE,
            0x81 => x = DATA_SIZE,
            0x60 => a = memory[value as usize % PLACES],
            0x61 => x = memory[value as usize % PLACES],
            0x02 => memory[value as usize % PLACES] = a,
            0x03 => memory[value as usize % PLACES] = x,
            0x04 | 0x0c => a = a.wrapping_add(other),
            0x14 | 0x1c => a = a.wrapping_sub(other),
            0x24 | 0x2c => a = a.wrapping_mul(other),
            0x34 | 0x3c => match a.checked_div(other) {
                Some(result) => a = result,
                None => return (KILL_THREAD, has_read_more),
            },
            0x44 | 0x4c => a |= other,
            0x54 | 0x5c => a &= other,
            0x64 | 0x6c => a = a.wrapping_shl(other),
            0x74 | 0x7c => a = a.wrapping_shr(other),
            0x84 => a = a.wrapping_neg(),
            0xa4 | 0xac => a ^= other,
            0x07 => x = a,
            0x87 => a = x,
            0x05 => at += value as usize,
            0x15 | 0x1d => jump(a == other),
            0x25 | 0x2d => jump(a > other),
            0x35 | 0x3d => jump(a >= other),
            0x45 | 0x4d => jump(a & other != 0),
            0x06 => return (value, has_read_more),
            0x16 => return (a, has_read_more),
            _ => break,
        }
    }
    (KILL_PROCESS, has_read_more)
}

/// What the filters of the current thread say about a call.
pub fn ask_filters(frame: &TrapFrame) -> Verdict {
    let Some(filter) = sched::current().and_then(Thread::filter) else {
        return Verdict::Allow;
    };
    if filter.allows_always(frame.rax) {
        return Verdict::Allow;
    }
    let mut data = [0; DATA_WORDS];
    data[0] = frame.rax as u32;
    data[1] = ARCHITECTURE;
    let words = [
        frame.rip, frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9,
    ];
    for (pair, word) in data[2..].chunks_exact_mut(2).zip(words) {
        pair[0] = word as u32;
        pair[1] = (word >> 32) as u32;
    }
    filter.ask(&data)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilterError {
    Invalid,
    TooMany,
    /// This thread has other filters.
    Different(Pid),
}

/// Leaves the current thread only the calls that this program allows.
pub fn be_strict(program: Vec<Instruction>) -> Result<(), FilterError> {
    let filter = Filter::new(program, true).ok_or(FilterError::Invalid)?;
    add(filter, false)
}

/// Adds a filter to the current thread, or to all threads of the process.
pub fn add_filter(program: Vec<Instruction>, is_for_all: bool) -> Result<(), FilterError> {
    let filter = Filter::new(program, false).ok_or(FilterError::Invalid)?;
    add(filter, is_for_all)
}

fn add(mut filter: Filter, is_for_all: bool) -> Result<(), FilterError> {
    let current = sched::current().ok_or(FilterError::Invalid)?;
    let pid = current_pid().ok_or(FilterError::Invalid)?;
    // Only the thread itself, or another one that has the lock of the table, changes this.
    with_table(|table| {
        let before = current.filter();
        let process = table.get(pid).ok_or(FilterError::Invalid)?;
        let threads = process.threads.iter().filter_map(|it| it.handle.as_ref());
        if is_for_all {
            for thread in threads.clone() {
                let is_older = match (thread.filter(), &before) {
                    (None, _) => true,
                    (Some(other), Some(before)) => before.has(&other),
                    (Some(_), None) => false,
                };
                if !is_older {
                    return Err(FilterError::Different(thread.id()));
                }
            }
        }
        if let Some(before) = before
            && !filter.follow(before)
        {
            return Err(FilterError::TooMany);
        }
        let filter = Arc::new(filter);
        if is_for_all {
            threads.for_each(|thread| thread.set_filter(Some(Arc::clone(&filter))));
        } else {
            current.set_filter(Some(filter));
        }
        Ok(())
    })
}

/// The mode of a thread as Linux counts it, and how many filters it has.
pub fn filter_mode(thread: &Thread) -> (u8, usize) {
    match thread.filter() {
        None => (0, 0),
        Some(filter) if filter.is_strict => (1, 0),
        Some(filter) => (2, filter.count),
    }
}

/// Whether the current thread has any.
pub fn has_filters() -> bool {
    sched::current().is_some_and(|thread| thread.filter().is_some())
}
