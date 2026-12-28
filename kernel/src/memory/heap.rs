//! The memory of the kernel itself.
//!
//! Whole pages come in blocks of a power of two, which are split and joined again. Small
//! objects share pages with others of the same size, in slabs. Both take the same time
//! however much is in use. Each CPU keeps some free objects for itself, so that CPUs rarely wait
//! for each other here.
//!
//! The pages come from the frame allocator, 2 MiB at a time if there are so many in a row, and
//! go back there when enough others are free. All of them are below 4 GiB and are used through the
//! physical map, so every device can reach what is here. Programs cannot take the last free
//! frames there; see `frame_allocator::keep_reserve`.

use alloc::{boxed::Box, vec::Vec};
use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    ptr,
    sync::atomic::{AtomicPtr, AtomicUsize, Ordering},
};

use crate::{
    arch::x86_64::instructions,
    memory::{
        frame_allocator::{self, FRAME_SIZE, LOW_FRAMES},
        paging::{PHYSMAP_BASE, phys_to_virt, virt_to_phys},
    },
    sched,
    sync::spinlock::SpinLock,
};

/// Pages have the numbers of their frames.
const PAGE: usize = FRAME_SIZE;
/// The largest block would have all frames below 4 GiB.
const ORDERS: usize = LOW_FRAMES.ilog2() as usize + 1;
/// How many pages come and go at a time, as a power of two.
const CHUNK_ORDER: usize = 9;
const CHUNK: usize = 1 << CHUNK_ORDER;
/// So many free pages stay here, 16 MiB. It is also what there is at the start.
const KEPT_ORDER: usize = 12;
const KEPT_PAGES: usize = 1 << KEPT_ORDER;
/// No more chunks than this go back at once, because interrupts are off meanwhile.
const MOST_RETURNED: usize = 2;
const NONE: u32 = u32::MAX;

/// The sizes of small objects, and how many pages their slabs have, as a power of two.
const CLASSES: [(usize, u32); 14] = [
    (16, 0),
    (32, 0),
    (48, 0),
    (64, 0),
    (96, 0),
    (128, 0),
    (192, 0),
    (256, 0),
    (384, 0),
    (512, 0),
    (768, 1),
    (1024, 1),
    (1536, 2),
    (2048, 2),
];

const MAX_ALIGN: usize = 1 << 16;

/// What is known about the first page of a block or slab.
#[derive(Clone, Copy)]
struct Info {
    /// The neighbours in the list that it is in.
    next: u32,
    previous: u32,
    /// For a slab, the first free object and how many are in use.
    free: u16,
    used: u16,
    /// For a free block, its order plus one. Otherwise 0.
    free_order: u8,
}

/// An entry for each frame below 4 GiB. One belongs to the lock of the list that its block or
/// slab can be in: `BLOCKS`, or that of a class. `init` makes the table, before all others.
static TABLE: AtomicPtr<Info> = AtomicPtr::new(ptr::null_mut());
static TABLE_LEN: AtomicUsize = AtomicUsize::new(0);

/// # Safety
///
/// The caller has the lock that the page belongs to, and no other reference to this entry.
unsafe fn info<'a>(page: u32) -> &'a mut Info {
    assert!((page as usize) < TABLE_LEN.load(Ordering::Relaxed));
    // SAFETY: The entry exists, and the caller has it alone.
    unsafe { &mut *TABLE.load(Ordering::Relaxed).add(page as usize) }
}

/// Pages that are linked with each other, by the first one.
struct List(u32);

impl List {
    /// # Safety
    ///
    /// As for `info`, for all pages in the list and the new one, which is in no list.
    unsafe fn add(&mut self, page: u32) {
        // SAFETY: Passed on to the caller. A page is not its own neighbour.
        unsafe {
            info(page).next = self.0;
            info(page).previous = NONE;
            if self.0 != NONE {
                info(self.0).previous = page;
            }
        }
        self.0 = page;
    }

