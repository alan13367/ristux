//! The memory allocator.
//!
//! Small blocks have a few fixed sizes. Each thread keeps some free blocks of each size,
//! so that it needs neither a lock nor other threads most of the time. It exchanges them in
//! batches with a store for all threads. Large blocks are mappings of their own, which go
//! back to the kernel at once.
//!
//! Rust tells the size of a block when it frees it, so blocks have no header. Those of
//! `malloc` have one.

use core::{mem::size_of, prelude::rust_2021::*, ptr};

use super::thread::{self, Shared};
use crate::{c_int, c_void, size_t, EINVAL, ENOMEM};

const PAGE: usize = 4096;
/// All blocks have a multiple of this size, and start at a multiple of it.
const SMALLEST: usize = 16;
/// The largest block that is not a mapping of its own.
const LARGEST: usize = 256 * 1024;
/// There are four sizes between a power of two and the next one, so that at most a
/// fifth of a block is unused.
const STEPS_LOG: u32 = 2;
const CLASSES: usize = class_of(LARGEST) + 1;
/// How much memory a thread exchanges at once.
const BATCH_BYTES: usize = 16 * 1024;
const MAX_BATCH: usize = 64;
/// How much to ask the kernel for: first, and at most. It gives memory only when it is
/// used.
const FIRST_CHUNK: usize = 1024 * 1024;
const LARGEST_CHUNK: usize = 32 * 1024 * 1024;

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

/// How many blocks a full batch has.
const fn batch_len(class: usize) -> usize {
    let len = BATCH_BYTES / class_size(class);
    if len == 0 {
        1
    } else if len > MAX_BATCH {
        MAX_BATCH
    } else {
        len
    }
}

/// A block that nobody uses.
struct FreeBlock {
    next: *mut FreeBlock,
    /// In the first block of a batch in the store: the next batch.
    next_batch: *mut FreeBlock,
}

struct List {
    first: *mut FreeBlock,
    len: usize,
}

impl List {
    const EMPTY: Self = Self {
        first: ptr::null_mut(),
        len: 0,
    };

    unsafe fn push(&mut self, block: *mut FreeBlock) {
        (*block).next = self.first;
        self.first = block;
        self.len += 1;
    }

    unsafe fn pop(&mut self) -> *mut FreeBlock {
        let block = self.first;
        if !block.is_null() {
            self.first = (*block).next;
            self.len -= 1;
        }
        block
    }
}

/// What a thread has of one size.
struct ClassCache {
    current: List,
    /// Another full batch, so that a thread at the edge of one does not go to the store
    /// again and again.
    spare: *mut FreeBlock,
    /// Memory that was never used.
    fresh: usize,
    fresh_end: usize,
}

/// The free blocks of a thread. Zeros mean that there are none.
pub struct Cache([ClassCache; CLASSES]);

impl Cache {
    pub const EMPTY: Self = Self(
        [const {
            ClassCache {
                current: List::EMPTY,
                spare: ptr::null_mut(),
                fresh: 0,
                fresh_end: 0,
            }
        }; CLASSES],
    );

    unsafe fn allocate(&mut self, shared: *mut Shared, class: usize) -> *mut u8 {
        let cache = &mut self.0[class];
        loop {
            let block = cache.current.pop();
            if !block.is_null() {
                return block.cast();
            }
            if !cache.spare.is_null() {
                cache.current = List {
                    first: cache.spare,
                    len: batch_len(class),
                };
                cache.spare = ptr::null_mut();
                continue;
            }
            if cache.fresh < cache.fresh_end {
                let block = cache.fresh;
                cache.fresh += class_size(class);
                return block as *mut u8;
            }
            let is_filled = (*shared)
                .store_lock
                .with(|| (*shared).store.fill(class, cache));
            if !is_filled {
                return ptr::null_mut();
            }
        }
    }

    unsafe fn release(&mut self, shared: *mut Shared, block: *mut u8, class: usize) {
        let cache = &mut self.0[class];
        if cache.current.len == batch_len(class) {
            let old = core::mem::replace(&mut cache.spare, cache.current.first);
            cache.current = List::EMPTY;
            if !old.is_null() {
                (*shared)
                    .store_lock
                    .with(|| (*shared).store.add_batch(class, old));
            }
        }
        cache.current.push(block.cast());
    }

    /// Gives everything back when the thread ends.
    pub unsafe fn empty(&mut self, shared: *mut Shared) {
        for (class, cache) in self.0.iter_mut().enumerate() {
            let is_unused = cache.current.first.is_null()
                && cache.spare.is_null()
                && cache.fresh == cache.fresh_end;
            if is_unused {
                continue;
            }
            (*shared).store_lock.with(|| {
                let store = &mut (*shared).store;
                if !cache.spare.is_null() {
                    store.add_batch(class, cache.spare);
                    cache.spare = ptr::null_mut();
                }
                loop {
                    let block = cache.current.pop();
                    if block.is_null() {
                        break;
                    }
                    store.add_block(class, block);
                }
                while cache.fresh < cache.fresh_end {
                    store.add_block(class, cache.fresh as *mut FreeBlock);
                    cache.fresh += class_size(class);
                }
            });
        }
    }
}

