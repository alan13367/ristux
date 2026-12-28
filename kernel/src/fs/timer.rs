//! Timers that programs read like files, as with `timerfd`.

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};

use super::{FsResult, PollReady, VfsError, special::new_id};
use crate::{
    sched::{self, Event},
    sync::spinlock::SpinLock,
    time::uptime_nanos,
};

const SIZE: usize = 8;

/// Timers that are running or were, for the thread that wakes their readers.
static TIMERS: SpinLock<Vec<Weak<Timer>>> = SpinLock::new(Vec::new());

pub struct Timer {
    pub id: usize,
    /// Whether its times are those of the wall clock.
    pub is_realtime: bool,
    state: SpinLock<State>,
}

#[derive(Clone, Copy, Default)]
struct State {
    /// The next time that nobody has read, in nanoseconds since the start of the
    /// computer. 0 if the timer is off.
    next: u64,
    /// 0 if it runs only once.
    interval: u64,
    /// Whether the readers know that `next` has passed.
    is_announced: bool,
    /// Whether it runs out at a time of the wall clock, and not after a while.
    is_at_wall_time: bool,
    /// Whether the readers want to hear when somebody sets the clock.
    minds_changes: bool,
    was_clock_set: bool,
}

impl State {
    /// How often it ran out since it was read.
    fn count(&self, now: u64) -> u64 {
        if self.next == 0 || now < self.next {
            return 0;
        }
        1 + (now - self.next)
            .checked_div(self.interval)
            .unwrap_or_default()
    }

    fn after(&self, count: u64, interval: u64) -> u64 {
        self.next.saturating_add(count.saturating_mul(interval))
    }
}

impl Timer {
    pub fn new(is_realtime: bool) -> FsResult<Arc<Self>> {
        let timer = Arc::new(Self {
            id: new_id(),
            is_realtime,
            state: SpinLock::new(State::default()),
        });
        let mut timers = TIMERS.lock();
        timers.try_reserve(1).map_err(|_| VfsError::OutOfMemory)?;
        timers.push(Arc::downgrade(&timer));
        drop(timers);
        Ok(timer)
    }

    /// Starts it, or turns it off if `next` is 0. Returns the time left and the
    /// interval from before. With `minds_changes`, `read` gives an error after the clock was set.
    pub fn set(
        &self,
        next: u64,
        interval: u64,
        is_at_wall_time: bool,
        minds_changes: bool,
    ) -> (u64, u64) {
        let old = self.get();
        *self.state.lock() = State {
            next,
            interval,
            is_announced: false,
            is_at_wall_time,
            minds_changes,
            was_clock_set: false,
        };
        sched::notify(Event::Special(self.id));
        sched::notify(Event::Alarm);
        old
    }

    /// The time left, and the interval.
    pub fn get(&self) -> (u64, u64) {
        let state = *self.state.lock();
        let now = uptime_nanos();
        if state.next == 0 {
            return (0, state.interval);
        }
        let left = match (state.count(now), state.interval) {
            (0, _) => state.next - now,
            (_, 0) => 0,
            (count, interval) => state.after(count, interval) - now,
        };
        (left, state.interval)
    }

    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        let output = output.get_mut(..SIZE).ok_or(VfsError::Invalid)?;
        let count = {
            let mut state = self.state.lock();
            if core::mem::take(&mut state.was_clock_set) {
                return Err(VfsError::ClockSet);
            }
            let count = state.count(uptime_nanos());
            if count == 0 {
                return Err(VfsError::WouldBlock);
            }
            state.next = match state.interval {
                0 => 0,
                interval => state.after(count, interval),
            };
            state.is_announced = false;
            count
        };
        sched::notify(Event::Alarm);
        output.copy_from_slice(&count.to_le_bytes());
        Ok(SIZE)
    }

    pub fn poll(&self) -> PollReady {
        let state = *self.state.lock();
        PollReady {
            read: state.was_clock_set || state.count(uptime_nanos()) > 0,
            ..PollReady::default()
        }
    }
}

/// Wakes the readers of timers that have run out. Returns when the next one does.
pub fn announce(now: u64) -> Option<u64> {
    let mut next = None;
    let mut timers = TIMERS.lock();
    timers.retain(|timer| timer.strong_count() > 0);
    for timer in timers.iter().filter_map(Weak::upgrade) {
        let mut state = timer.state.lock();
        if state.next == 0 || state.is_announced {
            continue;
        }
        if state.next <= now {
            state.is_announced = true;
            sched::notify(Event::Special(timer.id));
        } else {
            next = Some(next.map_or(state.next, |next: u64| next.min(state.next)));
        }
    }
    next
}

/// Moves the timers that run out at a time of the wall clock, which has been set. They are
/// this much earlier now, in nanoseconds.
pub fn move_wall_timers(earlier: i64) {
    for timer in TIMERS.lock().iter().filter_map(Weak::upgrade) {
        let mut state = timer.state.lock();
        if state.is_at_wall_time && state.next != 0 {
            state.next = state
                .next
                .saturating_add_signed(earlier.saturating_neg())
                .max(1);
            state.is_announced = false;
        }
        if state.minds_changes {
            state.was_clock_set = true;
            sched::notify(Event::Special(timer.id));
        }
    }
    sched::notify(Event::Alarm);
}
