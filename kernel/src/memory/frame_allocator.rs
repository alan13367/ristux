use super::page_cache;
use crate::{multiboot::BootInfo, sync::spinlock::SpinLock};

pub const FRAME_SIZE: usize = 4096;
pub(crate) const MAX_PHYSICAL_MEMORY: usize = 64 * 1024 * 1024 * 1024;
const MAX_FRAMES: usize = MAX_PHYSICAL_MEMORY / FRAME_SIZE;
const BITMAP_WORDS: usize = MAX_FRAMES / 64;
/// Every device can reach the frames before this one, and the heap has only such: those below 4 GiB.
pub const LOW_FRAMES: usize = (4 << 30) / FRAME_SIZE;
const LOW_WORDS: usize = LOW_FRAMES / 64;

unsafe extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
}

static FRAME_ALLOCATOR: SpinLock<FrameAllocator> = SpinLock::new(FrameAllocator::new());

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Frame {
    pub start: usize,
}

#[derive(Clone, Copy)]
pub struct Stats {
    pub total_frames: usize,
    /// Without those that only the heap can have.
    pub free_frames: usize,
}

struct FrameAllocator {
    bitmap: [u64; BITMAP_WORDS],
    max_frame: usize,
    total_frames: usize,
    free_frames: usize,
    /// Those of them below 4 GiB.
    free_low: usize,
    /// How many of these are meant for the heap, with those that it has taken since. 0 until it
    /// has started.
    reserve: usize,
    /// How many the heap has now, and how many it had when it started.
    heap: usize,
    first_heap: usize,
    /// No free frame exists in a word before the first one, nor between `LOW_WORDS` and the second.
    first_free_words: [usize; 2],
    initialized: bool,
}

impl FrameAllocator {
    const fn new() -> Self {
        Self {
            // Zero keeps the bitmap out of the kernel file; `init` fills it.
            bitmap: [0; BITMAP_WORDS],
            max_frame: 0,
            total_frames: 0,
            free_frames: 0,
            free_low: 0,
            reserve: 0,
            heap: 0,
            first_heap: 0,
            first_free_words: [0, LOW_WORDS],
            initialized: false,
        }
    }

    fn init(&mut self, boot_info: &BootInfo) {
        self.bitmap.fill(u64::MAX);
        self.max_frame = 0;
        self.total_frames = 0;
        self.free_frames = 0;
        self.free_low = 0;

        if let Some(memory_map) = boot_info.memory_map() {
            for entry in memory_map {
                let start = entry.base_addr as usize;
                let end = start.saturating_add(entry.length as usize);

                if entry.is_available() {
                    let last = frame_index(align_down(end, FRAME_SIZE)).min(MAX_FRAMES);
                    self.max_frame = self.max_frame.max(last);
                    self.mark_range(start, end, false);
                }
            }
        }

        let mut kernel_phys_end = core::ptr::addr_of!(__kernel_end) as usize;
        if kernel_phys_end >= 0xffffffff80000000 {
            kernel_phys_end -= 0xffffffff80000000;
        }

        let (boot_start, boot_end) = boot_info.range();

        self.mark_range(0, 0x100000, true);
        self.mark_range(0x100000, kernel_phys_end, true);
        self.mark_range(boot_start, boot_end, true);

        for module in boot_info.modules() {
            self.mark_range(module.start as usize, module.end as usize, true);
        }

        if let Some(place) = crate::last_words::reserve(boot_info) {
            self.mark_range(place.start, place.end, true);
        }

        if let Some(framebuffer) = boot_info.framebuffer() {
            let size = framebuffer.pitch as usize * framebuffer.height as usize;
            self.mark_range(
                framebuffer.addr as usize,
                framebuffer.addr as usize + size,
                true,
            );
        }

        self.initialized = true;
    }

    fn allocate(&mut self) -> Option<Frame> {
        if !self.initialized {
            return None;
        }

        // Low ones are left for the heap as long as there are others. Before it starts, the
        // physical map does not exist yet, and only low ones can be used.
        if self.reserve > 0
            && let Some(frame) = self.allocate_in(1)
        {
            return Some(frame);
        }
        if self.free_low <= self.kept() {
            return None;
        }
        self.allocate_in(0)
    }

