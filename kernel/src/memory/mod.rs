pub mod address_space;
pub mod block;
pub mod frame_allocator;
pub mod heap;
pub mod page;
pub mod page_cache;
pub mod paging;
pub mod refcount;
pub mod uaccess;

use crate::multiboot::BootInfo;

#[derive(Clone, Copy)]
pub struct MemoryStats {
    pub frames: frame_allocator::Stats,
    pub heap: heap::HeapStats,
    pub cache: page_cache::Stats,
}

pub fn init(boot_info: &BootInfo) {
    frame_allocator::init(boot_info);
    paging::init_physmap(frame_allocator::physical_limit());
    frame_allocator::self_test();
    paging::init();
    heap::init();
    refcount::init();
    refcount::self_test();
    heap::self_test();
    crate::sync::spinlock::self_test();
    page_cache::self_test();
    address_space::self_test();
}

pub fn stats() -> MemoryStats {
    MemoryStats {
        frames: frame_allocator::stats(),
        heap: heap::stats(),
        cache: page_cache::stats(),
    }
}

/// How many pages something that is not a program can take. A part always stays for programs.
pub fn spare_pages() -> usize {
    const KEPT_SHARE: usize = 16;

    let frames = frame_allocator::stats();
    let cache = page_cache::stats();
    // Files in memory make room when somebody needs it.
    let available = frames.free_frames + cache.pages.saturating_sub(cache.dirty);
    available.saturating_sub(frames.total_frames / KEPT_SHARE)
}
