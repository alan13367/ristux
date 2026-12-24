mod rtc;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::{
    arch::x86_64::{interrupts, tsc},
    config,
    sched::{self, Event},
    sync::spinlock::SpinLock,
};

pub use rtc::RtcTime;

pub const NANOS: u64 = 1_000_000_000;

static CHANGES: AtomicUsize = AtomicUsize::new(0);
static TIMEKEEPER: SpinLock<Timekeeper> = SpinLock::new(Timekeeper::empty());

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimeStats {
    pub boot_unix_time: u64,
    pub uptime_millis: u64,
}

pub struct TimerQueue {
    timers: Vec<SleepTimer>,
}

struct SleepTimer {
    wake_tick: u64,
    fired: bool,
}

#[derive(Clone, Copy)]
struct Timekeeper {
    boot_rtc: RtcTime,
    boot_unix_time: u64,
    /// Time since 1970 when the CPU clock was at 0.
    clock_start: u64,
}

impl Timekeeper {
    const fn empty() -> Self {
        Self {
            boot_rtc: RtcTime::zero(),
            boot_unix_time: 0,
            clock_start: 0,
        }
    }
}

impl TimerQueue {
    pub fn new() -> Self {
        Self { timers: Vec::new() }
    }

    pub fn sleep_until(&mut self, wake_tick: u64) {
        self.timers.push(SleepTimer {
            wake_tick,
            fired: false,
        });
    }

    pub fn sleep_for_millis(&mut self, now_tick: u64, millis: u64) {
        let ticks = millis.saturating_mul(config::PIT_TARGET_HZ as u64) / 1000;
        self.sleep_until(now_tick.saturating_add(ticks.max(1)));
    }

    pub fn poll(&mut self, now: u64) -> usize {
        let mut fired = 0;
        for timer in &mut self.timers {
            if !timer.fired && now >= timer.wake_tick {
                timer.fired = true;
                fired += 1;
            }
        }
        fired
    }
}

pub fn init() {
    let rtc = rtc::read();
    let boot_unix_time = rtc.unix_seconds();
    *TIMEKEEPER.lock() = Timekeeper {
        boot_rtc: rtc,
        boot_unix_time,
        clock_start: boot_unix_time * NANOS - clock_nanos(),
    };
    crate::println!(
        "RTC wall clock: {:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        rtc.year,
        rtc.month,
        rtc.day,
        rtc.hour,
        rtc.minute,
        rtc.second
    );
    self_test();
}

pub fn wall_clock() -> RtcTime {
    TIMEKEEPER.lock().boot_rtc
}

/// Sets the wall clock, also the one that goes on while the computer is off. Returns false
/// for a time before the computer started in 1970.
pub fn set_wall_clock(nanos: u64) -> bool {
    let (old, new) = {
        let mut state = TIMEKEEPER.lock();
        let Some(clock_start) = nanos.checked_sub(clock_nanos()) else {
            return false;
        };
        (
            core::mem::replace(&mut state.clock_start, clock_start),
            clock_start,
        )
    };
    rtc::write(nanos / NANOS);
    CHANGES.fetch_add(1, Ordering::SeqCst);
    // What should happen at a time of day now happens earlier or later.
    let earlier = new as i64 - old as i64;
    crate::fs::timer::move_wall_timers(earlier);
    crate::process::move_wall_timers(earlier);
    sched::notify(Event::Clock);
    true
}

/// Grows each time when the wall clock is set.
pub fn wall_clock_changes() -> usize {
    CHANGES.load(Ordering::SeqCst)
}

pub fn unix_time() -> u64 {
    now_nanos() / NANOS
}

pub fn monotonic_ticks() -> u64 {
    interrupts::timer_ticks()
}

pub fn uptime_millis() -> u64 {
    uptime_nanos() / 1_000_000
}

/// Nanoseconds since the start, which setting the clock does not change.
pub fn uptime_nanos() -> u64 {
    clock_nanos()
}

/// Nanoseconds since 1970.
pub fn now_nanos() -> u64 {
    TIMEKEEPER.lock().clock_start + clock_nanos()
}

fn clock_nanos() -> u64 {
    tsc::elapsed(NANOS)
        .unwrap_or_else(|| monotonic_ticks() * (NANOS / config::PIT_TARGET_HZ as u64))
}

pub fn stats() -> TimeStats {
    let state = *TIMEKEEPER.lock();
    TimeStats {
        boot_unix_time: state.boot_unix_time,
        uptime_millis: uptime_millis(),
    }
}

fn self_test() {
    let now = monotonic_ticks();
    let mut queue = TimerQueue::new();
    queue.sleep_for_millis(now, 20);
    if queue.poll(now) != 0 {
        panic!("timer queue fired too early");
    }
    if queue.poll(now + 2) != 1 {
        panic!("timer queue did not fire");
    }

    let wall = wall_clock();
    if wall.year < 2020 || wall.month == 0 || wall.day == 0 {
        panic!("RTC wall-clock self-test failed");
    }
    if unix_time() < 1_577_836_800 {
        panic!("time() syscall source is before 2020");
    }

    let first = now_nanos();
    if now_nanos() < first || first / NANOS != unix_time() && first / NANOS + 1 != unix_time() {
        panic!("clock self-test failed");
    }

    crate::println!("Timekeeping self-test passed: monotonic timers, time().");
}
