//! The CPU time stamp counter as the system clock.

use core::sync::atomic::{AtomicU64, Ordering};

use super::port;
use crate::{acpi, time::NANOS};

const PM_TIMER_HZ: u64 = 3_579_545;
const PIT_HZ: u64 = 1_193_182;
/// How long to compare against another clock when the CPU does not report its
/// frequency.
const CALIBRATION_MS: u64 = 20;
/// Bounds every wait on a clock that may not be running.
const MAX_POLLS: usize = 5_000_000;

static HZ: AtomicU64 = AtomicU64::new(0);
static START: AtomicU64 = AtomicU64::new(0);
/// Nanoseconds for each tick, times 2 to the power of `SHIFT`. 0 if that is not possible.
static FACTOR: AtomicU64 = AtomicU64::new(0);
pub const SHIFT: u32 = 60;

pub fn read() -> u64 {
    // SAFETY: every CPU with 64 bits has it.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Finds the counter frequency and starts the clock.
pub fn init() -> bool {
    let (hz, source) = if let Some(hz) = reported_hz() {
        (hz, "CPU")
    } else if let Some(hz) = measure_with_pm_timer() {
        (hz, "ACPI timer")
    } else if let Some(hz) = measure_with_pit() {
        (hz, "PIT")
    } else {
        crate::println!("TSC frequency unknown.");
        return false;
    };
    let factor = (u128::from(NANOS) << SHIFT) / u128::from(hz);
    FACTOR.store(u64::try_from(factor).unwrap_or(0), Ordering::Relaxed);
    START.store(read(), Ordering::Relaxed);
    HZ.store(hz, Ordering::Release);
    crate::println!("TSC clock: {} kHz, from the {}.", hz / 1000, source);
    true
}

/// Time since `init` in units of `1 / rate` seconds, if the clock runs.
pub fn elapsed(rate: u64) -> Option<u64> {
    let hz = HZ.load(Ordering::Acquire);
    if hz == 0 {
        return None;
    }
    let ticks = read().saturating_sub(START.load(Ordering::Relaxed));
    Some((u128::from(ticks) * u128::from(rate) / u128::from(hz)) as u64)
}

/// Nanoseconds since `init`. Programs calculate the same with the code in `time/shared.rs`.
pub fn nanos() -> Option<u64> {
    match FACTOR.load(Ordering::Relaxed) {
        0 => elapsed(NANOS),
        factor => {
            let ticks = read().saturating_sub(START.load(Ordering::Relaxed));
            Some((u128::from(ticks) * u128::from(factor) >> SHIFT) as u64)
        }
    }
}

/// The tick at which the clock has started, and the factor for `SHIFT`.
pub fn scale() -> (u64, u64) {
    (
        START.load(Ordering::Relaxed),
        FACTOR.load(Ordering::Relaxed),
    )
}

/// How fast it counts, if that is known.
pub fn hz() -> Option<u64> {
    Some(HZ.load(Ordering::Acquire)).filter(|hz| *hz != 0)
}

/// Waits without interrupts. Falls back to a rough loop before `init`.
pub fn delay_us(us: u64) {
    let hz = match HZ.load(Ordering::Acquire) {
        0 => 1_000_000_000,
        hz => hz,
    };
    let ticks = hz / 1000 * us / 1000;
    let start = read();
    while read().wrapping_sub(start) < ticks {
        core::hint::spin_loop();
    }
}

fn reported_hz() -> Option<u64> {
    if core::arch::x86_64::__cpuid(0).eax < 0x15 {
        return None;
    }
    let ratio = core::arch::x86_64::__cpuid(0x15);
    if ratio.eax == 0 || ratio.ebx == 0 || ratio.ecx == 0 {
        return None;
    }
    Some(u64::from(ratio.ecx) * u64::from(ratio.ebx) / u64::from(ratio.eax))
}

fn measure_with_pm_timer() -> Option<u64> {
    let fadt = acpi::table(b"FACP")?;
    let io_port = u16::try_from(acpi::read_u32(fadt, 76)?).ok()?;
    if io_port == 0 || *fadt.get(91)? != 4 {
        return None;
    }
    // The counter has at least 24 bits.
    // SAFETY: the firmware says that the timer is there, and reading changes nothing.
    let now = || u64::from(unsafe { port::inl(io_port) } & 0x00ff_ffff);
    let wanted = PM_TIMER_HZ * CALIBRATION_MS / 1000;
    let (first, start) = (now(), read());
    for _ in 0..MAX_POLLS {
        let passed = now().wrapping_sub(first) & 0x00ff_ffff;
        if passed >= wanted {
            return Some((read() - start) * PM_TIMER_HZ / passed);
        }
    }
    None
}

fn measure_with_pit() -> Option<u64> {
    let count = PIT_HZ * CALIBRATION_MS / 1000;
    // SAFETY: nobody else uses this channel of the timer.
    unsafe {
        // Channel 2, one shot, speaker off.
        port::outb(0x61, (port::inb(0x61) & !0x02) | 0x01);
        port::outb(0x43, 0xb0);
        port::outb(0x42, count as u8);
        port::outb(0x42, (count >> 8) as u8);
        let start = read();
        for _ in 0..MAX_POLLS {
            if port::inb(0x61) & 0x20 != 0 {
                let ticks = read() - start;
                // A stopped PIT can report completion at once.
                return (ticks > 1_000_000).then(|| ticks * PIT_HZ / count);
            }
        }
    }
    None
}