/// The free blocks that belong to no thread.
pub struct Store {
    /// Full batches of each size.
    batches: [*mut FreeBlock; CLASSES],
    /// Blocks that are not enough for a batch.
    rest: [List; CLASSES],
    /// Memory that was never used.
    next: usize,
    end: usize,
    chunk: usize,
}

impl Store {
    pub const NEW: Self = Self {
        batches: [ptr::null_mut(); CLASSES],
        rest: [List::EMPTY; CLASSES],
        next: 0,
        end: 0,
        chunk: FIRST_CHUNK,
    };

    unsafe fn add_batch(&mut self, class: usize, first: *mut FreeBlock) {
        (*first).next_batch = self.batches[class];
        self.batches[class] = first;
    }

    unsafe fn add_block(&mut self, class: usize, block: *mut FreeBlock) {
        let rest = &mut self.rest[class];
        rest.push(block);
        if rest.len == batch_len(class) {
            let first = core::mem::replace(rest, List::EMPTY).first;
            self.add_batch(class, first);
        }
    }

    /// Gives a thread that has no blocks of a size some of them.
    unsafe fn fill(&mut self, class: usize, cache: &mut ClassCache) -> bool {
        let batch = self.batches[class];
        if !batch.is_null() {
            self.batches[class] = (*batch).next_batch;
            cache.current = List {
                first: batch,
                len: batch_len(class),
            };
            return true;
        }
        if !self.rest[class].first.is_null() {
            cache.current = core::mem::replace(&mut self.rest[class], List::EMPTY);
            return true;
        }
        // Blocks whose size is a power of two are aligned to it.
        let size = class_size(class);
        let align = (1 << size.trailing_zeros()).min(PAGE);
        let len = size * batch_len(class);
        let mut start = self.next.next_multiple_of(align);
        if self.next == 0 || start + len > self.end {
            if !self.grow() {
                return false;
            }
            start = self.next;
        }
        self.next = start + len;
        cache.fresh = start;
        cache.fresh_end = start + len;
        true
    }

    /// Takes new memory. What is left of the old one is less than a batch, and was mostly
    /// never touched.
    unsafe fn grow(&mut self) -> bool {
        // When there is not much left, less may still be enough.
        for len in [self.chunk, FIRST_CHUNK] {
            if let Some(start) = map(len, PAGE) {
                self.next = start as usize;
                self.end = self.next + len;
                self.chunk = (self.chunk * 2).min(LARGEST_CHUNK);
                return true;
            }
        }
        false
    }
}

/// The class of a block, or none if it gets a mapping of its own.
fn class_for(size: usize, align: usize) -> Option<usize> {
    let size = if align > SMALLEST {
        size.max(align).checked_next_power_of_two()?
    } else {
        size
    };
    (size <= LARGEST && align <= PAGE).then(|| class_of(size))
}

fn mapping_len(size: usize) -> Option<usize> {
    size.max(1).checked_next_multiple_of(PAGE)
}

unsafe fn map(size: usize, align: usize) -> Option<*mut u8> {
    let len = mapping_len(size)?;
    // More than needed, to find an aligned part in it.
    let spare = if align > PAGE { align } else { 0 };
    let all = len.checked_add(spare)?;
    let rights = crate::PROT_READ | crate::PROT_WRITE;
    let flags = crate::MAP_PRIVATE | crate::MAP_ANONYMOUS;
    let result = syscall!(crate::SYS_mmap, 0, all, rights, flags, -1isize, 0);
    if super::error_of(result).is_some() {
        return None;
    }
    let address = result as usize;
    let start = address.next_multiple_of(align);
    let end = start + len;
    for (from, to) in [(address, start), (end, address + all)] {
        if from < to {
            unmap(from as *mut u8, to - from);
        }
    }
    Some(start as *mut u8)
}

unsafe fn unmap(start: *mut u8, len: usize) {
    syscall!(crate::SYS_munmap, start, len);
}

/// A block for `std`. Returns null if there is no memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ristux_allocate(size: usize, align: usize) -> *mut u8 {
    match class_for(size, align) {
        Some(class) => {
            let thread = thread::current();
            (*thread).cache.allocate((*thread).shared, class)
        }
        None => map(size, align).unwrap_or(ptr::null_mut()),
    }
}

/// The same, filled with zeros.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ristux_allocate_zeroed(size: usize, align: usize) -> *mut u8 {
    let block = ristux_allocate(size, align);
    // A new mapping is already zero.
    if !block.is_null() && class_for(size, align).is_some() {
        block.write_bytes(0, size);
    }
    block
}

