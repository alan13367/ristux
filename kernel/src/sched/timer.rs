//! Wakes threads at a certain time.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::Ordering;

use super::{Thread, wake};
use crate::sync::spinlock::SpinLock;

struct Timer {
    deadline: u64,
    thread: Arc<Thread>,
    /// The CPU whose timer is set for it.
    cpu: usize,
    is_over: bool,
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
    thread.is_late.store(false, Ordering::Relaxed);
    // The lock also keeps the thread on this CPU.
    let mut timers = TIMERS.lock();
    let index = timers.partition_point(|timer| timer.deadline > deadline);
    timers.insert(
        index,
        Timer {
            deadline,
            thread: Arc::clone(thread),
            cpu: super::current_cpu(),
            is_over: false,
        },
    );
    super::set_timer(deadline);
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
    for timer in TIMERS.lock().iter_mut().rev() {
        if timer.deadline > now {
            break;
        }
        if !timer.is_over {
            timer.is_over = true;
            // The clock of the CPU where the thread goes on could be a little behind.
            timer.thread.is_late.store(true, Ordering::SeqCst);
            wake(&timer.thread);
        }
    }
}

/// When this CPU has to call `wake_expired` again.
pub(super) fn next(cpu: usize) -> Option<u64> {
    let timers = TIMERS.lock();
    let mut own = timers.iter().rev().filter(|timer| timer.cpu == cpu);
    own.find(|timer| !timer.is_over).map(|timer| timer.deadline)
}
