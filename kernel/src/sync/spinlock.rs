use core::{
    cell::UnsafeCell,
    hint::spin_loop,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{arch::x86_64::instructions, sched};

/// Set when the kernel gives up. Only the CPU that reports it goes on.
static IS_PANICKING: AtomicBool = AtomicBool::new(false);
const PANIC_PATIENCE: usize = 1_000_000;

pub fn is_panicking() -> bool {
    IS_PANICKING.load(Ordering::SeqCst)
}

/// Allows the report of a panic to use the console, whoever holds its locks. Returns
/// false if somebody already reports one.
pub fn start_panic() -> bool {
    !IS_PANICKING.swap(true, Ordering::SeqCst)
}

pub struct SpinLock<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: only the one who has the lock reaches the value.
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// No lock is necessary if there is only one reference.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }

    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }

    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        let irq_enabled = instructions::interrupts_enabled();
        if irq_enabled {
            instructions::disable_interrupts();
        }

        while self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Only reading does not disturb the owner.
            let mut patience = 0;
            while self.locked.load(Ordering::Relaxed) {
                spin_loop();
                patience += 1;
                if patience > PANIC_PATIENCE && IS_PANICKING.load(Ordering::Relaxed) {
                    // The owner has stopped for good.
                    self.locked.store(false, Ordering::Relaxed);
                }
            }
        }
        sched::count_lock(true);

        SpinLockGuard {
            lock: self,
            restore_interrupts: irq_enabled,
        }
    }

    /// Takes the lock only if nobody holds it, not even the caller.
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        let irq_enabled = instructions::interrupts_enabled();
        if irq_enabled {
            instructions::disable_interrupts();
        }

        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            if irq_enabled {
                instructions::enable_interrupts();
            }
            return None;
        }
        sched::count_lock(true);

        Some(SpinLockGuard {
            lock: self,
            restore_interrupts: irq_enabled,
        })
    }
}

pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
    restore_interrupts: bool,
}

impl<T> Deref for SpinLockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: whoever has this guard has the lock.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: as above.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        sched::count_lock(false);
        if self.restore_interrupts {
            instructions::enable_interrupts();
        }
    }
}

pub fn self_test() {
    static LOCK: SpinLock<u64> = SpinLock::new(0);
    {
        let mut guard = LOCK.lock();
        *guard = 42;
    }
    {
        let guard = LOCK.lock();
        if *guard != 42 {
            panic!("spinlock self-test failed");
        }
        if LOCK.try_lock().is_some() {
            panic!("spinlock self-test took a held lock");
        }
    }
    if LOCK.try_lock().is_none() || LOCK.try_lock().is_none() {
        panic!("spinlock self-test could not take a free lock");
    }
    crate::println!("Interrupt-safe spinlock self-test passed.");
}
