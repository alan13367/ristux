//! Locks, conditions, and semaphores, made of futexes.
//!
//! The kernel wakes threads that wait for a 32-bit number to change.

use core::{
    mem::{align_of, size_of},
    prelude::rust_2021::*,
    ptr,
    sync::atomic::{
        AtomicI32, AtomicU32,
        Ordering::{Acquire, Relaxed, Release, SeqCst},
    },
};

use super::{error_of, set_errno, thread};
use crate::*;

const NANOS: i64 = 1_000_000_000;

/// Waits until `value` is not `expected`, or somebody wakes this thread, or it is time.
/// Returns the reason if there was no wakeup.
pub unsafe fn wait(value: *const AtomicU32, expected: u32, deadline: Option<Deadline>) -> c_int {
    let left = match deadline {
        Some(deadline) => match deadline.left() {
            Some(left) => Some(left),
            None => return ETIMEDOUT,
        },
        None => None,
    };
    let time = left.as_ref().map_or(ptr::null(), ptr::from_ref);
    error_of(syscall!(
        SYS_futex,
        value,
        FUTEX_WAIT | FUTEX_PRIVATE_FLAG,
        expected,
        time
    ))
    .unwrap_or(0)
}

/// Wakes some of the threads that wait.
pub unsafe fn wake(value: *const AtomicU32, count: c_int) {
    syscall!(SYS_futex, value, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, count);
}

/// A time on a clock.
#[derive(Clone, Copy)]
pub struct Deadline {
    clock: clockid_t,
    time: timespec,
}

impl Deadline {
    /// The kernel only knows how long to wait.
    unsafe fn left(&self) -> Option<timespec> {
        let mut now = timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        syscall!(SYS_clock_gettime, self.clock, ptr::addr_of_mut!(now));
        let mut left = timespec {
            tv_sec: self.time.tv_sec.saturating_sub(now.tv_sec),
            tv_nsec: self.time.tv_nsec - now.tv_nsec,
        };
        if left.tv_nsec < 0 {
            left.tv_sec -= 1;
            left.tv_nsec += NANOS as c_long;
        }
        (left.tv_sec >= 0 && (left.tv_sec, left.tv_nsec) != (0, 0)).then_some(left)
    }

    /// The time that a program gave, if it is one.
    unsafe fn new(clock: clockid_t, time: *const timespec) -> Option<Self> {
        let time = *time;
        (0..NANOS)
            .contains(&time.tv_nsec.into())
            .then_some(Self { clock, time })
    }
}

/// A lock without an owner. Zero means that it is free.
pub struct Lock(AtomicU32);

const FREE: u32 = 0;
const LOCKED: u32 = 1;
/// Somebody may be waiting for it.
const WANTED: u32 = 2;
/// How often to look again before sleeping. Most locks are held only for a moment.
const SPINS: usize = 100;

impl Lock {
    pub const fn new() -> Self {
        Self(AtomicU32::new(FREE))
    }

    pub fn try_lock(&self) -> bool {
        self.0
            .compare_exchange(FREE, LOCKED, Acquire, Relaxed)
            .is_ok()
    }

    pub unsafe fn lock(&self) {
        self.lock_until(None);
    }

    /// Returns an error if it was too late.
    unsafe fn lock_until(&self, deadline: Option<Deadline>) -> c_int {
        if self.try_lock() {
            return 0;
        }
        for _ in 0..SPINS {
            if self.0.load(Relaxed) == FREE && self.try_lock() {
                return 0;
            }
            core::hint::spin_loop();
        }
        while self.0.swap(WANTED, Acquire) != FREE {
            if wait(&self.0, WANTED, deadline) == ETIMEDOUT {
                return ETIMEDOUT;
            }
        }
        0
    }

    pub unsafe fn unlock(&self) {
        if self.0.swap(FREE, Release) == WANTED {
            wake(&self.0, 1);
        }
    }

    pub unsafe fn with<T>(&self, work: impl FnOnce() -> T) -> T {
        self.lock();
        let result = work();
        self.unlock();
        result
    }
}

/// `pthread_mutex_t`
#[repr(C)]
struct Mutex {
    lock: Lock,
    kind: c_int,
    /// The thread that has it, unless it is a normal one.
    owner: AtomicI32,
    /// How often that thread locked it again.
    again: u32,
}

