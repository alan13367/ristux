//! Checks the memory of programs.
//!
//! `mem_check` runs all checks, and `mem_check verbose` also shows those that pass.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use core::sync::atomic::{AtomicU32, Ordering};

use alloc::{
    alloc::{Layout, alloc, alloc_zeroed, dealloc, realloc},
    format, vec,
    vec::Vec,
};
use ristux_userland::{
    alloc_impl,
    checks::{Checks, micros, spawn, status_of, wait},
    sys,
};

/// Numbers that look random, but are the same every time.
struct Numbers(u64);

impl Numbers {
    fn next(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }
}

fn heap_end() -> usize {
    sys::brk(0) as usize
}

/// Free memory of the computer in KiB.
fn free_memory() -> usize {
    let fd = sys::open(c"/proc/meminfo".as_ptr().cast(), 0, 0) as i32;
    let mut data = [0; 1024];
    let len = sys::read(fd, &mut data).max(0) as usize;
    let _ = sys::close(fd);
    let text = core::str::from_utf8(&data[..len]).unwrap_or_default();
    text.lines()
        .find_map(|line| line.strip_prefix("MemFree:")?.split_whitespace().next())
        .and_then(|number| number.parse().ok())
        .unwrap_or(0)
}

/// A block filled with a byte, which shows when somebody else writes to it.
struct Block {
    data: Vec<u8>,
    mark: u8,
}

impl Block {
    fn new(size: usize, mark: u8) -> Self {
        Self {
            data: vec![mark; size],
            mark,
        }
    }

    fn is_intact(&self) -> bool {
        self.data.iter().all(|byte| *byte == self.mark)
    }
}

fn check_allocator(checks: &mut Checks) {
    checks.that("the sizes of blocks", alloc_impl::self_check());

    // Blocks of all sizes come and go, and some grow or shrink.
    let mut numbers = Numbers(0x5eed);
    let mut blocks: Vec<Block> = Vec::new();
    let mut is_intact = true;
    let mut churn = |rounds: usize, blocks: &mut Vec<Block>| {
        for _ in 0..rounds {
            let limit = 1 << (4 + numbers.next(14));
            let size = 1 + numbers.next(limit);
            let mark = numbers.next(256) as u8;
            if blocks.len() < 300 {
                blocks.push(Block::new(size, mark));
                continue;
            }
            let index = numbers.next(blocks.len());
            if numbers.next(3) == 0 {
                let block = &mut blocks[index];
                block.data.resize(size, block.mark);
                block.data.shrink_to_fit();
                is_intact &= block.is_intact();
            } else {
                is_intact &= blocks.swap_remove(index).is_intact();
            }
        }
    };
    churn(20_000, &mut blocks);
    let (heap, free) = (heap_end(), free_memory());
    let start = micros();
    churn(100_000, &mut blocks);
    let time = (micros() - start) / 100;
    let (grown, lost) = (heap_end() - heap, free.saturating_sub(free_memory()));
    checks.that(
        &format!("nobody else writes to a block ({time} ns each)"),
        is_intact && blocks.iter().all(Block::is_intact),
    );
    checks.that(
        &format!(
            "the heap stays as it is (grew by {} KiB, {lost} KiB lost)",
            grown / 1024
        ),
        grown <= 1 << 20 && lost <= 4096,
    );
    drop(blocks);

    // More than there is, but never at the same time
    let free = free_memory();
    let is_right = (0..2000).all(|round| {
        let mut data: Vec<u8> = vec![0; 3 << 20];
        let is_zero = data[round * 1000] == 0;
        data[round * 1000] = 1;
        is_zero
    });
    let lost = free.saturating_sub(free_memory());
    checks.that(
        &format!("6 GB in large blocks ({lost} KiB lost)"),
        is_right && lost <= 1024,
    );

    let are_aligned = (0..=16).all(|shift| {
        [1, 100, 5000, 200_000].into_iter().all(|size| {
            let Ok(layout) = Layout::from_size_align(size, 1 << shift) else {
                return false;
            };
            check_aligned(layout)
        })
    });
    checks.that("aligned blocks", are_aligned);
    // SAFETY: the size is not zero.
    let too_big = unsafe { alloc(Layout::from_size_align(1 << 46, 16).unwrap()) };
    checks.that("too much", too_big.is_null());
}

