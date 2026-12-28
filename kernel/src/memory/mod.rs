pub mod address_space;
pub mod block;
/// What the compiler calls for copying and comparing. Programs have the same.
#[path = "../../../toolchain/rust-overlay/libc/src/unix/ristux/bytes.rs"]
mod bytes;
#[cfg(debug_assertions)]
#[path = "../../../toolchain/rust-overlay/probe/bytes_check.rs"]
mod bytes_check;
pub mod frame_allocator;
pub mod heap;
pub mod page;
pub mod page_cache;
pub mod paging;
pub mod refcount;
pub mod scratch;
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
    #[cfg(debug_assertions)]
    {
        let [mut area, mut source, mut expected] = [(); 3].map(|()| alloc::vec![0; bytes_check::ROOM]);
        bytes_check::check(&mut area, &mut source, &mut expected).expect("the functions for memory");
    }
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