/// `pthread_cond_t`
#[repr(C)]
struct Condition {
    /// Changes with every signal.
    signals: AtomicU32,
    clock: clockid_t,
    waiting: AtomicU32,
}

/// `pthread_rwlock_t`
#[repr(C)]
struct ReadWriteLock {
    /// How many read, or `WRITING`.
    state: AtomicU32,
    waiting: AtomicU32,
    /// Changes when the lock becomes free.
    releases: AtomicU32,
}

const WRITING: u32 = u32::MAX;

/// `sem_t`
#[repr(C)]
struct Semaphore {
    value: AtomicU32,
    waiting: AtomicU32,
}

/// Makes sure that one type can be used as another.
macro_rules! assert_fits {
    ($($own:ty => $public:ty;)*) => {$(
        const _: () = assert!(
            size_of::<$own>() <= size_of::<$public>()
                && align_of::<$own>() <= align_of::<$public>()
        );
    )*};
}

assert_fits! {
    Mutex => pthread_mutex_t;
    Condition => pthread_cond_t;
    ReadWriteLock => pthread_rwlock_t;
    Semaphore => sem_t;
    c_int => pthread_mutexattr_t;
    clockid_t => pthread_condattr_t;
}

impl Mutex {
    /// Takes the lock with `take`, which returns an error if that is not possible.
    unsafe fn lock_with(&mut self, take: impl FnOnce(&Lock) -> c_int) -> c_int {
        if self.kind == PTHREAD_MUTEX_NORMAL {
            return take(&self.lock);
        }
        let own_id = (*thread::current()).id();
        if self.owner.load(Relaxed) == own_id {
            if self.kind == PTHREAD_MUTEX_ERRORCHECK {
                return EDEADLK;
            }
            let Some(again) = self.again.checked_add(1) else {
                return EAGAIN;
            };
            self.again = again;
            return 0;
        }
        let error = take(&self.lock);
        if error == 0 {
            self.owner.store(own_id, Relaxed);
        }
        error
    }

