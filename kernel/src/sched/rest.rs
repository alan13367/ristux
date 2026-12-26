//! What a processor does that has no thread to run. With `hlt` it wakes up quickly, but for the
//! others it counts as busy: they are only allowed their highest speed while it sleeps deeply. That
//! takes longer to end (0.2 ms on an Intel N150), so it is only worth it for a long time.

use core::{
    arch::{
        asm,
        x86_64::{__cpuid, __cpuid_count},
    },
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use super::{Cpu, set_timer};
use crate::{arch::x86_64::instructions, boot_config, time::uptime_nanos};

/// For this long, a deep sleep pays off, in nanoseconds. Linux says the same about this state.
const WORTH_IT: u64 = 600_000;
/// Longer times count as this one, so that a processor soon notices that it gets more to do.
const LONGEST: u64 = 2_000_000;
/// When a processor sleeps lightly, but has nothing to do for longer, it thinks again after this.
const THINK_AGAIN: u64 = 1_000_000;

/// What `mwait` calls the state that others call C6, in which a core has no power.
const DEEP: u32 = 0x20;

static CAN_SLEEP: AtomicBool = AtomicBool::new(false);

/// What a processor knows about its breaks.
pub struct Rest {
    /// How long they usually are.
    usual: AtomicU64,
    /// Whether it sleeps deeply now.
    pub is_deep: AtomicBool,
}

impl Rest {
    pub const fn new() -> Self {
        Self {
            usual: AtomicU64::new(0),
            is_deep: AtomicBool::new(false),
        }
    }
}

/// Finds out whether there is a deep sleep that ends with an interrupt, and in which the clock and
/// the timer go on. The boot option `idle=halt` turns it off, as on Linux.
pub fn init() {
    const INTEL: u32 = u32::from_le_bytes(*b"Genu");
    let first = __cpuid(0);
    if first.ebx != INTEL || first.eax < 6 || boot_config::value("idle") == Some("halt") {
        return;
    }
    let has_monitor = __cpuid(1).ecx & 1 << 3 != 0;
    let has_own_timer = __cpuid(6).eax & 1 << 2 != 0;
    let has_clock =
        __cpuid(0x8000_0000).eax >= 0x8000_0007 && __cpuid(0x8000_0007).edx & 1 << 8 != 0;
    let states = __cpuid_count(5, 0);
    let ends_with_interrupt = states.ecx & 0b11 == 0b11;
    // Four bits for each state, beginning with the one of a processor that works.
    let has_state = states.edx >> ((DEEP >> 4) + 1) * 4 & 0xf != 0;
    if has_monitor && has_own_timer && has_clock && ends_with_interrupt && has_state {
        CAN_SLEEP.store(true, Ordering::Relaxed);
        crate::println!("Processors without work sleep deeply.");
    }
}

/// Waits for an interrupt. They are off, and nothing is ready to run.
pub(super) fn wait(cpu: &Cpu) {
    if !CAN_SLEEP.load(Ordering::Relaxed) {
        instructions::halt_until_interrupt();
        return;
    }
    let rest = &cpu.rest;
    let start = uptime_nanos();
    let is_long = cpu.timer.load(Ordering::Relaxed).saturating_sub(start) >= WORTH_IT;
    let usual = rest.usual.load(Ordering::Relaxed);
    if is_long && usual >= WORTH_IT {
        rest.is_deep.store(true, Ordering::Relaxed);
        sleep_deeply(&rest.is_deep);
        rest.is_deep.store(false, Ordering::Relaxed);
    } else {
        if is_long {
            set_timer(start + THINK_AGAIN);
        }
        instructions::halt_until_interrupt();
    }
    let length = (uptime_nanos() - start).min(LONGEST);
    let usual = (usual * 3 + length) / 4;
    rest.usual.store(usual, Ordering::Relaxed);
}

/// Returns after an interrupt, also after one that has come already.
fn sleep_deeply(watched: &AtomicBool) {
    // SAFETY: `init` has checked that these exist. They change no memory, and with 1 in ECX, an
    // interrupt ends the sleep although they are off. It comes between `sti` and `cli`.
    unsafe {
        asm!(
            "monitor",
            "mov eax, {state}",
            "mov ecx, 1",
            "mwait",
            "sti",
            "nop",
            "cli",
            state = const DEEP,
            inout("rax") watched.as_ptr() => _,
            inout("ecx") 0 => _,
            in("edx") 0,
            options(nostack)
        );
    }
}
