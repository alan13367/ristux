//! Something inside of what threads share, for which the lock around that decides who may change it.
//! Like `RefCell`, it stops the kernel when somebody changes it while others look.

use core::{
    cell::UnsafeCell,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicUsize, Ordering},
};

const CHANGES: usize = usize::MAX;

pub struct CheckedCell<T> {
    /// How many look at it, or `CHANGES`.
    users: AtomicUsize,
    value: UnsafeCell<T>,
}

// SAFETY: `users` makes sure that nobody else has the value while somebody changes it.
unsafe impl<T: Send + Sync> Sync for CheckedCell<T> {}

impl<T> CheckedCell<T> {
    pub const fn new(value: T) -> Self {
        Self {
            users: AtomicUsize::new(0),
            value: UnsafeCell::new(value),
        }
    }

    pub fn borrow(&self) -> Ref<'_, T> {
        let add = |users| (users < CHANGES - 1).then_some(users + 1);
        let (old, new) = (Ordering::Acquire, Ordering::Relaxed);
        assert!(
            self.users.try_update(old, new, add).is_ok(),
            "looked at while somebody changes it"
        );
        Ref(self)
    }

    pub fn borrow_mut(&self) -> RefMut<'_, T> {
        let (old, new) = (Ordering::Acquire, Ordering::Relaxed);
        let result = self.users.compare_exchange(0, CHANGES, old, new);
        assert!(result.is_ok(), "changed while somebody uses it");
        RefMut(self)
    }
}

pub struct Ref<'a, T>(&'a CheckedCell<T>);

pub struct RefMut<'a, T>(&'a CheckedCell<T>);

impl<T> Deref for Ref<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: nobody changes it before this is dropped.
        unsafe { &*self.0.value.get() }
    }
}

impl<T> Deref for RefMut<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: nobody else has it.
        unsafe { &*self.0.value.get() }
    }
}

impl<T> DerefMut for RefMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: nobody else has it.
        unsafe { &mut *self.0.value.get() }
    }
}

impl<T> Drop for Ref<'_, T> {
    fn drop(&mut self) {
        self.0.users.fetch_sub(1, Ordering::Release);
    }
}

impl<T> Drop for RefMut<'_, T> {
    fn drop(&mut self) {
        self.0.users.store(0, Ordering::Release);
    }
}
