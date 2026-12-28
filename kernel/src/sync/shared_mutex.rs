//! A mutex that several threads can have at the same time, as long as none of them changes the
//! value. As with other mutexes, waiters sleep, and a thread takes it in the order of the ranks.

use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::mutex::{Rank, try_for_a_moment};
use crate::sched::{self, Event};

/// Somebody has it alone. Otherwise the state is the number of those who share it.
const ALONE: usize = 1 << 63;

pub struct SharedMutex<T> {
    rank: Rank,
    state: AtomicUsize,
    /// How many threads sleep until they can share it, and until they can have it alone.
    waiting_to_share: AtomicUsize,
    waiting_alone: AtomicUsize,
    value: UnsafeCell<T>,
}

// SAFETY: threads get the value one after the other, or only look at it at the same time.
unsafe impl<T: Send + Sync> Sync for SharedMutex<T> {}

impl<T> SharedMutex<T> {
    pub const fn new(rank: Rank, value: T) -> Self {
        Self {
            rank,
            state: AtomicUsize::new(0),
            waiting_to_share: AtomicUsize::new(0),
            waiting_alone: AtomicUsize::new(0),
            value: UnsafeCell::new(value),
        }
    }

    /// No lock is necessary if there is only one reference.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }

    pub fn lock(&self) -> AloneGuard<'_, T> {
        self.note();
        self.lock_next()
    }

    /// Takes one more of the same rank. Whoever has several of them takes them in the same order as
    /// everybody else.
    pub fn lock_next(&self) -> AloneGuard<'_, T> {
        sched::assert_can_sleep();
        let take = || self.try_take();
        if !take() && !try_for_a_moment(take) {
            sleep_until(&self.waiting_alone, take);
        }
        AloneGuard {
            mutex: self,
            _not_send: PhantomData,
        }
    }

    pub fn share(&self) -> SharedGuard<'_, T> {
        self.note();
        // Otherwise those who want it alone could wait forever. But who has slept once does not
        // let others go first any more.
        let is_wanted = || self.waiting_alone.load(Ordering::SeqCst) > 0;
        let take = || !is_wanted() && self.try_share();
        if !take() && !try_for_a_moment(take) {
            sleep_until(&self.waiting_to_share, || self.try_share());
        }
        SharedGuard {
            mutex: self,
            _not_send: PhantomData,
        }
    }

    fn note(&self) {
        sched::assert_can_sleep();
        if let Some(thread) = sched::current() {
            thread.add_mutex(self.rank);
        }
    }

    fn try_take(&self) -> bool {
        let (old, new) = (Ordering::SeqCst, Ordering::Relaxed);
        self.state.compare_exchange(0, ALONE, old, new).is_ok()
    }

    fn try_share(&self) -> bool {
        let add = |state| (state < ALONE).then_some(state + 1);
        let (old, new) = (Ordering::SeqCst, Ordering::Relaxed);
        self.state.try_update(old, new, add).is_ok()
    }

    /// Called after giving it back, so that whoever then goes to sleep sees that it is free.
    fn wake(&self) {
        if let Some(thread) = sched::current() {
            thread.remove_mutex(self.rank);
        }
        if self.waiting_to_share.load(Ordering::SeqCst) > 0 {
            sched::notify(event(&self.waiting_to_share));
        }
        if self.waiting_alone.load(Ordering::SeqCst) > 0 {
            sched::notify_one(event(&self.waiting_alone));
        }
    }
}

fn event(waiting: &AtomicUsize) -> Event {
    Event::Mutex(ptr::from_ref(waiting) as usize)
}

#[cold]
fn sleep_until(waiting: &AtomicUsize, take: impl Fn() -> bool) {
    waiting.fetch_add(1, Ordering::SeqCst);
    let take = || take().then_some(());
    while sched::wait_without_signals(&[event(waiting)], None, take).is_err() {
        // There is no memory to wait properly.
        sched::yield_now();
    }
    waiting.fetch_sub(1, Ordering::SeqCst);
}

pub struct AloneGuard<'a, T> {
    mutex: &'a SharedMutex<T>,
    /// The thread that takes a mutex also gives it back.
    _not_send: PhantomData<*const ()>,
}

pub struct SharedGuard<'a, T> {
    mutex: &'a SharedMutex<T>,
    _not_send: PhantomData<*const ()>,
}

impl<T> Deref for AloneGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: only this thread has it.
        unsafe { &*self.mutex.value.get() }
    }
}

impl<T> DerefMut for AloneGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: only this thread has it.
        unsafe { &mut *self.mutex.value.get() }
    }
}

impl<T> Deref for SharedGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: nobody has it alone.
        unsafe { &*self.mutex.value.get() }
    }
}

impl<T> Drop for AloneGuard<'_, T> {
    fn drop(&mut self) {
        self.mutex.state.store(0, Ordering::SeqCst);
        self.mutex.wake();
    }
}

impl<T> Drop for SharedGuard<'_, T> {
    fn drop(&mut self) {
        self.mutex.state.fetch_sub(1, Ordering::SeqCst);
        self.mutex.wake();
    }
}

/// Some threads change two numbers, others look whether these are the same. All who look must meet
/// at least once.
pub fn self_test() -> bool {
    const THREADS: usize = 4;
    const ROUNDS: usize = 100;
    static PAIR: SharedMutex<(usize, usize)> = SharedMutex::new(Rank::Test, (0, 0));
    /// How many have shared it at the same time.
    static MOST: AtomicUsize = AtomicUsize::new(0);
    static WRONG: AtomicUsize = AtomicUsize::new(0);
    static ENDED: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn work(number: usize) {
        // All that share it have it at the same time once, before anybody wants it alone.
        if number.is_multiple_of(2) {
            while MOST.load(Ordering::SeqCst) < THREADS / 2 {
                sched::yield_now();
            }
        } else {
            let _pair = PAIR.share();
            MOST.fetch_add(1, Ordering::SeqCst);
            while MOST.load(Ordering::SeqCst) < THREADS / 2 {
                sched::yield_now();
            }
        }
        for _ in 0..ROUNDS {
            if number.is_multiple_of(2) {
                let mut pair = PAIR.lock();
                pair.0 += 1;
                sched::yield_now();
                pair.1 += 1;
            } else {
                let pair = PAIR.share();
                let first = pair.0;
                sched::yield_now();
                if first != pair.1 {
                    WRONG.fetch_add(1, Ordering::SeqCst);
                }
            }
            sched::yield_now();
        }
        ENDED.fetch_add(1, Ordering::SeqCst);
    }

    let has_ended =
        sched::run_kernel_threads(work, THREADS, || ENDED.load(Ordering::SeqCst) == THREADS);
    let both = THREADS / 2 * ROUNDS;
    let wrong = WRONG.load(Ordering::SeqCst);
    let is_right = has_ended && wrong == 0 && *PAIR.share() == (both, both);
    if !is_right {
        crate::println!(
            "Shared mutex: ended {}, {} half changes seen.",
            has_ended,
            wrong
        );
    }
    is_right
}
