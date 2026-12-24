//! Signals.

use core::{prelude::rust_2021::*, ptr};

use super::{error_of, fail, finish, thread};
use crate::*;

/// The size of a set of signals in the kernel. The type of C has space for more.
const SET_SIZE: usize = 8;

/// `sigaction` as the kernel wants it.
#[repr(C)]
struct KernelAction {
    handler: usize,
    flags: usize,
    restorer: usize,
    mask: u64,
}

unsafe fn first_word(set: *const sigset_t) -> u64 {
    set.cast::<u64>().read()
}

unsafe fn set_to(set: *mut sigset_t, signals: u64) {
    ptr::write_bytes(set, 0, 1);
    set.cast::<u64>().write(signals);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigaction(
    signal: c_int,
    new: *const sigaction,
    old: *mut sigaction,
) -> c_int {
    let action = new.as_ref().map(|new| KernelAction {
        handler: new.sa_sigaction,
        flags: new.sa_flags as c_uint as usize,
        // Without this, the kernel uses its own code, which does all that is needed.
        restorer: 0,
        mask: first_word(&new.sa_mask),
    });
    let mut previous = KernelAction {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    let new = action.as_ref().map_or(ptr::null(), ptr::from_ref);
    let result = finish(syscall!(
        SYS_rt_sigaction,
        signal,
        new,
        ptr::addr_of_mut!(previous),
        SET_SIZE
    ));
    if let (0, Some(old)) = (result, old.as_mut()) {
        old.sa_sigaction = previous.handler;
        old.sa_flags = previous.flags as c_int;
        old.sa_restorer = None;
        set_to(&mut old.sa_mask, previous.mask);
    }
    result as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn signal(number: c_int, handler: sighandler_t) -> sighandler_t {
    let mut action: sigaction = core::mem::zeroed();
    action.sa_sigaction = handler;
    action.sa_flags = SA_RESTART;
    let mut old: sigaction = core::mem::zeroed();
    match sigaction(number, &action, &mut old) {
        0 => old.sa_sigaction,
        _ => SIG_ERR,
    }
}

/// Unlike other functions, this one returns the error itself.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pthread_sigmask(
    how: c_int,
    new: *const sigset_t,
    old: *mut sigset_t,
) -> c_int {
    let mut previous = 0u64;
    let previous_ptr = ptr::addr_of_mut!(previous);
    let result = syscall!(SYS_rt_sigprocmask, how, new, previous_ptr, SET_SIZE);
    if let Some(error) = error_of(result) {
        return error;
    }
    if !old.is_null() {
        set_to(old, previous);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigprocmask(
    how: c_int,
    new: *const sigset_t,
    old: *mut sigset_t,
) -> c_int {
    match pthread_sigmask(how, new, old) {
        0 => 0,
        error => fail(error),
    }
}

/// Keeps all signals away from this thread until it is dropped.
pub struct AllBlocked(u64);

impl AllBlocked {
    pub unsafe fn new() -> Self {
        let all = u64::MAX;
        let mut old = 0u64;
        syscall!(
            SYS_rt_sigprocmask,
            SIG_SETMASK,
            ptr::addr_of!(all),
            ptr::addr_of_mut!(old),
            SET_SIZE
        );
        Self(old)
    }
}

impl Drop for AllBlocked {
    fn drop(&mut self) {
        // SAFETY: the pointer is valid.
        unsafe {
            let old = ptr::addr_of!(self.0);
            syscall!(SYS_rt_sigprocmask, SIG_SETMASK, old, 0, SET_SIZE);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigpending(result: *mut sigset_t) -> c_int {
    let mut signals = 0u64;
    let error = finish(syscall!(
        SYS_rt_sigpending,
        ptr::addr_of_mut!(signals),
        SET_SIZE
    ));
    if error == 0 {
        set_to(result, signals);
    }
    error as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigsuspend(mask: *const sigset_t) -> c_int {
    finish(syscall!(SYS_rt_sigsuspend, mask, SET_SIZE)) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigtimedwait(
    signals: *const sigset_t,
    info: *mut siginfo_t,
    time: *const timespec,
) -> c_int {
    finish(syscall!(SYS_rt_sigtimedwait, signals, info, time, SET_SIZE)) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigwaitinfo(signals: *const sigset_t, info: *mut siginfo_t) -> c_int {
    sigtimedwait(signals, info, ptr::null())
}

/// Returns the error itself.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigwait(signals: *const sigset_t, signal: *mut c_int) -> c_int {
    loop {
        let result = syscall!(SYS_rt_sigtimedwait, signals, 0, 0, SET_SIZE);
        match error_of(result) {
            None => {
                *signal = result as c_int;
                return 0;
            }
            Some(EINTR) => {}
            Some(error) => return error,
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn raise(signal: c_int) -> c_int {
    let id = (*thread::current()).id();
    finish(syscall!(SYS_tgkill, syscall!(SYS_getpid), id, signal)) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn killpg(group: pid_t, signal: c_int) -> c_int {
    if group < 0 {
        return fail(EINVAL);
    }
    super::calls::kill(-group, signal)
}

/// The bit of a signal in a set, or none if it does not exist.
fn bit(signal: c_int) -> Option<u64> {
    (1..=64).contains(&signal).then(|| 1 << (signal - 1))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigemptyset(set: *mut sigset_t) -> c_int {
    set_to(set, 0);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigfillset(set: *mut sigset_t) -> c_int {
    set_to(set, u64::MAX);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigaddset(set: *mut sigset_t, signal: c_int) -> c_int {
    let Some(bit) = bit(signal) else {
        return fail(EINVAL);
    };
    *set.cast::<u64>() |= bit;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigdelset(set: *mut sigset_t, signal: c_int) -> c_int {
    let Some(bit) = bit(signal) else {
        return fail(EINVAL);
    };
    *set.cast::<u64>() &= !bit;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sigismember(set: *const sigset_t, signal: c_int) -> c_int {
    match bit(signal) {
        Some(bit) => (first_word(set) & bit != 0).into(),
        None => fail(EINVAL),
    }
}

/// The first signal that programs can use as they like. As in musl, the ones before it are
/// left to the library.
#[unsafe(no_mangle)]
pub extern "C" fn __libc_current_sigrtmin() -> c_int {
    35
}

#[unsafe(no_mangle)]
pub extern "C" fn __libc_current_sigrtmax() -> c_int {
    64
}

/// The kernel numbers the timers of a program from 0, and writes 4 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn timer_create(
    clock: clockid_t,
    event: *mut sigevent,
    timer: *mut timer_t,
) -> c_int {
    let mut number: c_int = 0;
    let result = syscall!(SYS_timer_create, clock, event, ptr::addr_of_mut!(number));
    if super::error_of(result).is_none() {
        *timer = number as usize as timer_t;
    }
    super::finish(result) as c_int
}

/// Ends the program with `SIGABRT`, whatever it did to prevent that.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn abort() -> ! {
    let signals = 1u64 << (SIGABRT - 1);
    let signals = ptr::addr_of!(signals);
    syscall!(SYS_rt_sigprocmask, SIG_UNBLOCK, signals, 0, SET_SIZE);
    raise(SIGABRT);
    // There was a handler, which returned, or the signal was ignored.
    signal(SIGABRT, SIG_DFL);
    raise(SIGABRT);
    super::process::_exit(127)
}
