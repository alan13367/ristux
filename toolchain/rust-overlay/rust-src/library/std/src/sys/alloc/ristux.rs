//! The allocator is in the Ristux part of `libc`. It wants to know the size and alignment
//! of a block again when it gets it back, which Rust does anyway.

use crate::alloc::Layout;

unsafe extern "C" {
    fn ristux_allocate(size: usize, align: usize) -> *mut u8;
    fn ristux_allocate_zeroed(size: usize, align: usize) -> *mut u8;
    fn ristux_reallocate(block: *mut u8, size: usize, align: usize, new_size: usize) -> *mut u8;
    fn ristux_free(block: *mut u8, size: usize, align: usize);
}

#[inline]
pub unsafe fn alloc(layout: Layout) -> *mut u8 {
    // SAFETY: any size and alignment are fine.
    unsafe { ristux_allocate(layout.size(), layout.align()) }
}

#[inline]
pub unsafe fn alloc_zeroed(layout: Layout) -> *mut u8 {
    // SAFETY: any size and alignment are fine.
    unsafe { ristux_allocate_zeroed(layout.size(), layout.align()) }
}

#[inline]
pub unsafe fn dealloc(ptr: *mut u8, layout: Layout) {
    // SAFETY: the caller guarantees that the block was made with this layout.
    unsafe { ristux_free(ptr, layout.size(), layout.align()) }
}

#[inline]
pub unsafe fn realloc(ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    // SAFETY: the caller guarantees that the block was made with this layout.
    unsafe { ristux_reallocate(ptr, layout.size(), layout.align(), new_size) }
}