    /// How many free frames only the heap can have. What it takes comes from its reserve first, so
    /// that programs do not lose memory when it grows. The last part of the reserve always stays
    /// free for it: when the heap needs that, others have to make room.
    fn kept(&self) -> usize {
        const LAST: usize = 4;
        let taken = self.heap.saturating_sub(self.first_heap);
        self.reserve.saturating_sub(taken).max(self.reserve / LAST)
    }

    /// Takes the first free frame below 4 GiB (0) or above (1).
    fn allocate_in(&mut self, half: usize) -> Option<Frame> {
        let end = [LOW_WORDS, BITMAP_WORDS][half].min(words_for_frames(self.max_frame));
        let start = self.first_free_words[half];
        let Some(word) = (start..end).find(|word| self.bitmap[*word] != u64::MAX) else {
            self.first_free_words[half] = end.max(start);
            return None;
        };
        self.first_free_words[half] = word;
        let index = word * 64 + self.bitmap[word].trailing_ones() as usize;
        self.set_used(index);
        Some(Frame {
            start: index * FRAME_SIZE,
        })
    }

    /// Takes frames below 4 GiB that follow each other, those with the highest addresses. Others
    /// are taken from the lowest one on, so both rarely mix.
    fn take_block(&mut self, order: usize) -> Option<usize> {
        let count = 1 << order;
        let end = LOW_FRAMES.min(self.max_frame) / 64;
        let first = if order >= 6 {
            let words = count / 64;
            (0..end / words)
                .rev()
                .map(|block| block * words)
                .find(|word| self.bitmap[*word..word + words].iter().all(|bits| *bits == 0))
                .map(|word| word * 64)
        } else {
            let mask = (1 << count) - 1;
            (0..end).rev().find_map(|word| {
                let bits = self.bitmap[word];
                let fits = |bit: &usize| bits >> bit & mask == 0;
                let bit = (0..64).step_by(count).rev().find(fits)?;
                Some(word * 64 + bit)
            })
        }?;
        for index in first..first + count {
            self.set_used(index);
        }
        self.heap += count;
        Some(first)
    }

    fn allocate_highest(&mut self) -> Option<Frame> {
        let index = (0..self.max_frame)
            .rev()
            .find(|index| self.bitmap[index / 64] & (1 << (index % 64)) == 0)?;
        self.set_used(index);
        Some(Frame {
            start: index * FRAME_SIZE,
        })
    }

    fn free(&mut self, frame: Frame) {
        let index = frame_index(frame.start);
        if index < self.max_frame {
            self.set_free(index);
        }
    }

    fn stats(&self) -> Stats {
        Stats {
            total_frames: self.total_frames,
            free_frames: self.free_frames - self.free_low.min(self.kept()),
        }
    }

    /// Notes that a frame has become free.
    fn count_free(&mut self, index: usize) {
        let word = index / 64;
        let half = usize::from(index >= LOW_FRAMES);
        self.first_free_words[half] = self.first_free_words[half].min(word);
        self.free_frames += 1;
        if index < LOW_FRAMES {
            self.free_low += 1;
        }
    }

    fn mark_range(&mut self, start: usize, end: usize, used: bool) {
        let start = align_down(start, FRAME_SIZE);
        let end = align_up(end, FRAME_SIZE);

        for addr in (start..end).step_by(FRAME_SIZE) {
            let index = frame_index(addr);
            if index >= MAX_FRAMES {
                break;
            }

            if used {
                self.set_used(index);
            } else {
                self.set_available(index);
            }
        }
    }

    fn set_used(&mut self, index: usize) {
        let word = index / 64;
        let bit = index % 64;
        let mask = 1u64 << bit;
        if word < BITMAP_WORDS && self.bitmap[word] & mask == 0 {
            self.bitmap[word] |= mask;
            self.free_frames -= 1;
            if index < LOW_FRAMES {
                self.free_low -= 1;
            }
        }
    }

    fn set_available(&mut self, index: usize) {
        let word = index / 64;
        let bit = index % 64;
        let mask = 1u64 << bit;
        if word < BITMAP_WORDS && self.bitmap[word] & mask != 0 {
            self.bitmap[word] &= !mask;
            self.total_frames += 1;
            self.count_free(index);
        }
    }

