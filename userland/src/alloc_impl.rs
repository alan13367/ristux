//! The memory allocator of the programs.
//!
//! Small blocks come in a few sizes from the heap. A freed block waits in the list of its
//! size for the next request. A large block is a mapping of its own, which goes back to
//! the kernel at once.

use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::sys;

const PAGE: usize = 4096;
/// All blocks have a multiple of this size, and start at a multiple of it.
const SMALLEST: usize = 16;
/// The largest block from the heap.
const LARGEST: usize = 64 * 1024;
/// How much to add to the heap at once.
const GROWTH: usize = 256 * 1024;
/// There are four sizes between a power of two and the next one, so that at most a
/// fifth of a block is unused.
const STEPS_LOG: u32 = 2;
const CLASSES: usize = class_of(LARGEST) + 1;

const READ_WRITE: i32 = 3;
const PRIVATE_ANONYMOUS: i32 = 0x22;

/// The number of the smallest size that is enough.
const fn class_of(size: usize) -> usize {
    let units = size.div_ceil(SMALLEST);
    let steps = 1 << STEPS_LOG;
    if units <= steps {
        return units.saturating_sub(1);
    }
    let shift = (units - 1).ilog2() - STEPS_LOG;
    ((shift as usize) << STEPS_LOG) + ((units - 1) >> shift)
}

const fn class_size(class: usize) -> usize {
    let steps = 1 << STEPS_LOG;
    if class < steps {
        return (class + 1) * SMALLEST;
    }
    let shift = class / steps - 1;
    ((class % steps + steps + 1) << shift) * SMALLEST
}

/// A block that nobody uses.
struct FreeBlock {
    next: *mut FreeBlock,
}

struct Heap {
    free: [*mut FreeBlock; CLASSES],
    /// The part of the heap that was never used.
    next: usize,
    end: usize,
}

impl Heap {
    const fn new() -> Self {
        Self {
            free: [ptr::null_mut(); CLASSES],
            next: 0,
            end: 0,
        }
    }

    fn allocate(&mut self, class: usize) -> *mut u8 {
        let block = self.free[class];
        if block.is_null() {
            return self.carve(class_size(class));
        }
        // SAFETY: blocks in the list are unused memory of the heap, and `release` wrote
        // the pointer.
        self.free[class] = unsafe { (*block).next };
        block.cast()
    }

    /// Takes a new block from the end of the heap.
    fn carve(&mut self, size: usize) -> *mut u8 {
        // Blocks whose size is a power of two are aligned to it.
        let align = (1 << size.trailing_zeros()).min(PAGE);
        let start = self.next.next_multiple_of(align);
        if self.next == 0 || start + size > self.end {
            return self.grow(size, align);
        }
        self.next = start + size;
        start as *mut u8
    }

    fn grow(&mut self, size: usize, align: usize) -> *mut u8 {
        let Ok(current) = usize::try_from(sys::brk(0)) else {
            return ptr::null_mut();
        };
        // Somebody else may have moved the end of the heap.
        let start = if self.end == current && self.next != 0 {
            self.next
        } else {
            current
        };
        let start = start.next_multiple_of(align);
        // If there is not much left, less may still be enough.
        for growth in [GROWTH, 0] {
            let end = (start + size + growth).next_multiple_of(PAGE);
            if sys::brk(end) == end as isize {
                self.next = start + size;
                self.end = end;
                return start as *mut u8;
            }
        }
        ptr::null_mut()
    }

    /// # Safety
    ///
    /// The block came from `allocate` with the same class, and nobody uses it any more.
    unsafe fn release(&mut self, block: *mut u8, class: usize) {
        let block: *mut FreeBlock = block.cast();
        let next = self.free[class];
        // SAFETY: the block is unused, aligned, and big enough for a pointer.
        unsafe { block.write(FreeBlock { next }) };
        self.free[class] = block;
    }
}

struct Allocator {
    is_locked: AtomicBool,
    heap: UnsafeCell<Heap>,
}

