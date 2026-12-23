//! Ristux `brk`-backed bootstrap allocator, called through the kernel syscall
//! trampoline instead of libc.
//!
//! This is a bump allocator: `dealloc` does not reclaim memory and `realloc`
//! always copies. Replacing it is listed in `docs/toolchain.md`.

use crate::alloc::Layout;
use crate::ptr;
use crate::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const NR_BRK: usize = 12;
const NR_SCHED_YIELD: usize = 24;
const SYSCALL_TRAMPOLINE_BASE: usize = 0x4000_0000;
const SYSCALL_TRAMPOLINE_STRIDE: usize = 0x20;

static HEAP_END: AtomicUsize = AtomicUsize::new(0);
static HEAP_LOCKED: AtomicBool = AtomicBool::new(false);

#[inline]
unsafe fn syscall1(nr: usize, a0: usize) -> isize {
    type Syscall1 = unsafe extern "C" fn(usize, usize) -> isize;
    let f = unsafe {
        core::mem::transmute::<usize, Syscall1>(SYSCALL_TRAMPOLINE_BASE + SYSCALL_TRAMPOLINE_STRIDE)
    };
    unsafe { f(nr, a0) }
}

#[inline]
fn brk(addr: usize) -> usize {
    unsafe { syscall1(NR_BRK, addr) as usize }
}

#[inline]
fn align_up(value: usize, align: usize) -> Option<usize> {
    let align = align.max(1);
    value.checked_add(align - 1).map(|v| v & !(align - 1))
}

/// Serializes every `brk` call in the process.
///
/// `brk` sets an absolute break and the kernel unmaps everything above it, so a
/// thread acting on a stale `HEAP_END` would unmap memory that another thread
/// has just allocated.
struct HeapLock;

impl HeapLock {
    fn acquire() -> Self {
        while HEAP_LOCKED.swap(true, Ordering::Acquire) {
            unsafe { syscall1(NR_SCHED_YIELD, 0) };
        }
        Self
    }
}

impl Drop for HeapLock {
    fn drop(&mut self) {
        HEAP_LOCKED.store(false, Ordering::Release);
    }
}

#[inline]
pub unsafe fn alloc(layout: Layout) -> *mut u8 {
    let size = layout.size().max(1);
    let _lock = HeapLock::acquire();
    let current = match HEAP_END.load(Ordering::Relaxed) {
        0 => brk(0),
        end => end,
    };
    let Some(start) = align_up(current, layout.align()) else {
        return ptr::null_mut();
    };
    let Some(end) = start.checked_add(size) else {
        return ptr::null_mut();
    };
    if brk(end) < end {
        return ptr::null_mut();
    }
    HEAP_END.store(end, Ordering::Relaxed);
    ptr::with_exposed_provenance_mut::<u8>(start)
}

#[inline]
pub unsafe fn alloc_zeroed(layout: Layout) -> *mut u8 {
    let ptr = unsafe { alloc(layout) };
    if !ptr.is_null() {
        unsafe { ptr::write_bytes(ptr, 0, layout.size()) };
    }
    ptr
}

#[inline]
pub unsafe fn dealloc(_ptr: *mut u8, _layout: Layout) {}

#[inline]
pub unsafe fn realloc(ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    let new_layout = match Layout::from_size_align(new_size, layout.align()) {
        Ok(layout) => layout,
        Err(_) => return ptr::null_mut(),
    };
    let new_ptr = unsafe { alloc(new_layout) };
    if !new_ptr.is_null() {
        unsafe {
            ptr::copy_nonoverlapping(ptr, new_ptr, layout.size().min(new_size));
        }
    }
    new_ptr
}
