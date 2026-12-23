//! Ristux futex PAL, using the Linux-compatible `futex` syscall through the
//! kernel syscall trampoline instead of libc.

use crate::ptr::null;
use crate::sync::atomic::{Atomic, Ordering::Relaxed};
use crate::time::Duration;

/// An atomic for use as a futex that is at least 32-bits but may be larger
pub type Futex = Atomic<Primitive>;
/// Must be the underlying type of Futex
pub type Primitive = u32;

/// An atomic for use as a futex that is at least 8-bits but may be larger.
pub type SmallFutex = Atomic<SmallPrimitive>;
/// Must be the underlying type of SmallFutex
pub type SmallPrimitive = u32;

const NR_FUTEX: usize = 202;
const FUTEX_WAIT: usize = 0;
const FUTEX_WAKE: usize = 1;
const FUTEX_PRIVATE_FLAG: usize = 0x80;
const ETIMEDOUT: isize = 110;
const SYSCALL_TRAMPOLINE_BASE: usize = 0x4000_0000;
const SYSCALL_TRAMPOLINE_STRIDE: usize = 0x20;

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[inline]
unsafe fn syscall4(nr: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    type Syscall4 = unsafe extern "C" fn(usize, usize, usize, usize, usize) -> isize;
    let f = unsafe {
        core::mem::transmute::<usize, Syscall4>(
            SYSCALL_TRAMPOLINE_BASE + SYSCALL_TRAMPOLINE_STRIDE * 4,
        )
    };
    unsafe { f(nr, a0, a1, a2, a3) }
}

fn timeout_timespec(timeout: Option<Duration>) -> Option<Timespec> {
    let duration = timeout?;
    if duration.as_secs() > i64::MAX as u64 {
        return None;
    }
    Some(Timespec { tv_sec: duration.as_secs() as i64, tv_nsec: duration.subsec_nanos() as i64 })
}

/// Waits for a `futex_wake` operation to wake us.
///
/// Returns directly if the futex doesn't hold the expected value.
///
/// Returns false on timeout, and true in all other cases.
pub fn futex_wait(futex: &Atomic<u32>, expected: u32, timeout: Option<Duration>) -> bool {
    if futex.load(Relaxed) != expected {
        return true;
    }
    let timespec = timeout_timespec(timeout);
    let timeout_ptr = timespec.as_ref().map_or(null(), |t| t as *const Timespec);
    let rc = unsafe {
        syscall4(
            NR_FUTEX,
            futex.as_ptr().expose_provenance(),
            FUTEX_WAIT | FUTEX_PRIVATE_FLAG,
            expected as usize,
            timeout_ptr.expose_provenance(),
        )
    };
    rc != -ETIMEDOUT
}

/// Wakes up one thread that's blocked on `futex_wait` on this futex.
///
/// Returns true if this actually woke up such a thread,
/// or false if no thread was waiting on this futex.
pub fn futex_wake(futex: &Atomic<u32>) -> bool {
    unsafe {
        syscall4(
            NR_FUTEX,
            futex.as_ptr().expose_provenance(),
            FUTEX_WAKE | FUTEX_PRIVATE_FLAG,
            1,
            0,
        ) > 0
    }
}

/// Wakes up all threads that are waiting on `futex_wait` on this futex.
pub fn futex_wake_all(futex: &Atomic<u32>) {
    unsafe {
        let _ = syscall4(
            NR_FUTEX,
            futex.as_ptr().expose_provenance(),
            FUTEX_WAKE | FUTEX_PRIVATE_FLAG,
            i32::MAX as usize,
            0,
        );
    }
}
