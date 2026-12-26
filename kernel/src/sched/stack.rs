//! Stacks that threads use inside the kernel.

use alloc::vec::Vec;

use crate::{
    memory::{
        frame_allocator::{self, FRAME_SIZE},
        paging::{self, PageFlags},
    },
    sync::spinlock::SpinLock,
};

/// Nothing else uses this part of the address space. Every address space has it.
const REGION: usize = paging::KERNEL_STACKS;
/// How many frames a stack takes up.
pub const PAGES: usize = 16;
pub const SIZE: usize = PAGES * FRAME_SIZE;
/// The page below each stack stays empty, so that an overflow is noticed.
const STRIDE: usize = 2 * SIZE;
/// More stacks than there can be.
const POOL_LIMIT: usize = 1 << 20;
/// Shows how much of a stack was ever used.
const UNUSED: u64 = 0x5afe_57ac_5afe_57ac;

static POOL: SpinLock<Pool> = SpinLock::new(Pool {
    free: Vec::new(),
    created: 0,
});

struct Pool {
    /// Stacks stay mapped, because removing them would interrupt every CPU.
    free: Vec<usize>,
    created: usize,
}

pub struct KernelStack {
    bottom: usize,
}

impl KernelStack {
    pub fn new() -> Option<Self> {
        let mut pool = POOL.lock();
        if let Some(bottom) = pool.free.pop() {
            return Some(Self { bottom });
        }
        // Then `drop` never needs memory.
        let total = pool.created + 1;
        let missing = total - pool.free.len();
        pool.free.try_reserve(missing).ok()?;
        let bottom = REGION + pool.created * STRIDE + SIZE;
        for page in (bottom..bottom + SIZE).step_by(FRAME_SIZE) {
            if !map(page) {
                return None;
            }
        }
        pool.created = total;
        // SAFETY: these pages were just mapped for this stack.
        unsafe { fill(bottom) };
        Some(Self { bottom })
    }

    pub fn top(&self) -> usize {
        self.bottom + SIZE
    }
}

/// Up to where the stack goes that has this address. For one that is not of a thread, only
/// its page is known.
pub fn end_of(addr: usize) -> usize {
    match addr.checked_sub(REGION) {
        Some(offset) if offset < STRIDE * POOL_LIMIT => REGION + (offset / STRIDE + 1) * STRIDE,
        _ => addr.next_multiple_of(FRAME_SIZE),
    }
}

impl Drop for KernelStack {
    fn drop(&mut self) {
        POOL.lock().free.push(self.bottom);
    }
}

unsafe fn fill(bottom: usize) {
    for addr in (bottom..bottom + SIZE).step_by(8) {
        // SAFETY: see the caller.
        unsafe { (addr as *mut u64).write(UNUSED) };
    }
}

/// Maps a page, unless an attempt that failed later did so already.
fn map(page: usize) -> bool {
    let root = paging::boot_root_table();
    // SAFETY: the table is valid, and only this function changes this region.
    if unsafe { paging::get_pte_mut(root, page) }.is_some_and(|entry| paging::is_present(*entry)) {
        return true;
    }
    let Some(frame) = frame_allocator::allocate_frame() else {
        return false;
    };
    // SAFETY: the frame is new, and nothing else uses this address.
    let mapped = unsafe { paging::map_page(page, frame.start, PageFlags::kernel_data()) };
    if mapped.is_err() {
        frame_allocator::free_frame(frame);
    }
    mapped.is_ok()
}

pub struct StackStats {
    pub created: usize,
    pub in_use: usize,
    /// Most bytes that any stack ever used.
    pub deepest: usize,
}

pub fn stats() -> StackStats {
    let (created, free) = {
        let pool = POOL.lock();
        (pool.created, pool.free.len())
    };
    let deepest = (0..created)
        .map(|index| {
            let bottom = REGION + index * STRIDE + SIZE;
            let unused = (bottom..bottom + SIZE)
                .step_by(8)
                // SAFETY: stacks stay mapped. The value may change at any time.
                .take_while(|addr| unsafe { (*addr as *const u64).read_volatile() } == UNUSED)
                .count();
            SIZE - unused * 8
        })
        .max();
    StackStats {
        created,
        in_use: created - free,
        deepest: deepest.unwrap_or(0),
    }
}