    /// # Safety
    ///
    /// As for `info`, for all pages in the list. The page is one of them.
    unsafe fn remove(&mut self, page: u32) {
        // SAFETY: As in `add`.
        unsafe {
            let Info { next, previous, .. } = *info(page);
            match previous {
                NONE => self.0 = next,
                previous => info(previous).next = next,
            }
            if next != NONE {
                info(next).previous = previous;
            }
        }
    }
}

/// Free pages, by the order of their blocks.
struct Blocks {
    lists: [List; ORDERS],
    free_pages: usize,
    /// All that came from the frame allocator, also those in use.
    pages: usize,
}

static BLOCKS: SpinLock<Blocks> = SpinLock::new(Blocks {
    lists: [const { List(NONE) }; ORDERS],
    free_pages: 0,
    pages: 0,
});

impl Blocks {
    /// Takes pages that follow each other. The number of the first one is a multiple of
    /// `align`, which is a power of two.
    fn take(&mut self, count: usize, align: usize) -> Option<u32> {
        let wanted = count.max(align).checked_next_power_of_two()?.ilog2() as usize;
        self.take_free(count, wanted).or_else(|| {
            self.grow(wanted)?;
            self.take_free(count, wanted)
        })
    }

    /// Gets more pages, with at least one block of an order.
    fn grow(&mut self, wanted: usize) -> Option<()> {
        // Without many in a row, a few are enough.
        let (first, order) = (wanted..=wanted.max(CHUNK_ORDER))
            .rev()
            .filter(|order| *order < ORDERS)
            .find_map(|order| Some((frame_allocator::take_block(order)?, order)))?;
        self.pages += 1 << order;
        self.give(first, 1 << order);
        Some(())
    }

    /// Lets others have pages when many are free.
    fn shrink(&mut self) {
        for _ in 0..MOST_RETURNED {
            if self.free_pages < KEPT_PAGES + 2 * CHUNK {
                return;
            }
            let Some(first) = self.take_free(CHUNK, CHUNK_ORDER) else {
                return;
            };
            self.pages -= CHUNK;
            frame_allocator::free_block(first as usize, CHUNK_ORDER);
        }
    }

    /// Takes pages from a block of at least an order, if one is free.
    fn take_free(&mut self, count: usize, wanted: usize) -> Option<u32> {
        let order = (wanted..ORDERS).find(|order| self.lists[*order].0 != NONE)?;
        let page = self.lists[order].0;
        // SAFETY: These pages belong to this lock, and the block is in this list.
        unsafe {
            self.lists[order].remove(page);
            info(page).free_order = 0;
        }
        self.free_pages -= 1 << order;
        self.give(page as usize + count, (1 << order) - count);
        Some(page)
    }

    /// Takes back any pages that follow each other.
    fn give(&mut self, mut first: usize, mut count: usize) {
        self.free_pages += count;
        while count > 0 {
            let order = (first.trailing_zeros()).min(count.ilog2());
            self.add_block(first, order as usize);
            first += 1 << order;
            count -= 1 << order;
        }
    }

    fn add_block(&mut self, mut page: usize, mut order: usize) {
        // SAFETY: These pages belong to this lock. A block with this mark is in the list of its
        // order, and the new one is in none.
        unsafe {
            while order + 1 < ORDERS {
                let other = page ^ 1 << order;
                if usize::from(info(other as u32).free_order) != order + 1 {
                    break;
                }
                self.lists[order].remove(other as u32);
                info(other as u32).free_order = 0;
                page &= !(1 << order);
                order += 1;
            }
            info(page as u32).free_order = order as u8 + 1;
            self.lists[order].add(page as u32);
        }
    }
}

/// Slabs with free objects of one size.
struct Class {
    size: usize,
    order: u32,
    slabs: List,
}

static CLASS_LISTS: [SpinLock<Class>; CLASSES.len()] = {
    let mut lists = [const {
        SpinLock::new(Class {
            size: 0,
            order: 0,
            slabs: List(NONE),
        })
    }; CLASSES.len()];
    let mut index = 0;
    while index < CLASSES.len() {
        let (size, order) = CLASSES[index];
        lists[index] = SpinLock::new(Class {
            size,
            order,
            slabs: List(NONE),
        });
        index += 1;
    }
    lists
};