// SAFETY: `with_heap` lets only one thread at a time use the heap.
unsafe impl Sync for Allocator {}

#[global_allocator]
static ALLOCATOR: Allocator = Allocator {
    is_locked: AtomicBool::new(false),
    heap: UnsafeCell::new(Heap::new()),
};

impl Allocator {
    fn with_heap<T>(&self, f: impl FnOnce(&mut Heap) -> T) -> T {
        while self.is_locked.swap(true, Ordering::Acquire) {
            let _ = sys::sched_yield();
        }
        // SAFETY: this thread has the lock, and `f` cannot come back here.
        let result = f(unsafe { &mut *self.heap.get() });
        self.is_locked.store(false, Ordering::Release);
        result
    }
}

/// The class of a block, or none if it gets a mapping of its own.
fn heap_class(layout: Layout) -> Option<usize> {
    let mut size = layout.size();
    if layout.align() > SMALLEST {
        size = size.max(layout.align()).checked_next_power_of_two()?;
    }
    (size <= LARGEST && layout.align() <= PAGE).then(|| class_of(size))
}

/// The length of the mapping for a large block.
fn mapping_len(size: usize) -> usize {
    size.next_multiple_of(PAGE)
}

fn map(layout: Layout) -> *mut u8 {
    // A layout is never larger than half of the address space, so this fits.
    let len = mapping_len(layout.size());
    // More than needed, to find an aligned part in it.
    let spare = if layout.align() > PAGE {
        layout.align()
    } else {
        0
    };
    let address = sys::mmap(0, len + spare, READ_WRITE, PRIVATE_ANONYMOUS, -1, 0);
    let Ok(address) = usize::try_from(address) else {
        return ptr::null_mut();
    };
    let start = address.next_multiple_of(layout.align());
    let end = start + len;
    for (from, to) in [(address, start), (end, address + len + spare)] {
        if from < to {
            let _ = sys::munmap(from, to - from);
        }
    }
    start as *mut u8
}

// SAFETY: every block belongs to one caller until it is freed, and `class_size` and
// `map` give at least the size and alignment of the layout.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match heap_class(layout) {
            Some(class) => self.with_heap(|heap| heap.allocate(class)),
            None => map(layout),
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as the caller promises.
        let block = unsafe { self.alloc(layout) };
        // A new mapping is already zero.
        if !block.is_null() && heap_class(layout).is_some() {
            // SAFETY: the block has at least this size.
            unsafe { block.write_bytes(0, layout.size()) };
        }
        block
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        match heap_class(layout) {
            // SAFETY: as the caller promises. The layout gives the same class again.
            Some(class) => self.with_heap(|heap| unsafe { heap.release(block, class) }),
            None => {
                let _ = sys::munmap(block as usize, mapping_len(layout.size()));
            }
        }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller promises that the new size is valid with this alignment.
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        match (heap_class(layout), heap_class(new_layout)) {
            (Some(old), Some(new)) if old == new => return block,
            (None, None) => {
                let (old, new) = (mapping_len(layout.size()), mapping_len(new_size));
                if new < old {
                    let _ = sys::munmap(block as usize + new, old - new);
                }
                if new <= old {
                    return block;
                }
            }
            _ => {}
        }
        // SAFETY: both blocks have at least the smaller size, and are not the same.
        unsafe {
            let new_block = self.alloc(new_layout);
            if !new_block.is_null() {
                new_block.copy_from_nonoverlapping(block, layout.size().min(new_size));
                self.dealloc(block, layout);
            }
            new_block
        }
    }
}

/// Checks that the sizes fit together. Used by `mem_check`.
pub fn self_check() -> bool {
    let fits = |size: usize| {
        let class = class_of(size);
        class_size(class) >= size && (class == 0 || class_size(class - 1) < size)
    };
    class_size(CLASSES - 1) == LARGEST && (1..=LARGEST).all(fits)
}
