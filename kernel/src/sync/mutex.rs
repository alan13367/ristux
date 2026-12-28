//! A lock whose waiters sleep, for work that takes long or that itself sleeps.
//!
//! Spin locks turn interrupts off, and nobody may sleep with one. A thread that holds
//! a mutex can do both. Interrupts must not use a mutex.

use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    ptr,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::{
    arch::x86_64::tsc,
    sched::{self, Event},
};

/// The order in which a thread takes mutexes. It may only take one that comes after
/// all those it holds, so that no two threads wait for each other.
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub enum Rank {
    /// The files that a program watches, as with `epoll`.
    Watch,
    /// Sending files to other programs.
    Passing,
    /// Making room when memory is short.
    Shortage,
    FileSystem,
    /// A file or a directory that somebody changes while others use the rest of the file system.
    File,
    /// A pipe or a pseudoterminal.
    Stream,
    /// A volume that has to change something inside while programs only look at it.
    Volume,
    AddressSpace,
    /// Where the engines of the GPU find the memory of a program.
    Graphics,
    /// A view of another disk.
    MappedDisk,
    DiskCache,
    DiskDriver,
    /// What a sound card plays and records.
    Sound,
    /// The size of the picture on the screen.
    Screen,
    /// The two pipes of a USB disk, requests to a USB device, and commands to its controller.
    UsbDisk,
    UsbDevice,
    UsbCommand,
    /// Calls of the firmware.
    Firmware,
    Test,
}

impl Rank {
    pub const fn bit(self) -> u32 {
        1 << self as u8
    }
}

pub struct Mutex<T> {
    rank: Rank,
    is_locked: AtomicBool,
    waiting: AtomicUsize,
    value: UnsafeCell<T>,
}

// SAFETY: only the thread that has the lock uses the value.
unsafe impl<T: Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    pub const fn new(rank: Rank, value: T) -> Self {
        Self {
            rank,
            is_locked: AtomicBool::new(false),
            waiting: AtomicUsize::new(0),
            value: UnsafeCell::new(value),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        sched::assert_can_sleep();
        if let Some(thread) = sched::current() {
            thread.add_mutex(self.rank);
        }
        let take = || self.try_take();
        if !take() && !try_for_a_moment(take) {
            self.wait();
        }
        MutexGuard {
            mutex: self,
            _not_send: PhantomData,
        }
    }

    /// No lock is necessary if there is only one reference.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }

    fn try_take(&self) -> bool {
        !self.is_locked.swap(true, Ordering::SeqCst)
    }

    #[cold]
    fn wait(&self) {
        // Whoever gives the lock back sees this, or `try_take` sees the free lock.
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let take = || self.try_take().then_some(());
        while sched::wait_without_signals(&[self.event()], None, take).is_err() {
            // There is no memory to wait properly.
            sched::yield_now();
        }
        self.waiting.fetch_sub(1, Ordering::SeqCst);
    }

    fn event(&self) -> Event {
        Event::Mutex(ptr::from_ref(&self.is_locked) as usize)
    }
}

/// Tries for some microseconds to get a lock that another CPU has. Most are given back by then, and
/// going to sleep takes longer than that.
pub(super) fn try_for_a_moment(take: impl Fn() -> bool) -> bool {
    /// In parts of a second.
    const MOMENT: u64 = 200_000;
    if !sched::online_cpus().is_power_of_two() {
        let end = tsc::read() + tsc::hz().unwrap_or(0) / MOMENT;
        while tsc::read() < end {
            core::hint::spin_loop();
            if take() {
                return true;
            }
        }
    }
    false
}

pub struct MutexGuard<'a, T> {
    mutex: &'a Mutex<T>,
    /// The thread that takes a mutex also gives it back.
    _not_send: PhantomData<*const ()>,
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this thread has the lock.
        unsafe { &*self.mutex.value.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: this thread has the lock.
        unsafe { &mut *self.mutex.value.get() }
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        let event = self.mutex.event();
        if let Some(thread) = sched::current() {
            thread.remove_mutex(self.mutex.rank);
        }
        self.mutex.is_locked.store(false, Ordering::SeqCst);
        if self.mutex.waiting.load(Ordering::SeqCst) > 0 {
            sched::notify_one(event);
        }
    }
}

/// Threads change a value in steps, with a pause in the middle of each.
pub fn self_test() -> bool {
    const THREADS: usize = 4;
    const ROUNDS: usize = 50;
    static VALUE: Mutex<usize> = Mutex::new(Rank::Test, 0);
    static ENDED: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn count(_: usize) {
        for _ in 0..ROUNDS {
            let mut value = VALUE.lock();
            let old = *value;
            sched::yield_now();
            *value = old + 1;
            drop(value);
            sched::yield_now();
        }
        ENDED.fetch_add(1, Ordering::SeqCst);
    }

    sched::run_kernel_threads(count, THREADS, || ENDED.load(Ordering::SeqCst) == THREADS)
        && *VALUE.lock() == THREADS * ROUNDS
}
