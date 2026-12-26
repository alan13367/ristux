//! Measures against processors that run ahead with wrong guesses, and leave traces of what they
//! should not have read.
//!
//! What a processor needs depends on its age, and it says so itself. The names of the flaws and of
//! the boot options are those of Linux: `mitigations=off` for none, and `pti=on` or `pti=off` for
//! separate page tables.

use alloc::{string::String, vec::Vec};
use core::{
    arch::{
        asm, global_asm,
        x86_64::{__cpuid, __cpuid_count},
    },
    sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
};

use super::processor;
use crate::{boot_config, memory::paging};

const IA32_SPEC_CTRL: u32 = 0x48;
const IA32_PRED_CMD: u32 = 0x49;
const IA32_ARCH_CAPABILITIES: u32 = 0x10a;
const IA32_EFER: u32 = 0xc000_0080;
/// Jumps in the kernel are not guessed from those of programs.
const RESTRICT_JUMPS: u64 = 1 << 0;
/// The history of jumps in programs does not count either.
const RESTRICT_HISTORY: u64 = 1 << 10;
/// The same as `RESTRICT_JUMPS`, on processors of AMD.
const EFER_AUTOMATIC: u64 = 1 << 21;

/// The entry code of the kernel reads these two, so they are numbers.
#[unsafe(no_mangle)]
static distrusts_each_time: AtomicU8 = AtomicU8::new(0);
/// Whether `verw` clears the buffers on the way to a program. In the code, because this is read
/// with the page tables of the program, too.
#[unsafe(no_mangle)]
static clears_buffers: AtomicU8 = AtomicU8::new(0);

/// Whether the processor can forget what it has learned about jumps.
static CAN_FORGET: AtomicBool = AtomicBool::new(false);
/// What each processor gets in `IA32_SPEC_CTRL`, and whether AMD's way is there.
static CONTROL: AtomicU64 = AtomicU64::new(0);
static IS_AUTOMATIC: AtomicBool = AtomicBool::new(false);
/// The flaws that it has, as bits of `NAMES`.
static FLAWS: AtomicU32 = AtomicU32::new(0);

const NAMES: [&str; 7] = [
    "cpu_meltdown",
    "spectre_v1",
    "spectre_v2",
    "mds",
    "mmio_stale_data",
    "rfds",
    "bhi",
];
const MELTDOWN: u32 = 1 << 0;
const SPECTRE: u32 = 1 << 1 | 1 << 2;
const BUFFERS: u32 = 1 << 3;
const STALE_DATA: u32 = 1 << 4;
const REGISTERS: u32 = 1 << 5;
const HISTORY: u32 = 1 << 6;

global_asm!(
    r#"
.text
// Calls and returns are guessed from the last ones. Afterwards these lead nowhere.
.global fill_return_buffer
fill_return_buffer:
.rept 32
    call 2f
    int3
2:
.endr
    add rsp, 256
    lfence
    ret
"#
);

unsafe extern "C" {
    fn fill_return_buffer();
}

/// What the processor says about itself.
struct Facts {
    is_intel: bool,
    /// Processors of Intel that do not guess at all.
    is_simple: bool,
    can_restrict: bool,
    can_restrict_once: bool,
    can_forget: bool,
    is_automatic: bool,
    can_restrict_history: bool,
    clears_buffers: bool,
    /// `IA32_ARCH_CAPABILITIES`, or 0.
    capabilities: u64,
}

impl Facts {
    fn read() -> Self {
        let processor = processor::describe();
        let is_intel = processor.vendor == "GenuineIntel";
        let is_amd = processor.vendor == "AuthenticAMD" || processor.vendor == "HygonGenuine";
        let features = match __cpuid(0).eax {
            7.. => __cpuid_count(7, 0),
            _ => __cpuid(0x8000_0000),
        };
        let edx = if __cpuid(0).eax >= 7 { features.edx } else { 0 };
        let has = |bit: u32| edx & 1 << bit != 0;
        let more = has(29) && is_intel;
        let extended = __cpuid(0x8000_0000).eax;
        let leaf = |leaf: u32| (is_amd && extended >= leaf).then(|| __cpuid(leaf));
        let amd = leaf(0x8000_0008).map_or(0, |leaf| leaf.ebx);
        let newer = leaf(0x8000_0021).map_or(0, |leaf| leaf.eax);
        let capabilities = if more {
            paging::read_msr(IA32_ARCH_CAPABILITIES)
        } else {
            0
        };
        let has_history = __cpuid(0).eax >= 7
            && __cpuid_count(7, 0).eax >= 2
            && __cpuid_count(7, 2).edx & 1 << 4 != 0;
        Self {
            is_intel,
            is_simple: is_intel
                && processor.family == 6
                && matches!(processor.model, 0x1c | 0x26 | 0x27 | 0x35 | 0x36),
            can_restrict: has(26) || amd & 1 << 14 != 0,
            can_restrict_once: capabilities & 1 << 1 != 0 || amd & 1 << 16 != 0,
            can_forget: has(26) || amd & 1 << 12 != 0,
            is_automatic: newer & 1 << 8 != 0,
            can_restrict_history: is_intel && has_history,
            clears_buffers: has(10),
            capabilities,
        }
    }

