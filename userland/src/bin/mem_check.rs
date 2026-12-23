//! Checks the memory of programs.
//!
//! `mem_check` runs all checks, and `mem_check verbose` also shows those that pass.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{
    alloc::{Layout, alloc, alloc_zeroed, dealloc, realloc},
    format, vec,
    vec::Vec,
};
use ristux_userland::{
    alloc_impl,
    checks::{Checks, micros},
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

fn main(args: &[&[u8]]) -> i32 {
    let is_verbose = args.get(1) == Some(&b"verbose".as_slice());
    let mut checks = Checks::new("mem_check", is_verbose);
    check_allocator(&mut checks);
    checks.finish()
}

ristux_userland::program_main!(main);