    unsafe fn unlock(&mut self) -> c_int {
        if self.kind != PTHREAD_MUTEX_NORMAL {
            if self.owner.load(Relaxed) != (*thread::current()).id() {
                return EPERM;
            }
            if self.again > 0 {
                self.again -= 1;
                return 0;
            }
            self.owner.store(0, Relaxed);
        }
        self.lock.unlock();
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_mutex_init(
    mutex: *mut pthread_mutex_t,
    attributes: *const pthread_mutexattr_t,
) -> c_int {
    let kind = if attributes.is_null() {
        PTHREAD_MUTEX_NORMAL
    } else {
        *attributes.cast::<c_int>()
    };
    mutex.cast::<Mutex>().write(Mutex {
        lock: Lock::new(),
        kind,
        owner: AtomicI32::new(0),
        again: 0,
    });
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_mutex_destroy(_mutex: *mut pthread_mutex_t) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_mutex_lock(mutex: *mut pthread_mutex_t) -> c_int {
    (*mutex.cast::<Mutex>()).lock_with(|lock| lock.lock_until(None))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_mutex_timedlock(
    mutex: *mut pthread_mutex_t,
    time: *const timespec,
) -> c_int {
    let Some(deadline) = Deadline::new(CLOCK_REALTIME, time) else {
        return EINVAL;
    };
    (*mutex.cast::<Mutex>()).lock_with(|lock| lock.lock_until(Some(deadline)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_mutex_trylock(mutex: *mut pthread_mutex_t) -> c_int {
    let error = (*mutex.cast::<Mutex>()).lock_with(|lock| if lock.try_lock() { 0 } else { EBUSY });
    if error == EDEADLK {
        EBUSY
    } else {
        error
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_mutex_unlock(mutex: *mut pthread_mutex_t) -> c_int {
    (*mutex.cast::<Mutex>()).unlock()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_mutexattr_init(attributes: *mut pthread_mutexattr_t) -> c_int {
    attributes.cast::<c_int>().write(PTHREAD_MUTEX_NORMAL);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_mutexattr_destroy(_: *mut pthread_mutexattr_t) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_mutexattr_settype(
    attributes: *mut pthread_mutexattr_t,
    kind: c_int,
) -> c_int {
    let is_known = [
        PTHREAD_MUTEX_NORMAL,
        PTHREAD_MUTEX_RECURSIVE,
        PTHREAD_MUTEX_ERRORCHECK,
    ]
    .contains(&kind);
    if !is_known {
        return EINVAL;
    }
    attributes.cast::<c_int>().write(kind);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_cond_init(
    condition: *mut pthread_cond_t,
    attributes: *const pthread_condattr_t,
) -> c_int {
    let clock = if attributes.is_null() {
        CLOCK_REALTIME
    } else {
        *attributes.cast::<clockid_t>()
    };
    condition.cast::<Condition>().write(Condition {
        signals: AtomicU32::new(0),
        clock,
        waiting: AtomicU32::new(0),
    });
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_cond_destroy(_condition: *mut pthread_cond_t) -> c_int {
    0
}

unsafe fn wait_for_condition(
    condition: *mut pthread_cond_t,
    mutex: *mut pthread_mutex_t,
    deadline: Option<Deadline>,
) -> c_int {
    let condition = &*condition.cast::<Condition>();
    let mutex = &mut *mutex.cast::<Mutex>();
    condition.waiting.fetch_add(1, SeqCst);
    let before = condition.signals.load(SeqCst);
    // A recursive mutex has to be given up completely.
    let again = core::mem::replace(&mut mutex.again, 0);
    let error = mutex.unlock();
    if error != 0 {
        mutex.again = again;
        condition.waiting.fetch_sub(1, SeqCst);
        return error;
    }
    let error = wait(&condition.signals, before, deadline);
    condition.waiting.fetch_sub(1, SeqCst);
    let lock_error = mutex.lock_with(|lock| lock.lock_until(None));
    mutex.again = again;
    match (error, lock_error) {
        (ETIMEDOUT, 0) => ETIMEDOUT,
        (_, lock_error) => lock_error,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_cond_wait(
    condition: *mut pthread_cond_t,
    mutex: *mut pthread_mutex_t,
) -> c_int {
    wait_for_condition(condition, mutex, None)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_cond_timedwait(
    condition: *mut pthread_cond_t,
    mutex: *mut pthread_mutex_t,
    time: *const timespec,
) -> c_int {
    let clock = (*condition.cast::<Condition>()).clock;
    match Deadline::new(clock, time) {
        Some(deadline) => wait_for_condition(condition, mutex, Some(deadline)),
        None => EINVAL,
    }
}

unsafe fn signal_condition(condition: *mut pthread_cond_t, count: c_int) -> c_int {
    let condition = &*condition.cast::<Condition>();
    condition.signals.fetch_add(1, SeqCst);
    if condition.waiting.load(SeqCst) > 0 {
        wake(&condition.signals, count);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_cond_signal(condition: *mut pthread_cond_t) -> c_int {
    signal_condition(condition, 1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_cond_broadcast(condition: *mut pthread_cond_t) -> c_int {
    signal_condition(condition, c_int::MAX)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_condattr_init(attributes: *mut pthread_condattr_t) -> c_int {
    attributes.cast::<clockid_t>().write(CLOCK_REALTIME);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_condattr_destroy(_: *mut pthread_condattr_t) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_condattr_setclock(
    attributes: *mut pthread_condattr_t,
    clock: clockid_t,
) -> c_int {
    if ![CLOCK_REALTIME, CLOCK_MONOTONIC].contains(&clock) {
        return EINVAL;
    }
    attributes.cast::<clockid_t>().write(clock);
    0
}

impl ReadWriteLock {
    fn try_read(&self) -> bool {
        self.state
            .try_update(Acquire, Relaxed, |state| {
                (state < WRITING - 1).then(|| state + 1)
            })
            .is_ok()
    }

    fn try_write(&self) -> bool {
        self.state
            .compare_exchange(0, WRITING, Acquire, Relaxed)
            .is_ok()
    }

    unsafe fn lock(&self, mut take: impl FnMut() -> bool) -> c_int {
        while !take() {
            self.waiting.fetch_add(1, SeqCst);
            let before = self.releases.load(SeqCst);
            if take() {
                self.waiting.fetch_sub(1, SeqCst);
                break;
            }
            wait(&self.releases, before, None);
            self.waiting.fetch_sub(1, SeqCst);
        }
        0
    }

    unsafe fn unlock(&self) {
        let is_free = if self.state.load(Relaxed) == WRITING {
            self.state.store(0, SeqCst);
            true
        } else {
            self.state.fetch_sub(1, SeqCst) == 1
        };
        if is_free && self.waiting.load(SeqCst) > 0 {
            self.releases.fetch_add(1, SeqCst);
            wake(&self.releases, c_int::MAX);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_rwlock_init(
    lock: *mut pthread_rwlock_t,
    _attributes: *const pthread_rwlockattr_t,
) -> c_int {
    lock.cast::<ReadWriteLock>().write(ReadWriteLock {
        state: AtomicU32::new(0),
        waiting: AtomicU32::new(0),
        releases: AtomicU32::new(0),
    });
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_rwlock_destroy(_lock: *mut pthread_rwlock_t) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_rwlock_rdlock(lock: *mut pthread_rwlock_t) -> c_int {
    let lock = &*lock.cast::<ReadWriteLock>();
    lock.lock(|| lock.try_read())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_rwlock_tryrdlock(lock: *mut pthread_rwlock_t) -> c_int {
    if (*lock.cast::<ReadWriteLock>()).try_read() {
        0
    } else {
        EBUSY
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_rwlock_wrlock(lock: *mut pthread_rwlock_t) -> c_int {
    let lock = &*lock.cast::<ReadWriteLock>();
    lock.lock(|| lock.try_write())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_rwlock_trywrlock(lock: *mut pthread_rwlock_t) -> c_int {
    if (*lock.cast::<ReadWriteLock>()).try_write() {
        0
    } else {
        EBUSY
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_rwlock_unlock(lock: *mut pthread_rwlock_t) -> c_int {
    (*lock.cast::<ReadWriteLock>()).unlock();
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_once(once: *mut pthread_once_t, work: extern "C" fn()) -> c_int {
    const NEW: u32 = 0;
    const RUNNING: u32 = 1;
    const DONE: u32 = 2;
    let state = &*once.cast::<AtomicU32>();
    loop {
        match state.compare_exchange(NEW, RUNNING, Acquire, Acquire) {
            Ok(_) => {
                work();
                state.store(DONE, Release);
                wake(state, c_int::MAX);
                return 0;
            }
            Err(DONE) => return 0,
            Err(_) => {
                wait(state, RUNNING, None);
            }
        }
    }
}

impl Semaphore {
    fn try_take(&self) -> bool {
        self.value
            .try_update(Acquire, Relaxed, |value| value.checked_sub(1))
            .is_ok()
    }

    unsafe fn take(&self, deadline: Option<Deadline>) -> c_int {
        while !self.try_take() {
            self.waiting.fetch_add(1, SeqCst);
            let error = wait(&self.value, 0, deadline);
            self.waiting.fetch_sub(1, SeqCst);
            if error == ETIMEDOUT || error == EINTR {
                set_errno(error);
                return -1;
            }
        }
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sem_init(semaphore: *mut sem_t, _shared: c_int, value: c_uint) -> c_int {
    if value > c_int::MAX as c_uint {
        return super::fail(EINVAL);
    }
    semaphore.cast::<Semaphore>().write(Semaphore {
        value: AtomicU32::new(value),
        waiting: AtomicU32::new(0),
    });
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sem_destroy(_semaphore: *mut sem_t) -> c_int {
    0
}

/// Signal handlers may call this.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sem_post(semaphore: *mut sem_t) -> c_int {
    let semaphore = &*semaphore.cast::<Semaphore>();
    let add = |value: u32| (value < c_int::MAX as u32).then(|| value + 1);
    if semaphore.value.try_update(SeqCst, Relaxed, add).is_err() {
        return super::fail(EOVERFLOW);
    }
    if semaphore.waiting.load(SeqCst) > 0 {
        wake(&semaphore.value, 1);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sem_wait(semaphore: *mut sem_t) -> c_int {
    (*semaphore.cast::<Semaphore>()).take(None)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sem_trywait(semaphore: *mut sem_t) -> c_int {
    if (*semaphore.cast::<Semaphore>()).try_take() {
        0
    } else {
        super::fail(EAGAIN)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sem_timedwait(semaphore: *mut sem_t, time: *const timespec) -> c_int {
    match Deadline::new(CLOCK_REALTIME, time) {
        Some(deadline) => (*semaphore.cast::<Semaphore>()).take(Some(deadline)),
        None => super::fail(EINVAL),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sem_getvalue(semaphore: *mut sem_t, value: *mut c_int) -> c_int {
    *value = (*semaphore.cast::<Semaphore>()).value.load(Relaxed) as c_int;
    0
}