impl Class {
    fn object(&self, slab: u32, index: u16) -> *mut u8 {
        address(slab).wrapping_add(usize::from(index) * self.size)
    }

    fn capacity(&self) -> u16 {
        ((PAGE << self.order) / self.size) as u16
    }

    fn allocate(&mut self) -> Option<*mut u8> {
        if self.slabs.0 == NONE {
            self.add_slab()?;
        }
        let slab = self.slabs.0;
        // SAFETY: The slab belongs to this lock. A free object has the number of the next one.
        unsafe {
            let object = self.object(slab, info(slab).free);
            info(slab).free = object.cast::<u16>().read();
            info(slab).used += 1;
            if info(slab).used == self.capacity() {
                self.slabs.remove(slab);
            }
            Some(object)
        }
    }

    fn add_slab(&mut self) -> Option<()> {
        let count = 1 << self.order;
        let slab = BLOCKS.lock().take(count, count)?;
        for index in 0..self.capacity() {
            // SAFETY: The objects are in the new slab, and large enough.
            unsafe { self.object(slab, index).cast::<u16>().write(index + 1) };
        }
        // SAFETY: The pages now belong to this lock.
        unsafe {
            info(slab).free = 0;
            info(slab).used = 0;
            self.slabs.add(slab);
        }
        Some(())
    }

    /// # Safety
    ///
    /// The object came from `allocate`, and nobody uses it any more.
    unsafe fn free(&mut self, object: *mut u8) {
        let offset = object as usize - address(0) as usize;
        let slab = offset / PAGE & !((1 << self.order) - 1);
        let index = (offset - slab * PAGE) / self.size;
        let slab = slab as u32;
        // SAFETY: The slab belongs to this lock, and the object is now free.
        unsafe {
            let is_full = info(slab).used == self.capacity();
            object.cast::<u16>().write(info(slab).free);
            info(slab).free = index as u16;
            info(slab).used -= 1;
            if is_full {
                self.slabs.add(slab);
            }
            // One that is empty stays if it is the only one, because the next object often
            // comes soon.
            let is_only_one = info(slab).next == NONE && info(slab).previous == NONE;
            if info(slab).used == 0 && !is_only_one {
                self.slabs.remove(slab);
                give_back(slab as usize, 1 << self.order);
            }
        }
    }
}

/// The most free objects of one size that a CPU keeps.
const MOST_KEPT: usize = 16;

/// Free objects of one size that a CPU keeps for itself. For their slabs, they are in use.
struct Kept {
    count: usize,
    objects: [*mut u8; MOST_KEPT],
}

/// The objects of all sizes, for one CPU.
#[repr(align(64))]
struct Near(UnsafeCell<[Kept; CLASSES.len()]>);

// SAFETY: Only `with_kept` uses it.
unsafe impl Sync for Near {}

static NEAR: [Near; sched::MAX_CPUS] = [const {
    Near(UnsafeCell::new(
        [const {
            Kept {
                count: 0,
                objects: [ptr::null_mut(); MOST_KEPT],
            }
        }; CLASSES.len()],
    ))
}; sched::MAX_CPUS];

/// Uses what the current CPU keeps of a size. `f` must not allocate.
fn with_kept<T>(class: usize, f: impl FnOnce(&mut Kept) -> T) -> T {
    let has_interrupts = instructions::interrupts_enabled();
    if has_interrupts {
        instructions::disable_interrupts();
    }
    // SAFETY: Without interrupts, nothing else runs on this CPU, and others have their own.
    let kept = unsafe { &mut (*NEAR[sched::current_cpu()].0.get())[class] };
    let result = f(kept);
    if has_interrupts {
        instructions::enable_interrupts();
    }
    result
}

/// How many objects of a size a CPU keeps. It exchanges half of them at a time.
const fn most_kept(class: usize) -> usize {
    match CLASSES[class].0 {
        ..=256 => MOST_KEPT,
        ..=1024 => MOST_KEPT / 2,
        _ => MOST_KEPT / 4,
    }
}

