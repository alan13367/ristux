//! Checks the memory of programs.
//!
//! `mem_check` runs all checks, and `mem_check verbose` also shows those that pass.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use core::{
    ops::Range,
    sync::atomic::{AtomicU32, Ordering},
};

use alloc::{
    alloc::{Layout, alloc, alloc_zeroed, dealloc, realloc},
    format, vec,
    vec::Vec,
};
use ristux_userland::{
    alloc_impl,
    checks::{
        Checks, exited, free_memory, memory_info, micros, pipe, sleep, spawn, status_of, wait,
    },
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
const SIGKILL: i32 = 9;
const SIGSEGV: i32 = 11;
const EFAULT: isize = -14;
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

/// Flags, rights, and advice, as Linux has them.
fn check_requests(checks: &mut Checks) {
    const EEXIST: isize = -17;
    const STACK: i32 = 0x2_0000;
    const NO_RESERVE: i32 = 0x4000;
    const NEW: i32 = 0x10_0000;
    const DONT_NEED: i32 = 4;
    const REMOVE: i32 = 9;
    let area = map(0, 4 * PAGE, READ | WRITE, PRIVATE | STACK | NO_RESERVE);
    checks.that("flags that are hints", area > 0);
    let area = area as usize;
    checks.is("neither private nor shared", map(0, PAGE, READ, 0), EINVAL);
    checks.is(
        "writable and executable",
        map(0, PAGE, READ | WRITE | EXECUTE, PRIVATE),
        EINVAL,
    );
    put(area + PAGE, 5);
    checks.is(
        "a new mapping where one is",
        map(area + PAGE, PAGE, READ, PRIVATE | NEW),
        EEXIST,
    );
    checks.is("it is kept", get(area + PAGE) as isize, 5);
    let _ = sys::munmap(area + PAGE, PAGE);
    checks.is(
        "a new mapping where none is",
        map(area + PAGE, PAGE, READ | WRITE, PRIVATE | NEW),
        (area + PAGE) as isize,
    );
    for index in 0..4 {
        put(area + index * PAGE, 7);
    }
    checks.is(
        "give memory back",
        sys::madvise(area + PAGE, 2 * PAGE, DONT_NEED),
        0,
    );
    let found = [0, 1, 2, 3].map(|index| get(area + index * PAGE));
    checks.that("only that is zero", found == [7, 0, 0, 7]);
    let status = status_of(|| {
        let _ = sys::madvise(area, PAGE, DONT_NEED);
        i32::from(get(area) != 0)
    });
    checks.is("in a child", status as isize, 0);
    checks.is("not in the parent", get(area) as isize, 7);
    checks.is("unknown advice", sys::madvise(area, PAGE, REMOVE), EINVAL);
    let _ = sys::munmap(area + 3 * PAGE, PAGE);
    checks.is(
        "advice for a hole",
        sys::madvise(area, 4 * PAGE, DONT_NEED),
        ENOMEM,
    );
    let _ = sys::munmap(area, 3 * PAGE);
}

fn check_mappings(checks: &mut Checks) {
    let area = map_private(6 * PAGE);
    for index in 0..6 {
        put(area + index * PAGE, index as u8 + 1);
    }
    // The kernel must not do for a program what that cannot do itself.
    let mut ends = [0; 2];
    let _ = sys::pipe(ends.as_mut_ptr());
    let write = |addr: usize| {
        // SAFETY: The kernel only looks at this memory.
        sys::write(ends[1], unsafe {
            core::slice::from_raw_parts(addr as *const u8, 1)
        })
    };
    let read = |addr: usize| {
        let _ = sys::write(ends[1], b"x");
        // SAFETY: Nobody else uses this page.
        let place = unsafe { core::slice::from_raw_parts_mut(addr as *mut u8, 1) };
        let result = sys::read(ends[0], place);
        if result < 0 {
            let _ = sys::read(ends[0], &mut [0]);
        }
        result
    };
    let _ = sys::mprotect(area, PAGE, 0);
    checks.is("give away a page without rights", write(area), EFAULT);
    checks.is("fill it", read(area), EFAULT);
    checks.is(
        "use it",
        use_address(area, false) as isize,
        SIGSEGV as isize,
    );
    let _ = sys::mprotect(area, PAGE, READ);
    checks.is("it is as before", get(area) as isize, 1);
    checks.is("fill one that is only for reading", read(area), EFAULT);
    checks.is("give that away", write(area), 1);
    let _ = sys::read(ends[0], &mut [0]);
    let _ = sys::mprotect(area, PAGE, READ | WRITE);
    let status = status_of(|| i32::from(read(area) != 1 || get(area) != b'x'));
    checks.is("fill one that a child shares", status as isize, 0);
    checks.is("only for the child", get(area) as isize, 1);
    checks.is("outside of everything", write(1 << 46), EFAULT);
    let _ = (sys::close(ends[0]), sys::close(ends[1]));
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

const READ_WRITE: i32 = 2;
const CREATE: i32 = 0o100;
const TRUNCATE: i32 = 0o1000;
const SIGBUS: i32 = 7;
const HOLE: i32 = 3;
const ETXTBSY: isize = -26;
const FILE_STEP: usize = 97;

fn with_path<T>(path: &str, f: impl FnOnce(*const u8) -> T) -> T {
    f(format!("{path}\0").as_ptr())
}

fn open(path: &str, flags: i32) -> i32 {
    with_path(path, |path| sys::open(path, flags, 0o755)) as i32
}

fn unlink(path: &str) {
    let _ = with_path(path, sys::unlink);
}

fn write_at(fd: i32, data: &[u8], offset: usize) -> bool {
    let mut done = 0;
    while done < data.len() {
        let count = sys::pwrite64(fd, &data[done..], (offset + done) as i64);
        if count <= 0 {
            return false;
        }
        done += count as usize;
    }
    true
}

fn read_at(fd: i32, offset: usize, len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    let mut done = 0;
    while done < len {
        let count = sys::pread64(fd, &mut data[done..], (offset + done) as i64);
        if count <= 0 {
            break;
        }
        done += count as usize;
    }
    data.truncate(done);
    data
}

fn map_file(fd: i32, len: usize, rights: i32, flags: i32) -> usize {
    sys::mmap(0, len, rights, flags, fd, 0) as usize
}

/// A copy of mapped memory.
fn bytes(addr: usize, len: usize) -> Vec<u8> {
    (addr..addr + len).map(get).collect()
}

fn check_files(checks: &mut Checks) {
    for place in ["/root", "/tmp"] {
        checks.place = place;
        let path = format!("{place}/mem_check.data");
        check_file(checks, &path);
        check_room(checks, &path);
        check_random_changes(checks, &path);
        check_file_futex(checks, &path);
        let block = map(0, 2 * PAGE, READ | WRITE, PRIVATE) as usize;
        let fd = open(&path, READ_WRITE | CREATE | TRUNCATE);
        checks.that("write", write_at(fd, &[1; PAGE], 0));
        let private = map_file(fd, PAGE, READ | WRITE, PRIVATE);
        let shared = map_file(fd, PAGE, READ | WRITE, SHARED);
        put(private, 2);
        put(shared + 1, 3);
        let _ = sys::madvise(private, PAGE, 4);
        let _ = sys::madvise(shared, PAGE, 4);
        checks.that(
            "files are as before after giving memory back",
            [get(private), get(private + 1), get(shared + 1)] == [1, 3, 3],
        );
        let _ = (sys::munmap(private, PAGE), sys::munmap(shared, PAGE));
        let _ = sys::close(fd);
        checks.is("msync of memory", sys::msync(block, 2 * PAGE, 4), 0);
        let _ = sys::munmap(block + PAGE, PAGE);
        checks.is("msync of a hole", sys::msync(block, 2 * PAGE, 4), ENOMEM);
        check_writers(checks, &path);
        check_programs(checks, place);
    }
    checks.place = "";
    check_shortage(checks, "/root/mem_check.data");
}

fn check_file(checks: &mut Checks, path: &str) {
    let fd = open(path, READ_WRITE | CREATE | TRUNCATE);
    let content: Vec<u8> = (0..3 * PAGE + 100).map(|index| (index / 7) as u8).collect();
    checks.that("write a file", write_at(fd, &content, 0));
    let shared = map_file(fd, 6 * PAGE, READ | WRITE, SHARED);
    let private = map_file(fd, 6 * PAGE, READ | WRITE, PRIVATE);
    let is_same = |addr| bytes(addr, content.len()) == content;
    checks.that("map it", is_same(shared) && is_same(private));
    checks.is("zeros after the end", get(shared + content.len()).into(), 0);
    let status = use_address(shared + 4 * PAGE, false);
    checks.is("a page after the end", status as isize, SIGBUS as isize);

    let _ = write_at(fd, b"written", 5000);
    checks.that("write to it", bytes(shared + 5000, 7) == b"written");
    put(shared + 9000, 201);
    checks.that("change the memory", read_at(fd, 9000, 1) == [201]);
    put(private + 9001, 202);
    let kept = content[9001];
    checks.that("change a copy", read_at(fd, 9001, 1) == [kept]);
    checks.that("that has both", get(private + 9000) == 201);
    // Another program that opens the file itself
    let status = status_of(|| {
        let fd = open(path, READ_WRITE);
        let own = map_file(fd, PAGE, READ | WRITE, SHARED);
        put(own + 1, 99);
        i32::from(own == shared)
    });
    checks.that(
        "another program",
        status == exited(0) && get(shared + 1) == 99,
    );
    let status = status_of(|| {
        put(shared + 2, 98);
        put(private + 2, 97);
        0
    });
    checks.that("a child", status == 0 && get(shared + 2) == 98);
    checks.that("has its own copy", get(private + 2) == 98);
    checks.is("save it", sys::fsync(fd), 0);
    put(shared + 3, 96);
    checks.that("and go on", read_at(fd, 3, 1) == [96]);

    // Less, and more again
    put(private + 2 * PAGE + 1, 1);
    put(shared + 3 * PAGE + 200, 55);
    let _ = sys::ftruncate(fd, (PAGE + 10) as i64);
    checks.that("the last page is cut", get(shared + PAGE + 10) == 0);
    let gone = |addr: usize| use_address(addr + 2 * PAGE + 1, false);
    checks.is("the rest is gone", gone(shared) as isize, SIGBUS as isize);
    checks.is("also copies", gone(private) as isize, SIGBUS as isize);
    let _ = sys::ftruncate(fd, 5 * PAGE as i64);
    let is_zero = |addr| {
        bytes(addr + PAGE + 10, 4 * PAGE - 10)
            .iter()
            .all(|byte| *byte == 0)
    };
    checks.that("zeros when it grows", is_zero(shared) && is_zero(private));
    put(shared + 4 * PAGE, 9);
    checks.that("that can be used", read_at(fd, 4 * PAGE, 1) == [9]);
    let _ = sys::fallocate(fd, HOLE, 3, 5000);
    let is_hole = (3..5003).all(|index| get(shared + index) == 0);
    checks.that("a hole", is_hole && get(shared + 2) == 98);

    // Without a name and without a descriptor, it is still there.
    unlink(path);
    let _ = sys::close(fd);
    put(shared + 2 * PAGE, 77);
    checks.that("a deleted file", get(shared) == content[0]);
    let _ = sys::munmap(shared, 6 * PAGE);
    let _ = sys::munmap(private, 6 * PAGE);
    let fd = open(path, READ_WRITE | CREATE | TRUNCATE);
    let _ = sys::ftruncate(fd, 5 * PAGE as i64);
    let is_empty = read_at(fd, 0, 5 * PAGE).iter().all(|byte| *byte == 0);
    checks.that("a new one is empty", is_empty);

    let read_only = open(path, 0);
    let denied = sys::mmap(0, PAGE, READ | WRITE, SHARED, read_only, 0);
    checks.is("without the right to write", denied, -13);
    let addr = map_file(read_only, PAGE, READ, SHARED);
    checks.is("nor later", sys::mprotect(addr, PAGE, READ | WRITE), -13);
    let _ = (sys::munmap(addr, PAGE), sys::close(read_only));
    let directory = open("/root", 0);
    let denied = sys::mmap(0, PAGE, READ, PRIVATE, directory, 0);
    checks.is("a directory", denied, -19);
    let _ = (sys::close(directory), sys::close(fd));
    unlink(path);
}

/// Changes a file in all ways at random, and compares it with a simple list of bytes.
/// How many of these pages are there.
fn count_present(addr: usize, pages: usize) -> usize {
    let mut present = vec![0; pages];
    let _ = sys::mincore(addr, pages * PAGE, &mut present);
    present.iter().filter(|page| **page & 1 != 0).count()
}

/// Programs often have room for more than there is to read.
fn check_room(checks: &mut Checks, path: &str) {
    let fd = open(path, READ_WRITE | CREATE | TRUNCATE);
    let data: Vec<u8> = (0..2 * PAGE + 100).map(file_byte).collect();
    checks.that("write", write_at(fd, &data, 0));
    let area = map_private(16 * PAGE);
    // SAFETY: The kernel says so when a part of it cannot be used.
    let room = |page: usize, len: usize| unsafe {
        core::slice::from_raw_parts_mut((area + page * PAGE) as *mut u8, len)
    };
    let last = 2 * PAGE as i64;
    checks.is("a little", sys::pread64(fd, room(0, 16 * PAGE), last), 100);
    checks.is("needs one page", count_present(area, 16) as isize, 1);
    checks.that("the right bytes", bytes(area, 100) == data[2 * PAGE..]);
    let all = data.len() as isize;
    checks.is("everything", sys::read(fd, room(4, 12 * PAGE)), all);
    checks.is("needs three more", count_present(area, 16) as isize, 4);
    checks.that("all bytes", bytes(area + 4 * PAGE, data.len()) == data);
    let _ = sys::lseek(fd, 0, 0);
    let is_own = || {
        let count = sys::read(fd, room(4, 12 * PAGE));
        let zeros = sys::pread64(fd, room(5, 12 * PAGE), last);
        i32::from(count != all || zeros != 100 || get(area + 5 * PAGE) != data[2 * PAGE])
    };
    checks.is("a child gets its own", status_of(is_own) as isize, 0);
    checks.that("not the parent", bytes(area + 4 * PAGE, data.len()) == data);

    // What the program has no memory for is still there afterwards.
    let _ = sys::munmap(area + 8 * PAGE, 8 * PAGE);
    let _ = sys::lseek(fd, 0, 0);
    checks.is("no memory", sys::read(fd, room(9, PAGE)), EFAULT);
    checks.is("a lot of it", sys::read(fd, room(9, 6 * PAGE)), EFAULT);
    checks.is("the place is kept", sys::lseek(fd, 0, 1), 0);
    checks.is("at a place", sys::pread64(fd, room(9, 6 * PAGE), 5), EFAULT);
    checks.is("enough for all", sys::read(fd, room(4, 6 * PAGE)), all);
    let _ = sys::mprotect(area, PAGE, READ);
    checks.is(
        "only for reading",
        sys::pread64(fd, room(0, 2 * PAGE), 0),
        EFAULT,
    );
    let _ = sys::close(fd);

    let directory = open("/", 0);
    let list = |page: usize| sys::getdents64(directory, room(page, 6 * PAGE));
    checks.is("a directory", list(9), EFAULT);
    let whole = list(1);
    checks.that("from its start", whole > 0);
    let _ = sys::lseek(directory, 0, 0);
    checks.is("the same again", list(1), whole);
    let _ = sys::close(directory);

    let mut ends = [0; 2];
    let _ = sys::pipe(ends.as_mut_ptr());
    let _ = sys::write(ends[1], b"kept");
    checks.is("a pipe", sys::read(ends[0], room(9, 6 * PAGE)), EFAULT);
    checks.is("it keeps it", sys::read(ends[0], room(1, 6 * PAGE)), 4);
    let _ = (sys::close(ends[0]), sys::close(ends[1]));
    let _ = sys::munmap(area, 8 * PAGE);
}

fn check_random_changes(checks: &mut Checks, path: &str) {
    const PAGES: usize = 40;
    const LIMIT: usize = PAGES * PAGE;
    let fd = open(path, READ_WRITE | CREATE | TRUNCATE);
    let shared = map_file(fd, LIMIT, READ | WRITE, SHARED);
    let mut model: Vec<u8> = Vec::new();
    let mut numbers = Numbers(0xf11e);
    let mut wrong = None;
    for round in 0..3000 {
        let kind = numbers.next(20);
        let start = numbers.next(LIMIT - 1);
        let most = 1 << (1 + numbers.next(16));
        let len = 1 + numbers.next(most.min(LIMIT - start));
        let mark = 1 + numbers.next(255) as u8;
        let end = (start + len).min(model.len());
        let is_right = match kind {
            0..4 => {
                model.resize(model.len().max(start + len), 0);
                model[start..start + len].fill(mark);
                write_at(fd, &vec![mark; len], start)
            }
            4..8 if start < end => {
                (start..end).for_each(|index| put(shared + index, mark));
                model[start..end].fill(mark);
                true
            }
            8..12 => read_at(fd, start, len) == model.get(start..end).unwrap_or_default(),
            12..16 if start < end => bytes(shared + start, end - start) == model[start..end],
            16 => {
                model.resize(start, 0);
                sys::ftruncate(fd, start as i64) == 0
            }
            17 if start < end => {
                model[start..end].fill(0);
                sys::fallocate(fd, HOLE, start as i64, len as i64) == 0
            }
            18 => sys::fsync(fd) == 0,
            // Behind the end, but still in the last page: nobody may ever see it.
            19 if model.len() % PAGE != 0 => {
                put(shared + model.len(), mark);
                true
            }
            _ => true,
        };
        if !is_right {
            wrong = Some((round, kind));
            break;
        }
    }
    checks.that(
        &format!("3000 random changes {wrong:?}"),
        wrong.is_none() && read_at(fd, 0, LIMIT) == model,
    );
    let _ = sys::munmap(shared, LIMIT);
    let _ = sys::fsync(fd);
    checks.that("the same afterwards", read_at(fd, 0, LIMIT) == model);
    let _ = sys::close(fd);
    unlink(path);
}

/// Two programs wait for each other in a file that each of them has mapped itself.
fn check_file_futex(checks: &mut Checks, path: &str) {
    let fd = open(path, READ_WRITE | CREATE | TRUNCATE);
    let _ = sys::ftruncate(fd, 2 * PAGE as i64);
    let take_turns = |own: u32| {
        let area = map_file(fd, 2 * PAGE, READ | WRITE, SHARED);
        // SAFETY: the mapping stays, and is only used through atomics.
        let turn = unsafe { AtomicU32::from_ptr((area + PAGE) as *mut u32) };
        for _ in 0..500 {
            while turn.load(Ordering::SeqCst) != own {
                let _ = sys::futex(turn.as_ptr(), 0, 1 - own as i32, core::ptr::null());
            }
            turn.store(1 - own, Ordering::SeqCst);
            let _ = sys::futex(turn.as_ptr(), 1, 1, core::ptr::null());
        }
        0
    };
    let child = spawn(|| take_turns(1));
    let is_right = take_turns(0) == 0 && wait(child, 0).1 == 0;
    checks.that("taking turns", is_right);
    let _ = sys::close(fd);
    unlink(path);
}

/// Several programs change their own parts of the same pages, while they are saved.
fn check_writers(checks: &mut Checks, path: &str) {
    const PAGES: usize = 16;
    const ROUNDS: usize = 150;
    let fd = open(path, READ_WRITE | CREATE | TRUNCATE);
    let _ = sys::ftruncate(fd, (PAGES * PAGE) as i64);
    let run = |own: usize| {
        let area = map_file(fd, PAGES * PAGE, READ | WRITE, SHARED);
        let mut is_right = true;
        for round in 1..=ROUNDS {
            for page in 0..PAGES {
                let position = page * PAGE + own * 100;
                is_right &= get(area + position) == (round - 1) as u8;
                if round % 2 == 0 {
                    put(area + position, round as u8);
                } else {
                    is_right &= write_at(fd, &[round as u8], position);
                }
            }
            if round % 10 == own {
                is_right &= sys::fsync(fd) == 0;
            }
        }
        i32::from(!is_right)
    };
    let children: Vec<isize> = (0..4).map(|own| spawn(|| run(own))).collect();
    let is_right = children
        .into_iter()
        .fold(true, |is_right, child| wait(child, 0).1 == 0 && is_right);
    let data = read_at(fd, 0, PAGES * PAGE);
    let is_complete =
        (0..PAGES * 4).all(|index| data[index / 4 * PAGE + index % 4 * 100] == ROUNDS as u8);
    checks.that("four programs at once", is_right && is_complete);
    let _ = sys::close(fd);
    unlink(path);
}

/// Runs a program with one argument.
fn run(path: &str, argument: &str) -> i32 {
    let (path, argument) = (format!("{path}\0"), format!("{argument}\0"));
    status_of(|| {
        let args = [path.as_ptr(), argument.as_ptr(), core::ptr::null()];
        let env = [core::ptr::null()];
        exited(0) - sys::execve(path.as_ptr(), args.as_ptr(), env.as_ptr()) as i32
    })
}

const PLACES: &str = "/tmp/mem_check.places";

/// Writes down where the stack, a mapping, and the heap of this program are.
fn save_places() -> bool {
    let local = 0;
    let stack = &raw const local as usize;
    let area = map_file(-1, PAGE, READ | WRITE, PRIVATE | ANONYMOUS);
    let heap = sys::brk(0) as usize;
    let places: Vec<u8> = [stack, area, heap]
        .into_iter()
        .flat_map(usize::to_ne_bytes)
        .collect();
    let fd = open(PLACES, READ_WRITE | CREATE | TRUNCATE);
    write_at(fd, &places, 0)
}

/// Nobody can guess where the parts of a program are.
fn check_places(checks: &mut Checks) {
    let mut seen: [Vec<usize>; 3] = Default::default();
    for _ in 0..8 {
        checks.is(
            "a program that says where it is",
            run("/bin/mem_check", "places") as isize,
            0,
        );
        let fd = open(PLACES, 0);
        let places = read_at(fd, 0, 24);
        let _ = sys::close(fd);
        for (list, place) in seen.iter_mut().zip(places.chunks_exact(8)) {
            list.push(usize::from_ne_bytes(place.try_into().unwrap()));
        }
    }
    unlink(PLACES);
    for (what, list) in ["stack", "mapping", "heap"].iter().zip(&mut seen) {
        list.sort_unstable();
        let far = list.last().unwrap_or(&0) - list.first().unwrap_or(&0);
        list.dedup();
        // One of the heap's 8192 places can come twice, but hardly another one as well.
        checks.that(
            &format!("place of the {what}"),
            list.len() >= 7 && far > 1 << 20,
        );
    }
    let children: Vec<usize> = (0..2)
        .map(|_| status_of(|| (sys::brk(0) as usize >> 12 & 0x7f) as i32) as usize)
        .collect();
    checks.that("a copy has the same places", children[0] == children[1]);
}

fn check_programs(checks: &mut Checks, place: &str) {
    let path = format!("{place}/mem_check.program");
    let source = open("/bin/mem_check", 0);
    let program = read_at(source, 0, 1 << 20);
    let _ = sys::close(source);
    let fd = open(&path, READ_WRITE | CREATE | TRUNCATE);
    let _ = write_at(fd, &program, 0);
    let busy = exited(-ETXTBSY as i32);
    checks.is(
        "run what is open",
        run(&path, "wait") as isize,
        busy as isize,
    );
    let _ = sys::close(fd);
    checks.is("run it", run(&path, "quit") as isize, exited(42) as isize);

    let child = spawn(|| run(&path, "wait") >> 8);
    let _ = sleep(100);
    checks.is(
        "change what runs",
        open(&path, READ_WRITE) as isize,
        ETXTBSY,
    );
    let cut = open(&path, TRUNCATE) as isize;
    checks.is("cut it off", cut, ETXTBSY);
    // Another file with the same name is fine.
    unlink(&path);
    let fd = open(&path, READ_WRITE | CREATE | TRUNCATE);
    checks.that("replace it", write_at(fd, &[0; 10_000], 0));
    let _ = sys::close(fd);
    checks.is("it runs on", wait(child, 0).1 as isize, exited(42) as isize);
    checks.is(
        "no program",
        run(&path, "wait") as isize,
        exited(8) as isize,
    );
    unlink(&path);

    let start = micros();
    let is_right = (0..100).all(|_| run("/bin/mem_check", "quit") == exited(42));
    let time = (micros() - start) / 100;
    checks.that(&format!("100 programs ({time} us each)"), is_right);
}

/// Two programs change all of a file and save it bit by bit, while there is no room for all
/// of it in memory. Writes the same as `check_shortage` in the end.
fn check_saving(checks: &mut Checks, fd: i32, len: usize) {
    const STEP: usize = 64 * PAGE;
    let save = |half: usize| {
        let area = map_file(fd, len, READ | WRITE, SHARED);
        for start in (half * len / 2..(half + 1) * len / 2).step_by(STEP) {
            for change in [1, 0] {
                (start..start + STEP).step_by(PAGE).for_each(|page| {
                    let old = get(area + page);
                    put(area + page, old ^ 0x55);
                    put(area + page + 1, change);
                });
                let result = sys::msync(area + start, STEP, 4);
                if result != 0 {
                    return -result as i32;
                }
            }
        }
        0
    };
    let children = [0, 1].map(|half| spawn(|| save(half)));
    let results = children.map(|child| wait(child, 0).1);
    checks.that(
        &format!("save without room for all of it {results:x?}"),
        results == [0; 2],
    );
    let area = map_file(fd, len, READ | WRITE, SHARED);
    let is_right = (0..len).step_by(PAGE).all(|page| {
        let is_zero = get(area + page + 1) == 0;
        put(area + page + 1, file_byte(page + 1));
        is_zero && get(area + page) == file_byte(page)
    });
    checks.that("nothing of it is lost", is_right);
    let _ = sys::munmap(area, len);
}

/// Programs write more than fits into memory, and make many files, while others have nearly
/// all of it. What waits for the disk must make room instead of giving errors.
fn check_writing(checks: &mut Checks, path: &str) {
    const LEN: usize = 12 << 20;
    const FILES: usize = 100;
    let write_big = |path: &str| {
        let fd = open(path, READ_WRITE | CREATE | TRUNCATE);
        let mut data = vec![0; 64 << 10];
        for start in (0..LEN).step_by(data.len()) {
            data.fill((start >> 16) as u8 | 1);
            let written = sys::write(fd, &data);
            if written != data.len() as isize {
                return -written as i32;
            }
        }
        let is_right = (0..LEN).step_by(data.len()).all(|start| {
            let count = sys::pread64(fd, &mut data, start as i64);
            count == data.len() as isize && data.iter().all(|byte| *byte == (start >> 16) as u8 | 1)
        });
        let _ = sys::close(fd);
        unlink(path);
        if is_right { 0 } else { 200 }
    };
    let make_many = |path: &str| {
        for round in 0..4 {
            for index in 0..FILES {
                let name = format!("{path}.{index}");
                let fd = open(&name, READ_WRITE | CREATE);
                if fd < 0 {
                    return -fd;
                }
                let written = sys::write(fd, &[round; 5000]);
                let _ = sys::close(fd);
                if written != 5000 {
                    return -written as i32;
                }
            }
            for index in 0..FILES {
                let name = format!("{path}.{index}\0");
                let result = sys::unlink(name.as_ptr());
                if result < 0 {
                    return -result as i32;
                }
            }
        }
        0
    };
    let children = [0, 1, 2, 3].map(|number| {
        let path = format!("{path}.w{number}");
        spawn(|| match number {
            0 | 1 => write_big(&path),
            _ => make_many(&path),
        })
    });
    for child in children {
        checks.that(&format!("start a writer ({child})"), child > 0);
        checks.is("write without room", wait(child, 0).1 as isize, 0);
    }
}

/// What the file of `check_shortage` has at a position: only some bytes are not zero.
fn file_byte(index: usize) -> u8 {
    if index % FILE_STEP == 0 {
        (index / PAGE * 31 + index % 251) as u8
    } else {
        0
    }
}

/// Files in memory make room for programs, and come back from the disk.
fn check_shortage(checks: &mut Checks, path: &str) {
    const LEN: usize = 24 << 20;
    // More would only take time.
    const MOST: usize = 4 << 20;
    let fd = open(path, READ_WRITE | CREATE | TRUNCATE);
    let _ = sys::ftruncate(fd, LEN as i64);
    let area = map_file(fd, LEN, READ | WRITE, SHARED);
    if (area as isize) < 0 {
        checks.is("map a big file", area as isize, 0);
        return;
    }
    (0..LEN)
        .step_by(FILE_STEP)
        .for_each(|index| put(area + index, file_byte(index)));
    let _ = sys::munmap(area, LEN);
    checks.is("nothing is dirty", memory_info("Dirty:") as isize, 0);
    // What waits for the disk takes memory of its own, which would be free in the middle of this.
    let _ = sys::sync();
    checks.is("nothing waits", memory_info("Writeback:") as isize, 0);
    let cached = memory_info("Cached:");
    checks.that("it is in memory", cached >= LEN / 1024);

    let available = free_memory();
    // What stays for other programs, and for the page tables of this one and its up to four
    // children, in KiB.
    let reserve = (4 << 10) + 5 * available / 512;
    if available > MOST {
        checks.that("too much memory for the rest", true);
    } else {
        let len = (available - reserve) << 10;
        let block = map_private(len);
        (0..len)
            .step_by(PAGE)
            .for_each(|index| put(block + index, 1));
        let left = memory_info("Cached:");
        checks.that(
            &format!(
                "use {} MiB (cache: {} to {} MiB)",
                len >> 20,
                cached >> 10,
                left >> 10
            ),
            left <= reserve,
        );
        let is_kept = (0..len).step_by(PAGE).all(|index| get(block + index) == 1);
        checks.that("all of it is usable", is_kept);
        check_saving(checks, fd, LEN);
        check_writing(checks, path);
        let _ = sys::munmap(block, len);
    }
    let start = micros();
    let area = map_file(fd, LEN, READ, PRIVATE);
    let is_same = (0..LEN)
        .step_by(FILE_STEP)
        .all(|index| get(area + index) == file_byte(index));
    let time = (micros() - start) / 1000;
    checks.that(&format!("it comes back ({time} ms)"), is_same);
    let _ = sys::munmap(area, LEN);
    let _ = sys::close(fd);
    let before = memory_info("Cached:");
    unlink(path);
    checks.that(
        "deleted files leave memory",
        memory_info("Cached:") + LEN / 1024 <= before,
    );
}

/// Mappings that become longer or shorter, and move for that.
fn check_remapping(checks: &mut Checks) {
    const MAY_MOVE: i32 = 1;
    /// At the place that the call names.
    const THERE: i32 = 2;
    let remap = |addr: usize, old: usize, new: usize, flags: i32, to: usize| {
        sys::mremap(addr, old * PAGE, new * PAGE, flags, to)
    };
    let fill = |addr: usize, pages: Range<usize>| {
        pages.for_each(|page| put(addr + page * PAGE, page as u8 + 1));
    };
    let has = |addr: usize, pages: Range<usize>| {
        pages
            .into_iter()
            .all(|page| get(addr + page * PAGE) == page as u8 + 1)
    };
    let place = map_private(64 * PAGE);
    let _ = sys::munmap(place, 64 * PAGE);
    let at = |page: usize| place + page * PAGE;
    let new = |page: usize, count: usize, rights: i32| {
        let _ = map(at(page), count * PAGE, rights, PRIVATE | FIXED);
    };
    new(0, 4, READ | WRITE);
    fill(at(0), 0..4);
    checks.is("grow", remap(at(0), 4, 8, 0, 0), at(0) as isize);
    checks.that("the same with more", has(at(0), 0..4) && get(at(7)) == 0);
    fill(at(0), 0..8);
    checks.is("shrink", remap(at(0), 8, 3, 0, 0), at(0) as isize);
    checks.is(
        "the rest is gone",
        use_address(at(3), false) as isize,
        SIGSEGV as isize,
    );
    new(3, 1, READ);
    checks.is("no room", remap(at(0), 3, 5, 0, 0), ENOMEM);
    let moved = remap(at(0), 3, 5, MAY_MOVE, 0);
    checks.that(
        "move",
        moved > 0 && !(at(0)..at(4)).contains(&(moved as usize)),
    );
    checks.that(
        "with all of it",
        has(moved as usize, 0..3) && get(moved as usize + 4 * PAGE) == 0,
    );
    checks.is(
        "the old place",
        use_address(at(0), false) as isize,
        SIGSEGV as isize,
    );
    new(20, 6, READ | WRITE);
    fill(at(20), 0..6);
    let fixed = MAY_MOVE | THERE;
    checks.is(
        "to a place",
        remap(moved as usize, 5, 3, fixed, at(21)),
        at(21) as isize,
    );
    checks.that(
        "what was there",
        has(at(21), 0..3) && get(at(20)) == 1 && get(at(24)) == 5,
    );
    checks.is("onto itself", remap(at(21), 3, 3, fixed, at(22)), EINVAL);
    checks.is(
        "without permission to move",
        remap(at(21), 3, 3, THERE, at(40)),
        EINVAL,
    );
    checks.is("nothing there", remap(at(50), 1, 2, MAY_MOVE, 0), EFAULT);
    checks.is(
        "not a page",
        sys::mremap(at(21) + 1, PAGE, 2 * PAGE, MAY_MOVE, 0),
        EINVAL,
    );
    checks.is("to nothing", remap(at(21), 1, 0, MAY_MOVE, 0), EINVAL);
    checks.is("too much", remap(at(24), 2, 1 << 34, MAY_MOVE, 0), ENOMEM);
    checks.that("nothing has changed", get(at(24)) == 5 && get(at(25)) == 6);

    // Both programs have the same pages after `fork`, also when one moves them.
    let child = status_of(|| {
        let moved = remap(at(24), 2, 40, MAY_MOVE, 0) as usize;
        put(moved, 99);
        i32::from(get(moved) == 99 && get(moved + PAGE) == 6)
    });
    checks.is("a child moves it", child as isize, exited(1) as isize);
    checks.that("the parent does not notice", get(at(24)) == 5);
    let _ = sys::munmap(place, 64 * PAGE);

    // A part of a shared mapping of a file
    let fd = open("/tmp/remapped", READ_WRITE | CREATE | TRUNCATE);
    let _ = sys::ftruncate(fd, 16 * PAGE as i64);
    let area = map_file(fd, 4 * PAGE, READ | WRITE, SHARED);
    put(area + PAGE, 7);
    let moved = sys::mremap(area + PAGE, PAGE, 10 * PAGE, MAY_MOVE, 0) as usize;
    checks.that("a part of a file", get(moved) == 7);
    put(moved + 9 * PAGE, 8);
    checks.that("and more of it", read_at(fd, 10 * PAGE, 1) == [8]);
    let big = sys::mremap(moved, 10 * PAGE, 1000 * PAGE, MAY_MOVE, 0) as usize;
    let _ = sys::munmap(big, 1000 * PAGE);
    let _ = sys::munmap(area, 4 * PAGE);
    let _ = sys::close(fd);
    unlink("/tmp/remapped");

    // Moving page tables costs less than copying.
    const LARGE: usize = 32 << 20;
    let before = free_memory();
    let mut area = map_private(LARGE);
    (0..LARGE)
        .step_by(PAGE)
        .for_each(|index| put(area + index, 3));
    let start = micros();
    for _ in 0..4 {
        let to = map_private(LARGE);
        let _ = sys::munmap(to, LARGE);
        area = sys::mremap(area, LARGE, LARGE, fixed, to) as usize;
    }
    let time = (micros() - start) / 4;
    let is_kept = (0..LARGE).step_by(PAGE).all(|index| get(area + index) == 3);
    let _ = sys::munmap(area, LARGE);
    checks.that(&format!("move 32 MiB ({time} us)"), is_kept);
    let lost = before.saturating_sub(free_memory());
    checks.that(&format!("nothing is lost ({lost} KiB)"), lost < 512);
}

/// Changes memory of this program until so many KiB are taken, or until it ends.
fn take(kib: usize) {
    const STEP: usize = 16 << 20;
    let mut left = kib << 10;
    while left > 0 {
        let len = left.min(STEP).next_multiple_of(PAGE);
        let block = map(0, len, READ | WRITE, PRIVATE);
        if block < 0 {
            sys::exit_group(3);
        }
        (0..len)
            .step_by(PAGE)
            .for_each(|index| put(block as usize + index, 1));
        left = left.saturating_sub(len);
    }
}

/// When all memory is used, the program with the most of it ends, and no other.
fn check_no_memory(checks: &mut Checks) {
    const SMALL: usize = 64 << 10;
    let killed = SIGKILL as isize;
    checks.is(
        "a program that takes all",
        status_of(|| {
            take(usize::MAX >> 10);
            0
        }) as isize,
        killed,
    );

    // The one that asks is not the one that took it.
    let ready = pipe();
    let free = free_memory();
    // Page tables need memory, too: 8 bytes for each page.
    let left = free.saturating_sub(free / 256 + SMALL / 4);
    let large = spawn(|| {
        take(left);
        let _ = sys::write(ready[1], b"x");
        let _ = sleep(60_000);
        0
    });
    let mut byte = [0];
    let _ = sys::read(ready[0], &mut byte);
    let small: Vec<isize> = (0..3)
        .map(|_| {
            spawn(|| {
                take(SMALL);
                7
            })
        })
        .collect();
    let has_ended = small.iter().all(|pid| wait(*pid, 0).1 == exited(7));
    checks.that("small programs get memory", has_ended);
    checks.is("from the largest", wait(large, 0).1 as isize, killed);
    ready.iter().for_each(|fd| {
        let _ = sys::close(*fd);
    });
    checks.that("all of it is free again", free_memory() + (8 << 10) >= left);

    // The kernel writes there for the program, which cannot tell either.
    let status = status_of(|| {
        const LEN: usize = 1 << 20;
        let zeros = open("/dev/zero", 0);
        loop {
            let block = map(0, LEN, READ | WRITE, PRIVATE);
            if block < 0 {
                return 3;
            }
            // SAFETY: the memory was just mapped.
            let block = unsafe { core::slice::from_raw_parts_mut(block as *mut u8, LEN) };
            if sys::read(zeros, block) <= 0 {
                return 4;
            }
        }
    });
    checks.is("in a system call", status as isize, killed);
}

fn main(args: &[&[u8]]) -> i32 {
    // What `check_programs` starts
    match args.get(1).copied() {
        Some(b"quit") => return 42,
        Some(b"places") => return i32::from(!save_places()),
        Some(b"wait") => {
            let _ = sleep(400);
            return 42;
        }
        _ => {}
    }
    let is_verbose = args.get(1) == Some(&b"verbose".as_slice());
    let mut checks = Checks::new("mem_check", is_verbose);
    for check in [
        check_allocator,
        check_requests,
        check_mappings,
        check_places,
        check_amounts,
        check_remapping,
        check_sharing,
        check_files,
        check_no_memory,
    ] {
        check(&mut checks);
    }
    checks.finish()
}

ristux_userland::program_main!(main);