/// Takes, grows, and frees blocks with a layout.
fn check_aligned(layout: Layout) -> bool {
    let is_aligned = |block: *mut u8| !block.is_null() && block.addr() % layout.align() == 0;
    // SAFETY: the sizes are not zero, every access is within the size, and each block
    // is freed once with the layout that it has then.
    unsafe {
        let first = alloc(layout);
        let second = alloc_zeroed(layout);
        if !is_aligned(first) || !is_aligned(second) {
            return false;
        }
        let last = layout.size() - 1;
        let is_zero = *second == 0 && *second.add(last) == 0;
        first.write_bytes(7, layout.size());
        let first = realloc(first, layout, layout.size() * 3);
        if !is_aligned(first) {
            return false;
        }
        let is_kept = *first == 7 && *first.add(last) == 7;
        let bigger = Layout::from_size_align_unchecked(layout.size() * 3, layout.align());
        dealloc(first, bigger);
        dealloc(second, layout);
        is_zero && is_kept
    }
}

const READ: i32 = 1;
const WRITE: i32 = 2;
const EXECUTE: i32 = 4;
const SHARED: i32 = 1;
const PRIVATE: i32 = 2;
const FIXED: i32 = 0x10;
const ANONYMOUS: i32 = 0x20;
const PAGE: usize = 4096;
const SIGSEGV: i32 = 11;
const EINVAL: isize = -22;
const ENOMEM: isize = -12;

fn map(addr: usize, len: usize, rights: i32, flags: i32) -> isize {
    sys::mmap(addr, len, rights, flags | ANONYMOUS, -1, 0)
}

fn map_private(len: usize) -> usize {
    map(0, len, READ | WRITE, PRIVATE) as usize
}

/// How a child ends that uses an address: 0, or the number of the signal.
fn use_address(addr: usize, writes: bool) -> i32 {
    status_of(|| {
        let pointer = addr as *mut u8;
        // SAFETY: this may fault, which ends only the child.
        unsafe {
            if writes {
                pointer.write_volatile(1);
            } else {
                pointer.read_volatile();
            }
        }
        0
    })
}

fn put(addr: usize, value: u8) {
    // SAFETY: the callers pass memory that they have mapped.
    unsafe { (addr as *mut u8).write_volatile(value) }
}

fn get(addr: usize) -> u8 {
    // SAFETY: as in `put`.
    unsafe { (addr as *const u8).read_volatile() }
}

