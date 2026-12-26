//! The speed of the processor. Newer ones from Intel choose it themselves (HWP), between two limits, as
//! soon as somebody turns this on. Without it they stay at the speed that the firmware has set, which
//! is lower than what one or a few cores can reach. They protect themselves from heat in any case.

use core::{
    arch::x86_64::__cpuid,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::memory::paging::{read_msr, write_msr};

/// In EAX of leaf 6.
const HAS_OWN_CHOICE: u32 = 1 << 7;
const HAS_PREFERENCE: u32 = 1 << 10;

const IA32_PM_ENABLE: u32 = 0x770;
const IA32_HWP_CAPABILITIES: u32 = 0x771;
const IA32_HWP_REQUEST: u32 = 0x774;

/// Between speed (0) and saving power (255). With 0x80, a processor that waits for a disk every now
/// and then gets so slow that reading from the disk takes a quarter longer.
const PREFERENCE: u64 = 0x40;

static IS_ON: AtomicBool = AtomicBool::new(false);

/// On the first processor, before the others start.
pub fn init() {
    if !has_own_choice() {
        return;
    }
    IS_ON.store(true, Ordering::Relaxed);
    init_cpu();
    let (lowest, highest) = limits();
    crate::println!(
        "The processor chooses its speed, between {} and {}.",
        lowest,
        highest
    );
}

/// Every processor has to do this.
pub fn init_cpu() {
    if !IS_ON.load(Ordering::Relaxed) {
        return;
    }
    // This stays on until the next restart.
    write_msr(IA32_PM_ENABLE, 1);
    let (lowest, highest) = limits();
    let preference = match __cpuid(6).eax & HAS_PREFERENCE {
        0 => 0,
        _ => PREFERENCE << 24,
    };
    write_msr(IA32_HWP_REQUEST, preference | highest << 8 | lowest);
}

fn has_own_choice() -> bool {
    __cpuid(0).eax >= 6 && __cpuid(6).eax & HAS_OWN_CHOICE != 0
}

/// The lowest and the highest speed, in steps that only this processor knows.
fn limits() -> (u64, u64) {
    let limits = read_msr(IA32_HWP_CAPABILITIES);
    (limits >> 24 & 0xff, limits & 0xff)
}