fn allocate(class: usize) -> Option<*mut u8> {
    with_kept(class, |kept| {
        if kept.count == 0 {
            let mut list = CLASS_LISTS[class].lock();
            while kept.count < most_kept(class) / 2
                && let Some(object) = list.allocate()
            {
                kept.objects[kept.count] = object;
                kept.count += 1;
            }
        }
        kept.count = kept.count.checked_sub(1)?;
        Some(kept.objects[kept.count])
    })
}

/// # Safety
///
/// The object came from `allocate` for the same class, and nobody uses it any more.
unsafe fn free(class: usize, object: *mut u8) {
    with_kept(class, |kept| {
        if kept.count == most_kept(class) {
            let half = kept.count / 2;
            let mut list = CLASS_LISTS[class].lock();
            // Those that were used last can still be in the cache, so they stay.
            for object in &kept.objects[..half] {
                // SAFETY: Passed on to the caller, who gave it back earlier.
                unsafe { list.free(*object) };
            }
            kept.objects.copy_within(half.., 0);
            kept.count -= half;
        }
        kept.objects[kept.count] = object;
        kept.count += 1;
    });
}

fn address(page: u32) -> *mut u8 {
    phys_to_virt(page as usize * PAGE) as *mut u8
}

/// Takes back pages that follow each other, and lets go of some if there are too many.
fn give_back(first: usize, count: usize) {
    let mut blocks = BLOCKS.lock();
    blocks.give(first, count);
    blocks.shrink();
}

/// Where something is that is allocated.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Class(usize),
    Pages(usize),
}

impl Place {
    fn of(layout: Layout) -> Self {
        // A slab starts with a page, so objects are aligned to what their size is a multiple of.
        let fits = |(size, _): &(usize, u32)| *size >= layout.size() && size % layout.align() == 0;
        match CLASSES.iter().position(fits) {
            Some(class) => Self::Class(class),
            None => Self::Pages(layout.size().div_ceil(PAGE).max(1)),
        }
    }
}

struct Heap;

#[global_allocator]
static HEAP: Heap = Heap;

// SAFETY: Each part of the space is given out once until it comes back.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let found = match Place::of(layout) {
            Place::Class(class) => allocate(class),
            Place::Pages(_) if layout.align() > MAX_ALIGN => None,
            Place::Pages(count) => {
                let align = layout.align().div_ceil(PAGE);
                BLOCKS.lock().take(count, align).map(address)
            }
        };
        found.unwrap_or(ptr::null_mut())
    }

    unsafe fn dealloc(&self, object: *mut u8, layout: Layout) {
        match Place::of(layout) {
            // SAFETY: The caller says that it came from `alloc` with the same layout.
            Place::Class(class) => unsafe { free(class, object) },
            Place::Pages(count) => give_back(page_of(object), count),
        }
    }

    unsafe fn realloc(&self, object: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: The caller says that the size is not too large.
        let new = unsafe { Layout::from_size_align_unchecked(size, layout.align()) };
        match (Place::of(layout), Place::of(new)) {
            (old, new) if old == new => return object,
            (Place::Pages(old), Place::Pages(new)) if new < old => {
                give_back(page_of(object) + new, old - new);
                return object;
            }
            _ => {}
        }
        // SAFETY: Both are different places with at least so many bytes.
        unsafe {
            let copy = self.alloc(new);
            if !copy.is_null() {
                ptr::copy_nonoverlapping(object, copy, layout.size().min(size));
                self.dealloc(object, layout);
            }
            copy
        }
    }
}

fn page_of(object: *mut u8) -> usize {
    (object as usize - address(0) as usize) / PAGE
}

/// The physical address of something if every device can use it: its parts follow each other,
/// below 4 GiB. That is so for all of the heap.
pub fn physical_address(bytes: &[u8]) -> Option<usize> {
    let at = bytes.as_ptr() as usize;
    let end = PHYSMAP_BASE + LOW_FRAMES * PAGE;
    let is_inside = at >= PHYSMAP_BASE && at + bytes.len() <= end;
    is_inside.then(|| virt_to_phys(at))
}