fn check_mappings(checks: &mut Checks) {
    let area = map_private(6 * PAGE);
    for index in 0..6 {
        put(area + index * PAGE, index as u8 + 1);
    }
    // A hole in the middle, and other rights next to it
    checks.is("a hole", sys::munmap(area + 2 * PAGE, PAGE), 0);
    checks.is("again", sys::munmap(area + 2 * PAGE, PAGE), 0);
    checks.is(
        "only reading",
        sys::mprotect(area + 4 * PAGE, PAGE, READ),
        0,
    );
    let is_kept = [0, 1, 3, 4, 5]
        .into_iter()
        .all(|index| get(area + index * PAGE) == index as u8 + 1);
    checks.that("the rest stays", is_kept);
    checks.is(
        "the hole",
        use_address(area + 2 * PAGE, false) as isize,
        SIGSEGV as isize,
    );
    checks.is(
        "writing",
        use_address(area + 4 * PAGE, true) as isize,
        SIGSEGV as isize,
    );
    checks.is("reading", use_address(area + 4 * PAGE, false) as isize, 0);
    checks.is("next to it", use_address(area + 5 * PAGE, true) as isize, 0);
    checks.is(
        "rights with a hole",
        sys::mprotect(area, 6 * PAGE, READ),
        ENOMEM,
    );
    let filled = map(area + 2 * PAGE, PAGE, READ | WRITE, PRIVATE | FIXED);
    checks.that("fill the hole", filled as usize == area + 2 * PAGE);
    checks.that(
        "with zeros",
        get(area + 2 * PAGE) == 0 && get(area + 3 * PAGE) == 4,
    );
    let _ = map(area, 6 * PAGE, READ | WRITE, PRIVATE | FIXED);
    checks.that(
        "replace all",
        (0..6).all(|index| get(area + index * PAGE) == 0),
    );
    let near = map(area, PAGE, READ, PRIVATE) as usize;
    checks.that("a taken address is only a hint", near != area && near > 0);
    let _ = sys::munmap(area, 6 * PAGE);
    let again = map(area, PAGE, READ, PRIVATE) as usize;
    checks.that("a free one is used", again == area);
    let _ = sys::munmap(near, PAGE);
    let _ = sys::munmap(again, PAGE);

    checks.is("no length", map(0, 0, READ, PRIVATE), EINVAL);
    checks.is(
        "a crooked address",
        map(area + 1, PAGE, READ, PRIVATE | FIXED),
        EINVAL,
    );
    checks.is(
        "the address 0",
        use_address(0, false) as isize,
        SIGSEGV as isize,
    );
    checks.is(
        "memory of the kernel",
        use_address(0xffff_8000_0000_1000, false) as isize,
        SIGSEGV as isize,
    );
    let code = map_private(PAGE);
    // SAFETY: the page is ours. The code is `mov eax, 42; ret`.
    let answer = unsafe {
        (code as *mut [u8; 6]).write([0xb8, 42, 0, 0, 0, 0xc3]);
        let run = core::mem::transmute::<usize, extern "C" fn() -> i32>(code);
        let status = status_of(|| run());
        checks.is("data cannot run", status as isize, SIGSEGV as isize);
        let _ = sys::mprotect(code, PAGE, READ | EXECUTE);
        run()
    };
    checks.is("code can", answer as isize, 42);
    let _ = sys::munmap(code, PAGE);
}

fn check_amounts(checks: &mut Checks) {
    let free = free_memory();
    let huge = map(0, 1 << 44, 0, PRIVATE);
    checks.that("16 TiB of addresses", huge > 0);
    let _ = sys::mprotect(huge as usize + (1 << 43), PAGE, READ | WRITE);
    put(huge as usize + (1 << 43), 1);
    let _ = sys::munmap(huge as usize, 1 << 44);
    checks.is(
        "16 TiB of memory",
        map(0, 1 << 44, READ | WRITE, PRIVATE),
        ENOMEM,
    );
    let lost = free.saturating_sub(free_memory());
    checks.that(&format!("nothing is lost ({lost} KiB)"), lost < 512);

    // A heap of more than the 128 MiB that there were once, used here and there
    let end = heap_end();
    let new_end = end + (700 << 20);
    checks.that("a big heap", sys::brk(new_end) as usize == new_end);
    let places = (0..700).map(|index| end.next_multiple_of(PAGE) + (index << 20));
    places.clone().for_each(|addr| put(addr, 7));
    checks.that("is usable", places.clone().all(|addr| get(addr) == 7));
    let _ = sys::brk(end);
    let _ = sys::brk(new_end);
    checks.that(
        "and empty when it grows again",
        places.clone().all(|addr| get(addr) == 0),
    );
    let _ = sys::brk(end);
    checks.is(
        "after the heap",
        use_address(end + 2 * PAGE, false) as isize,
        SIGSEGV as isize,
    );

    // Many mappings that cannot be joined
    let area = map_private(4000 * PAGE);
    let start = micros();
    let is_right = (0..4000)
        .step_by(2)
        .all(|index| sys::mprotect(area + index * PAGE, PAGE, READ) == 0);
    let time = (micros() - start) / 2000;
    checks.that(
        &format!("2000 changes of rights ({time} us each)"),
        is_right && time < 500,
    );
    let _ = sys::munmap(area, 4000 * PAGE);

    // The stack grows by itself, but not for ever.
    let deep = |bytes: usize| status_of(|| use_stack(bytes));
    checks.is("a deep stack", deep(12 << 20) as isize, 0);
    checks.is("too deep", deep(20 << 20) as isize, SIGSEGV as isize);
}