    fn says(&self, bit: u32) -> bool {
        self.capabilities & 1 << bit != 0
    }

    fn flaws(&self) -> u32 {
        const NO_MELTDOWN: u32 = 0;
        const NO_BUFFERS: u32 = 5;
        const NO_STALE_DATA: [u32; 3] = [13, 14, 15];
        const CLEARS_REGISTERS: u32 = 28;
        if self.is_simple {
            return 0;
        }
        let mut flaws = SPECTRE;
        if self.is_intel {
            if !self.says(NO_MELTDOWN) {
                flaws |= MELTDOWN;
            }
            if !self.says(NO_BUFFERS) {
                flaws |= BUFFERS;
            }
            if !NO_STALE_DATA.iter().all(|bit| self.says(*bit)) {
                flaws |= STALE_DATA;
            }
            if self.says(CLEARS_REGISTERS) {
                flaws |= REGISTERS;
            }
            if self.can_restrict_history {
                flaws |= HISTORY;
            }
        }
        flaws
    }
}

/// Decides what to do, on the first processor, before there are others or programs.
pub fn init() {
    let facts = Facts::read();
    let flaws = facts.flaws();
    FLAWS.store(flaws, Ordering::Relaxed);
    let wish = boot_config::value("mitigations");
    let is_off = wish == Some("off");
    let mut measures = Vec::new();

    let isolates = match boot_config::value("pti") {
        Some("on") => true,
        Some("off") => false,
        _ => flaws & MELTDOWN != 0 && !is_off,
    };
    if isolates {
        paging::isolate();
        measures.push("separate page tables");
    }
    if !is_off {
        CAN_FORGET.store(facts.can_forget, Ordering::Relaxed);
        if facts.is_automatic {
            IS_AUTOMATIC.store(true, Ordering::Relaxed);
            measures.push("restricted jumps");
        } else if facts.can_restrict && facts.can_restrict_once {
            let history = match facts.can_restrict_history {
                true => RESTRICT_HISTORY,
                false => 0,
            };
            CONTROL.store(RESTRICT_JUMPS | history, Ordering::Relaxed);
            measures.push("restricted jumps");
        } else if facts.can_restrict {
            distrusts_each_time.store(1, Ordering::Relaxed);
            measures.push("restricted jumps at each entry");
        }
        if facts.can_forget {
            measures.push("forgotten jumps between users");
        }
        if facts.clears_buffers && flaws & (BUFFERS | STALE_DATA | REGISTERS) != 0 {
            clears_buffers.store(1, Ordering::Relaxed);
            measures.push("cleared buffers");
        }
    }
    init_cpu();
    crate::println!(
        "Processor flaws: {}; measures: {}.",
        flaw_names(),
        if measures.is_empty() {
            String::from("only barriers")
        } else {
            measures.join(", ")
        }
    );
}

/// Every processor has to do this.
pub fn init_cpu() {
    if IS_AUTOMATIC.load(Ordering::Relaxed) {
        paging::write_msr(IA32_EFER, paging::read_msr(IA32_EFER) | EFER_AUTOMATIC);
    }
    let control = CONTROL.load(Ordering::Relaxed);
    if control != 0 {
        paging::write_msr(IA32_SPEC_CTRL, control);
    }
}

/// The flaws of this processor, for `/proc/cpuinfo`.
pub fn flaw_names() -> String {
    let flaws = FLAWS.load(Ordering::Relaxed);
    let names = NAMES.iter().enumerate();
    let found: Vec<&str> = names
        .filter(|(bit, _)| flaws & 1 << bit != 0)
        .map(|(_, name)| *name)
        .collect();
    found.join(" ")
}

/// The next program on this processor belongs to another user, or to another sandbox, than the
/// last one. What that one has taught the processor must not guide it.
pub fn separate_programs() {
    if CAN_FORGET.load(Ordering::Relaxed) {
        paging::write_msr(IA32_PRED_CMD, 1);
    }
    // SAFETY: it leaves the stack as it was, and changes only flags.
    unsafe { fill_return_buffer() };
}

/// Nothing after this happens, also not as a guess, before everything ahead of it is decided.
#[inline(always)]
pub fn barrier() {
    // SAFETY: this only makes the processor wait.
    unsafe { asm!("lfence", options(nostack, preserves_flags)) };
}

/// Makes an index that a program has given 0 if it is too large, also in a guess. The caller
/// checks it, too.
#[inline(always)]
pub fn limit(index: usize, len: usize) -> usize {
    let mask: usize;
    // SAFETY: only calculates.
    unsafe {
        asm!(
            "cmp {index}, {len}",
            "sbb {mask}, {mask}",
            index = in(reg) index,
            len = in(reg) len,
            mask = lateout(reg) mask,
            options(pure, nomem, nostack)
        );
    }
    index & mask
}

pub fn self_test() -> bool {
    separate_programs();
    limit(3, 4) == 3 && limit(4, 4) == 0 && limit(usize::MAX, 4) == 0 && limit(0, 0) == 0
}