    fn set_free(&mut self, index: usize) {
        let word = index / 64;
        let bit = index % 64;
        let mask = 1u64 << bit;
        if word < BITMAP_WORDS && self.bitmap[word] & mask != 0 {
            self.bitmap[word] &= !mask;
            self.count_free(index);
        }
    }
}

pub fn init(boot_info: &BootInfo) {
    let mut allocator = FRAME_ALLOCATOR.lock();
    allocator.init(boot_info);
    let stats = allocator.stats();

    crate::println!(
        "Physical frame allocator: {} total frames, {} free frames",
        stats.total_frames,
        stats.free_frames
    );
}

/// Allocates a frame. If none is left, files in memory that nobody uses make room.
pub fn allocate_frame() -> Option<Frame> {
    const RECLAIMED: usize = 64;

    let allocate = || FRAME_ALLOCATOR.lock().allocate();
    let mut frame = allocate();
    // Another CPU can take what was freed.
    while frame.is_none() && page_cache::reclaim(RECLAIMED) > 0 {
        frame = allocate();
    }
    if let Some(ref f) = frame {
        super::refcount::set(f.start, 1);
    }
    frame
}

/// Allocates the free frame with the highest address.
pub fn allocate_highest_frame() -> Option<Frame> {
    let frame = FRAME_ALLOCATOR.lock().allocate_highest()?;
    super::refcount::set(frame.start, 1);
    Some(frame)
}

/// Takes a power of two of frames below 4 GiB that follow each other, for the heap. The number of
/// the first one is a multiple of how many there are. It can take from the reserve.
///
/// Nothing makes room for it, because the heap can be needed with any lock held. But those
/// who want single frames find none before the reserve is full again, and they make room.
pub fn take_block(order: usize) -> Option<usize> {
    FRAME_ALLOCATOR.lock().take_block(order)
}

/// Gives back what came from `take_block`, or a part of it.
pub fn free_block(first: usize, order: usize) {
    let mut allocator = FRAME_ALLOCATOR.lock();
    for index in first..first + (1 << order) {
        allocator.set_free(index);
    }
    allocator.heap -= 1 << order;
}

/// How many frames there can be below 4 GiB.
pub fn low_frames() -> usize {
    FRAME_ALLOCATOR.lock().max_frame.min(LOW_FRAMES)
}

/// Keeps some of the frames for the heap from now on, and says how many.
pub fn keep_reserve() -> usize {
    const SHARE: usize = 16;
    const LEAST: usize = (32 << 20) / FRAME_SIZE;
    const MOST: usize = (512 << 20) / FRAME_SIZE;

    let mut allocator = FRAME_ALLOCATOR.lock();
    let wanted = (allocator.total_frames / SHARE).clamp(LEAST, MOST);
    allocator.first_heap = allocator.heap;
    allocator.reserve = wanted.min(allocator.free_low / 4).max(1);
    allocator.reserve
}

/// End of the highest usable physical memory.
pub fn physical_limit() -> usize {
    FRAME_ALLOCATOR.lock().max_frame * FRAME_SIZE
}

pub fn free_frame(frame: Frame) {
    FRAME_ALLOCATOR.lock().free(frame);
}

pub fn stats() -> Stats {
    FRAME_ALLOCATOR.lock().stats()
}

#[allow(dead_code)]
pub fn reserve_range(start: usize, end: usize) {
    FRAME_ALLOCATOR.lock().mark_range(start, end, true);
}

pub fn self_test() {
    let before = stats();
    let frame = allocate_frame().expect("physical frame allocation failed");
    crate::println!("Allocated test frame at {:#x}", frame.start);
    free_frame(frame);
    let after = stats();

    if before.free_frames != after.free_frames {
        panic!("frame allocator free count changed during self-test");
    }

    crate::println!("Physical frame allocator self-test passed.");
}

const fn frame_index(addr: usize) -> usize {
    addr / FRAME_SIZE
}

const fn words_for_frames(frames: usize) -> usize {
    frames.div_ceil(64)
}

const fn align_down(value: usize, align: usize) -> usize {
    value & !(align - 1)
}

const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}
