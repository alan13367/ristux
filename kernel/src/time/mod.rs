mod rtc;
pub mod shared;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};

use crate::{
    arch::x86_64::{interrupts, tsc},
    config,
    sched::{self, Event},
    sync::spinlock::SpinLock,
};

pub const NANOS: u64 = 1_000_000_000;

/// No computer that runs this can have an earlier time. With an empty battery, the clock of the
/// hardware says something from long ago.
const EARLIEST: u64 = 1_796_083_200;
/// While the clock is moved slowly, it is wrong by a nanosecond more or less in this time.
const SLOWLY: u64 = 2000;

/// What the clock of the hardware is ahead of UTC, in seconds. Other systems want it to have the
/// local time.
static HARDWARE_AHEAD: AtomicI64 = AtomicI64::new(0);
/// Whether somebody has said it. The kernel takes it for UTC before.
static IS_AHEAD_KNOWN: AtomicBool = AtomicBool::new(false);
/// Whether somebody compares the clock with a better one, and by how many microseconds it can be
/// wrong. The kernel only keeps this for those who ask.
static IS_COMPARED: AtomicBool = AtomicBool::new(false);
static ERRORS: [AtomicU64; 2] = [const { AtomicU64::new(16_000_000) }; 2];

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
    boot_unix_time: u64,
    /// Time since 1970 when the CPU clock was at 0.
    clock_start: u64,
    /// By how much this moves slowly, and since when on the CPU clock.
    correction: i64,
    corrected_since: u64,
}

impl Timekeeper {
    const fn empty() -> Self {
        Self {
            boot_unix_time: 0,
            clock_start: 0,
            correction: 0,
            corrected_since: 0,
        }
    }

    /// How much of the correction has been made at a time of the CPU clock.
    fn corrected(&self, clock: u64) -> i64 {
        let possible = clock.saturating_sub(self.corrected_since) / SLOWLY;
        let made = self.correction.unsigned_abs().min(possible) as i64;
        made * self.correction.signum()
    }

    fn now(&self, clock: u64) -> u64 {
        (self.clock_start + clock).saturating_add_signed(self.corrected(clock))
    }

    /// Makes what is done of the correction a part of the clock, and returns the rest.
    fn end_correction(&mut self, clock: u64) -> i64 {
        let made = self.corrected(clock);
        let rest = self.correction - made;
        self.clock_start = self.clock_start.saturating_add_signed(made);
        self.correction = 0;
        rest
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
    let is_date = (1..=12).contains(&rtc.month) && (1..=31).contains(&rtc.day);
    let known = if is_date { rtc.unix_seconds() } else { 0 };
    let boot_unix_time = known.max(EARLIEST);
    shared::init();
    let mut state = TIMEKEEPER.lock();
    *state = Timekeeper {
        boot_unix_time,
        clock_start: boot_unix_time * NANOS - clock_nanos(),
        ..Timekeeper::empty()
    };
    shared::publish(&state);
    drop(state);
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

/// Sets the wall clock, also the one that goes on while the computer is off. Returns false
/// for a time before the computer started in 1970.
pub fn set_wall_clock(nanos: u64) -> bool {
    let (old, new) = {
        let mut state = TIMEKEEPER.lock();
        let clock = clock_nanos();
        let Some(clock_start) = nanos.checked_sub(clock) else {
            return false;
        };
        state.end_correction(clock);
        let old = core::mem::replace(&mut state.clock_start, clock_start);
        shared::publish(&state);
        (old, clock_start)
    };
    save_to_hardware();
    CHANGES.fetch_add(1, Ordering::SeqCst);
    // What should happen at a time of day now happens earlier or later.
    let earlier = new as i64 - old as i64;
    crate::fs::timer::move_wall_timers(earlier);
    crate::process::move_wall_timers(earlier);
    sched::notify(Event::Clock);
    true
}

/// Moves the wall clock slowly, so that programs never see a jump, nor a time twice. This replaces
/// what is left of an earlier wish, which is returned.
pub fn correct_wall_clock(nanos: i64) -> i64 {
    let rest = {
        let mut state = TIMEKEEPER.lock();
        let clock = clock_nanos();
        let rest = state.end_correction(clock);
        state.correction = nanos;
        state.corrected_since = clock;
        shared::publish(&state);
        rest
    };
    if nanos < 0 {
        // The times that programs wait for come later now. They may not come too early.
        crate::fs::timer::move_wall_timers(nanos);
        crate::process::move_wall_timers(nanos);
    }
    rest
}

/// How much of the correction is left.
pub fn correction_left() -> i64 {
    let state = TIMEKEEPER.lock();
    state.correction - state.corrected(clock_nanos())
}

/// Gives the hardware the time. A system that is only tried leaves it alone.
pub fn save_to_hardware() {
    if !crate::storage::block::is_live() {
        let ahead = HARDWARE_AHEAD.load(Ordering::Relaxed);
        rtc::write(unix_time().saturating_add_signed(ahead));
    }
}

/// What the clock of the hardware is ahead of UTC, in seconds.
pub fn hardware_ahead() -> i64 {
    HARDWARE_AHEAD.load(Ordering::Relaxed)
}

/// Says that the hardware has a local time, which is ahead of UTC by some seconds.
pub fn keep_hardware_ahead(seconds: i64) {
    HARDWARE_AHEAD.store(seconds, Ordering::Relaxed);
    IS_AHEAD_KNOWN.store(true, Ordering::Relaxed);
}

/// The same. The first time, this corrects the clock, which has started with that time.
pub fn set_hardware_ahead(seconds: i64) {
    let was_known = IS_AHEAD_KNOWN.load(Ordering::Relaxed);
    keep_hardware_ahead(seconds);
    if !was_known && seconds != 0 && !is_compared() {
        let ahead = seconds * NANOS as i64;
        set_wall_clock(now_nanos().saturating_add_signed(-ahead));
    }
}

pub fn is_compared() -> bool {
    IS_COMPARED.load(Ordering::Relaxed)
}

pub fn set_compared(is_compared: bool) {
    IS_COMPARED.store(is_compared, Ordering::Relaxed);
    if is_compared {
        save_to_hardware();
    }
}

/// The largest and the usual error in microseconds, as somebody has told.
pub fn errors() -> &'static [AtomicU64; 2] {
    &ERRORS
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
    let state = TIMEKEEPER.lock();
    state.now(clock_nanos())
}

fn clock_nanos() -> u64 {
    tsc::nanos().unwrap_or_else(|| monotonic_ticks() * (NANOS / config::PIT_TARGET_HZ as u64))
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

    if unix_time() < EARLIEST {
        panic!("the time is before this system was made");
    }

    let mut keeper = Timekeeper {
        clock_start: 1000 * NANOS,
        correction: -(NANOS as i64),
        corrected_since: 5 * NANOS,
        ..Timekeeper::empty()
    };
    let at = |keeper: &Timekeeper, seconds: u64| keeper.now(seconds * NANOS);
    if at(&keeper, 5) != 1005 * NANOS
        || at(&keeper, 1005) != 2005 * NANOS - NANOS / 2
        || at(&keeper, 9005) != 10004 * NANOS
        || keeper.end_correction(1005 * NANOS) != -(NANOS as i64) / 2
        || at(&keeper, 1005) != 2005 * NANOS - NANOS / 2
    {
        panic!("the clock cannot be moved slowly");
    }

    let first = now_nanos();
    if now_nanos() < first || first / NANOS != unix_time() && first / NANOS + 1 != unix_time() {
        panic!("clock self-test failed");
    }

    crate::println!("Timekeeping self-test passed: monotonic timers, time().");
}