/// Before this, there is no memory at all.
pub fn init() {
    let len = frame_allocator::low_frames();
    let order = (len * size_of::<Info>()).div_ceil(PAGE);
    let order = order.next_power_of_two().ilog2() as usize;
    let first = frame_allocator::take_block(order).expect("memory for the table of the heap");
    let table = address(first as u32).cast::<Info>();
    // SAFETY: The frames are new and large enough. Zeros are an entry that is in no list.
    unsafe { ptr::write_bytes(address(first as u32), 0, PAGE << order) };
    TABLE.store(table, Ordering::Relaxed);
    TABLE_LEN.store(len, Ordering::Relaxed);

    BLOCKS.lock().grow(KEPT_ORDER).expect("memory for the heap");
    let reserve = frame_allocator::keep_reserve();
    crate::println!(
        "Kernel heap: {} MiB at first, and {} MiB that only it can use.",
        KEPT_PAGES * PAGE >> 20,
        reserve * PAGE >> 20
    );
}

#[derive(Clone, Copy)]
pub struct HeapStats {
    pub used_bytes: usize,
    /// In whole pages.
    pub free_bytes: usize,
}

pub fn stats() -> HeapStats {
    let blocks = BLOCKS.lock();
    HeapStats {
        used_bytes: (blocks.pages - blocks.free_pages) * PAGE,
        free_bytes: blocks.free_pages * PAGE,
    }
}

pub fn self_test() {
    let free = || BLOCKS.lock().free_pages;
    // What stays when a class is used for the first time.
    drop(Box::new([0_u8; 24]));
    let before = free();

    // Many sizes at once, each filled with its own number.
    let sizes = [1, 16, 17, 100, 512, 513, 2048, 2049, 4096, 4097, 70_000];
    let mut parts: Vec<Vec<u8>> = Vec::new();
    for round in 0..200 {
        parts.push(alloc::vec![round as u8; sizes[round % sizes.len()]]);
    }
    // Every third one goes, and others take the place.
    for index in (0..200).step_by(3) {
        parts[index] = alloc::vec![index as u8; sizes[(index + 5) % sizes.len()]];
    }
    for (index, part) in parts.iter().enumerate() {
        assert!(part.iter().all(|byte| *byte == index as u8));
    }
    drop(parts);
    // One empty slab stays for each class, and those of the objects that this CPU keeps.
    let classes = CLASSES.iter().enumerate();
    let kept: usize = classes
        .map(|(class, (_, order))| (1 + most_kept(class)) << order)
        .sum();
    assert!(before - free() <= kept, "the heap lost pages");

    for shift in 0..=MAX_ALIGN.ilog2() {
        let layout = Layout::from_size_align(24, 1 << shift).expect("a power of two");
        // SAFETY: The size is not 0, and the object is freed once.
        unsafe {
            let object = HEAP.alloc(layout);
            assert!(!object.is_null() && object as usize % layout.align() == 0);
            HEAP.dealloc(object, layout);
        }
    }
    let mut grown = Vec::new();
    grown.extend(0..100_000_u32);
    grown.truncate(1000);
    grown.shrink_to_fit();
    assert!(grown.iter().copied().eq(0..1000));
    let too_much = Vec::<u8>::new().try_reserve_exact(LOW_FRAMES * PAGE + 1);
    assert!(too_much.is_err());

    // More than there is at first comes from the frames, and goes back.
    let pages = || BLOCKS.lock().pages;
    let before = pages();
    let mut large: Vec<Vec<u8>> = Vec::new();
    for round in 0..24 {
        large.push(alloc::vec![round; 1 << 20]);
    }
    assert!(pages() >= before + 8 * 256, "the heap does not grow");
    assert!((0..24).all(|round| large[round].iter().all(|byte| *byte == round as u8)));
    drop(large);
    assert!(pages() <= before + 2 * CHUNK, "the heap keeps too much");
    crate::println!("Kernel heap self-test passed with slabs and blocks of pages.");
}