#[inline(never)]
fn use_stack(bytes: usize) -> i32 {
    let block = core::hint::black_box([1u8; 4096]);
    if bytes <= block.len() {
        return 0;
    }
    use_stack(bytes - block.len()) + i32::from(core::hint::black_box(&block)[5]) - 1
}

fn check_sharing(checks: &mut Checks) {
    let own = map_private(PAGE);
    let shared = map(0, 3 * PAGE, READ | WRITE, SHARED) as usize;
    put(own, 1);
    put(shared, 1);
    let status = status_of(|| {
        let saw = get(own) == 1 && get(shared) == 1;
        put(own, 2);
        put(shared, 2);
        // Nobody has used this page before.
        put(shared + 2 * PAGE, 3);
        i32::from(!saw)
    });
    checks.is("a child sees both", status as isize, 0);
    checks.that("a copy is a copy", get(own) == 1);
    checks.that("shared is shared", get(shared) == 2);
    checks.that("also what is new", get(shared + 2 * PAGE) == 3);
    let _ = sys::munmap(shared + PAGE, PAGE);
    checks.that(
        "with a hole",
        get(shared) == 2 && get(shared + 2 * PAGE) == 3,
    );

    // Two programs that wait for each other in shared memory
    // SAFETY: the page stays mapped, and is only used through atomics from here on.
    let turn = unsafe { AtomicU32::from_ptr((shared + 2 * PAGE) as *mut u32) };
    turn.store(0, Ordering::SeqCst);
    let take_turns = |own: u32| {
        for _ in 0..2000 {
            while turn.load(Ordering::SeqCst) != own {
                let _ = sys::futex(turn.as_ptr(), 0, 1 - own as i32, core::ptr::null());
            }
            turn.store(1 - own, Ordering::SeqCst);
            let _ = sys::futex(turn.as_ptr(), 1, 1, core::ptr::null());
        }
        0
    };
    let start = micros();
    let child = spawn(|| take_turns(1));
    take_turns(0);
    let is_right = wait(child, 0).1 == 0;
    let time = (micros() - start) / 2000;
    checks.that(
        &format!("taking turns ({time} us each)"),
        is_right && time < 2000,
    );

    // Everybody gets the memory back when all are gone.
    let free = free_memory();
    for _ in 0..50 {
        let area = map(0, 256 * PAGE, READ | WRITE, SHARED) as usize;
        let _ = status_of(|| {
            (0..256).for_each(|index| put(area + index * PAGE, 1));
            0
        });
        let _ = sys::munmap(area, 256 * PAGE);
    }
    let lost = free.saturating_sub(free_memory());
    checks.that(
        &format!("50 MiB of shared memory ({lost} KiB lost)"),
        lost < 1024,
    );

    // Children that write while the parent does
    let area = map_private(64 * PAGE);
    let is_right = (0..40).all(|round| {
        (0..64).for_each(|index| put(area + index * PAGE, round));
        let child = spawn(|| {
            let saw = (0..64).all(|index| get(area + index * PAGE) == round);
            (0..64).for_each(|index| put(area + index * PAGE, 200));
            i32::from(!saw || (0..64).any(|index| get(area + index * PAGE) != 200))
        });
        (0..64).for_each(|index| put(area + index * PAGE, 100 + round));
        let is_kept = (0..64).all(|index| get(area + index * PAGE) == 100 + round);
        wait(child, 0).1 == 0 && is_kept
    });
    // The parent writes before the child looks, and the child must not see that.
    checks.that("copies while both write", is_right);
    let _ = sys::munmap(area, 64 * PAGE);
    let _ = sys::munmap(own, PAGE);
    let _ = sys::munmap(shared, 3 * PAGE);
}

fn main(args: &[&[u8]]) -> i32 {
    let is_verbose = args.get(1) == Some(&b"verbose".as_slice());
    let mut checks = Checks::new("mem_check", is_verbose);
    for check in [
        check_allocator,
        check_mappings,
        check_amounts,
        check_sharing,
    ] {
        check(&mut checks);
    }
    checks.finish()
}

ristux_userland::program_main!(main);
