//! How many threads wanted to run lately, as an average.

use core::sync::atomic::{AtomicU64, Ordering};

use super::online;

/// How often to look, in nanoseconds.
const INTERVAL: u64 = 5_000_000_000;
/// Averages are fractions of this.
const ONE: u64 = 1 << 32;
/// How much of an average over 1, 5, and 15 minutes stays after one interval: the
/// exponential function of -5/60, -5/300, and -5/900.
const DECAY: [u64; 3] = [3_951_560_672, 4_223_977_731, 4_271_172_524];

static NEXT: AtomicU64 = AtomicU64::new(INTERVAL);
static AVERAGES: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Counts when it is time to, and returns when it is again. Only one CPU calls this, and
/// holds no lock.
pub(super) fn update(now: u64) -> u64 {
    let next_at = NEXT.load(Ordering::Relaxed);
    if now < next_at {
        return next_at;
    }
    NEXT.store(now + INTERVAL, Ordering::Relaxed);
    let threads = running();
    for (average, decay) in AVERAGES.iter().zip(DECAY) {
        let old = average.load(Ordering::Relaxed);
        average.store(next(old, threads, decay), Ordering::Relaxed);
    }
    now + INTERVAL
}

/// How many threads run or want to.
pub fn running() -> usize {
    online()
        .map(|cpu| cpu.queue.lock().waiting() + usize::from(!cpu.is_idle()))
        .sum()
}

fn next(old: u64, threads: usize, decay: u64) -> u64 {
    let sum = u128::from(old) * u128::from(decay)
        + threads as u128 * u128::from(ONE) * u128::from(ONE - decay);
    (sum / u128::from(ONE)) as u64
}

/// Averages over 1, 5, and 15 minutes, in hundredths of a thread.
pub fn loads() -> [u64; 3] {
    AVERAGES
        .each_ref()
        .map(|average| (average.load(Ordering::Relaxed) * 100 + ONE / 2) / ONE)
}