/// Takes a block back. The size and alignment must be those that it was made with.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ristux_free(block: *mut u8, size: usize, align: usize) {
    match class_for(size, align) {
        Some(class) => {
            let thread = thread::current();
            (*thread).cache.release((*thread).shared, block, class);
        }
        None => {
            if let Some(len) = mapping_len(size) {
                unmap(block, len);
            }
        }
    }
}

/// Changes the size of a block, which may move.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ristux_reallocate(
    block: *mut u8,
    size: usize,
    align: usize,
    new_size: usize,
) -> *mut u8 {
    match (class_for(size, align), class_for(new_size, align)) {
        (Some(old), Some(new)) if old == new => return block,
        (None, None) => {
            if let (Some(old), Some(new)) = (mapping_len(size), mapping_len(new_size)) {
                if new < old {
                    unmap(block.add(new), old - new);
                }
                if new <= old {
                    return block;
                }
            }
        }
        _ => {}
    }
    let new_block = ristux_allocate(new_size, align);
    if !new_block.is_null() {
        new_block.copy_from_nonoverlapping(block, size.min(new_size));
        ristux_free(block, size, align);
    }
    new_block
}

/// What `free` needs to know, directly before a block of `malloc`.
#[repr(C)]
struct Header {
    /// The size and alignment with the header.
    size: usize,
    align: usize,
}

const _: () = assert!(size_of::<Header>() == SMALLEST);

impl Header {
    unsafe fn of(block: *mut c_void) -> *mut Self {
        block.cast::<Self>().sub(1)
    }

    /// How many bytes are before the block. A whole alignment, so that it stays aligned.
    fn space(&self) -> usize {
        self.align
    }
}

/// A block with a header, or null.
unsafe fn allocate_with_header(size: usize, align: usize, is_zeroed: bool) -> *mut c_void {
    let align = align.max(SMALLEST);
    let Some(size) = size.checked_add(align) else {
        return ptr::null_mut();
    };
    let start = if is_zeroed {
        ristux_allocate_zeroed(size, align)
    } else {
        ristux_allocate(size, align)
    };
    if start.is_null() {
        return ptr::null_mut();
    }
    let block = start.add(align).cast();
    Header::of(block).write(Header { size, align });
    block
}

/// Tells programs in C why there is no block.
unsafe fn or_errno(block: *mut c_void) -> *mut c_void {
    if block.is_null() {
        super::set_errno(ENOMEM);
    }
    block
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn malloc(size: size_t) -> *mut c_void {
    or_errno(allocate_with_header(size, SMALLEST, false))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn calloc(count: size_t, size: size_t) -> *mut c_void {
    or_errno(match count.checked_mul(size) {
        Some(size) => allocate_with_header(size, SMALLEST, true),
        None => ptr::null_mut(),
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn realloc(block: *mut c_void, new_size: size_t) -> *mut c_void {
    if block.is_null() {
        return malloc(new_size);
    }
    let header = Header::of(block).read();
    let space = header.space();
    let Some(new_size) = new_size.checked_add(space) else {
        return or_errno(ptr::null_mut());
    };
    let start = block.cast::<u8>().sub(space);
    let start = ristux_reallocate(start, header.size, header.align, new_size);
    if start.is_null() {
        return or_errno(ptr::null_mut());
    }
    let block = start.add(space).cast();
    (*Header::of(block)).size = new_size;
    block
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn reallocarray(
    block: *mut c_void,
    count: size_t,
    size: size_t,
) -> *mut c_void {
    match count.checked_mul(size) {
        Some(size) => realloc(block, size),
        None => or_errno(ptr::null_mut()),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn free(block: *mut c_void) {
    if block.is_null() {
        return;
    }
    let header = Header::of(block).read();
    let start = block.cast::<u8>().sub(header.space());
    ristux_free(start, header.size, header.align);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn posix_memalign(
    result: *mut *mut c_void,
    align: size_t,
    size: size_t,
) -> c_int {
    if !align.is_power_of_two() || align % size_of::<usize>() != 0 {
        return EINVAL;
    }
    let block = allocate_with_header(size, align, false);
    if block.is_null() {
        return ENOMEM;
    }
    *result = block;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aligned_alloc(align: size_t, size: size_t) -> *mut c_void {
    if !align.is_power_of_two() {
        super::set_errno(EINVAL);
        return ptr::null_mut();
    }
    or_errno(allocate_with_header(size, align, false))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memalign(align: size_t, size: size_t) -> *mut c_void {
    aligned_alloc(align, size)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn malloc_usable_size(block: *mut c_void) -> size_t {
    if block.is_null() {
        return 0;
    }
    let header = Header::of(block).read();
    header.size - header.space()
}
