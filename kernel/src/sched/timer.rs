//! Wakes threads at a certain time.

use alloc::{sync::Arc, vec::Vec};

use super::{Thread, wake};
use crate::sync::spinlock::SpinLock;

struct Timer {
    deadline: u64,
    thread: Arc<Thread>,
}

/// The next one is at the end. A thread has one at most, so `reserve` is enough.
static TIMERS: SpinLock<Vec<Timer>> = SpinLock::new(Vec::new());

/// Makes room for as many timers as there are threads.
pub(super) fn reserve(threads: usize) -> bool {
    let mut timers = TIMERS.lock();
    let missing = threads.saturating_sub(timers.len());
    timers.try_reserve(missing).is_ok()
}

/// Removes the timer when it is dropped.
pub(super) struct Started<'a> {
    thread: &'a Arc<Thread>,
}

pub(super) fn start(thread: &Arc<Thread>, deadline: u64) -> Started<'_> {
    let mut timers = TIMERS.lock();
    let index = timers.partition_point(|timer| timer.deadline > deadline);
    timers.insert(
        index,
        Timer {
            deadline,
            thread: Arc::clone(thread),
        },
    );
    Started { thread }
}

impl Drop for Started<'_> {
    fn drop(&mut self) {
        let mut timers = TIMERS.lock();
        let index = timers
            .iter()
            .position(|timer| Arc::ptr_eq(&timer.thread, self.thread));
        let removed = index.map(|index| timers.remove(index));
        drop(timers);
        drop(removed);
    }
}

/// Called by the timer interrupt. Those that are woken remove their timers.
pub(super) fn wake_expired(now: u64) {
    for timer in TIMERS.lock().iter().rev() {
        if timer.deadline > now {
            break;
        }
        wake(&timer.thread);
    }
}
