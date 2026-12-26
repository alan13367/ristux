//! Reads the clock without asking the kernel, with the function that it gives to each program.

use core::{
    mem,
    prelude::rust_2021::*,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

use super::finish;
use crate::*;

/// Where the function is, or 0 before the start and if there is none.
static READ: AtomicUsize = AtomicUsize::new(0);

/// Takes the function from the library of the kernel at this address. Its entry point is that of
/// `clock_gettime`.
pub unsafe fn note_library(start: usize) {
    const ENTRY: usize = 24;
    let entry = *((start + ENTRY) as *const usize);
    READ.store(start + entry, Relaxed);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn clock_gettime(clock: clockid_t, time: *mut timespec) -> c_int {
    let result = match READ.load(Relaxed) {
        0 => syscall!(SYS_clock_gettime, clock, time),
        read => {
            let read: extern "C" fn(clockid_t, *mut timespec) -> c_int = mem::transmute(read);
            read(clock, time) as isize
        }
    };
    finish(result) as c_int
}
