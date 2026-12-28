//! News that a piece of work is done.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use crate::{
    fs::special::new_id,
    sched::{self, Event},
    time,
};

const WAITS: u8 = 0;
const DONE: u8 = 1;
const FAILED: u8 = 2;

/// Becomes done once, and stays so.
pub struct Fence {
    id: usize,
    state: AtomicU8,
    /// When, in nanoseconds since the start
    time: AtomicU64,
}

impl Fence {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            id: new_id(),
            state: AtomicU8::new(WAITS),
            time: AtomicU64::new(0),
        })
    }

    /// Interrupts call this, too.
    pub fn finish(&self, is_right: bool) {
        self.time.store(time::uptime_nanos(), Ordering::Relaxed);
        let state = if is_right { DONE } else { FAILED };
        self.state.store(state, Ordering::Release);
        sched::notify(self.event());
    }

    pub fn is_done(&self) -> bool {
        self.state.load(Ordering::Acquire) != WAITS
    }

    pub fn has_failed(&self) -> bool {
        self.state.load(Ordering::Acquire) == FAILED
    }

    pub fn time(&self) -> u64 {
        self.time.load(Ordering::Relaxed)
    }

    pub fn event(&self) -> Event {
        Event::Special(self.id)
    }
}
