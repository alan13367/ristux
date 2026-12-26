//! Keeps the last messages of a kernel that stops with an error until after the restart.
//!
//! They go to a place in memory that is the same for each start of a computer, because nothing
//! that a disk needs can be trusted by then. Some firmware overwrites all memory when it starts, so
//! that of UEFI also gets the end of the text, as a variable.

use alloc::vec::Vec;
use core::{
    arch::asm,
    fmt::{self, Write},
    ops::Range,
    ptr, slice,
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{firmware, memory::paging, messages, multiboot::BootInfo, storage::packed::crc32};

const SIZE: usize = 256 * 1024;
/// So far from the end of memory. The firmware and the boot loader take their own from there.
const DISTANCE: usize = 32 << 20;
const MAGIC: [u8; 8] = *b"RISTUXLW";
/// The magic number, the length of the text, and its checksum.
const HEADER: usize = 16;
/// How much the firmware keeps. It has little space, which is also for the start of the computer.
const VARIABLE_SIZE: usize = 4000;
/// How many lines the next start repeats.
const SHOWN: usize = 80;
/// How many calls are named at most.
const CALLS: usize = 40;

/// The physical address, or 0 if this computer has no place for it.
static PLACE: AtomicUsize = AtomicUsize::new(0);

/// Chooses the place, which nobody else may use then.
pub fn reserve(boot_info: &BootInfo) -> Option<Range<usize>> {
    let start = boot_info
        .memory_map()?
        .filter(|entry| entry.is_available() && entry.length as usize > 2 * DISTANCE)
        .map(|entry| (entry.base_addr + entry.length) as usize)
        .filter(|end| *end <= crate::memory::frame_allocator::MAX_PHYSICAL_MEMORY)
        .max()?
        .next_multiple_of(SIZE)
        - DISTANCE;
    let place = start..start + SIZE;
    let is_free = boot_info
        .modules()
        .all(|module| module.end as usize <= place.start || module.start as usize >= place.end);
    is_free.then(|| {
        PLACE.store(start, Ordering::Relaxed);
        place
    })
}

/// Repeats what the kernel said last time, if it stopped with an error.
pub fn show() {
    let kept = firmware::take_last_words();
    let Some(text) = take().or(kept) else {
        return;
    };
    crate::println!("The kernel stopped with an error before this start. It said:");
    let lines: Vec<&[u8]> = text.split(|byte| *byte == b'\n').collect();
    for line in &lines[lines.len().saturating_sub(SHOWN)..] {
        if !line.is_empty() {
            crate::println!("| {}", line.escape_ascii());
        }
    }
}

/// The text in memory, if there is one.
fn take() -> Option<Vec<u8>> {
    let place = place()?;
    // SAFETY: the memory is reserved, and nobody writes to it now.
    let bytes = unsafe { slice::from_raw_parts(place, SIZE) };
    let number = |at: usize| u32::from_le_bytes([0, 1, 2, 3].map(|byte| bytes[at + byte]));
    let is_marked = bytes.starts_with(&MAGIC);
    let text = bytes[HEADER..].get(..number(8) as usize);
    let text = text.filter(|text| is_marked && crc32(text) == number(12));
    let text = text.map(<[u8]>::to_vec);
    // SAFETY: as above, and `bytes` is not used any more. Once is enough.
    unsafe { place.write_bytes(0, HEADER) };
    text
}

/// Keeps the messages and the reason. This runs when anything may be damaged, so it takes no
/// memory and waits for no lock.
pub fn keep(reason: &fmt::Arguments<'_>) {
    let Some(place) = place() else {
        return;
    };
    let mut page = Text { place, len: 0 };
    messages::for_each_kept(|time, text| {
        let _ = write!(
            page,
            "[{:5}.{:06}] ",
            time / 1_000_000_000,
            time % 1_000_000_000 / 1000
        );
        page.add(text);
        page.add(b"\n");
    });
    let _ = writeln!(page, "{reason}");
    calls(|addr| {
        let _ = writeln!(page, "  from {addr:#x}");
    });
    // SAFETY: the memory is reserved, and this CPU is the only one that still runs.
    unsafe {
        let text = slice::from_raw_parts(place.add(HEADER), page.len);
        let (len, sum) = ((page.len as u32).to_le_bytes(), crc32(text).to_le_bytes());
        ptr::copy_nonoverlapping(len.as_ptr(), place.add(8), 4);
        ptr::copy_nonoverlapping(sum.as_ptr(), place.add(12), 4);
        ptr::copy_nonoverlapping(MAGIC.as_ptr(), place, MAGIC.len());
        // A restart forgets what is only in the caches.
        asm!("wbinvd", options(nostack, preserves_flags));
        let text = slice::from_raw_parts(place.add(HEADER), page.len);
        firmware::keep_last_words(&text[text.len().saturating_sub(VARIABLE_SIZE)..]);
    }
}

fn place() -> Option<*mut u8> {
    match PLACE.load(Ordering::Relaxed) {
        0 => None,
        start => Some(paging::phys_to_virt(start) as *mut u8),
    }
}

struct Text {
    place: *mut u8,
    len: usize,
}

impl Text {
    fn add(&mut self, bytes: &[u8]) {
        let count = bytes.len().min(SIZE - HEADER - self.len);
        // SAFETY: this stays in the reserved memory.
        unsafe {
            let end = self.place.add(HEADER + self.len);
            ptr::copy_nonoverlapping(bytes.as_ptr(), end, count);
        }
        self.len += count;
    }
}

impl Write for Text {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.add(text.as_bytes());
        Ok(())
    }
}

/// Finds the places in the kernel on the stack that calls return to. Some can be left from
/// calls that are over.
fn calls(mut found: impl FnMut(usize)) {
    let code = paging::kernel_code();
    let here = 0usize;
    let start = (&raw const here as usize).next_multiple_of(8);
    let mut left = CALLS;
    for at in (start..crate::sched::end_of_stack(start)).step_by(8) {
        // SAFETY: this is in the stack of this thread.
        let value = unsafe { (at as *const usize).read_volatile() };
        if left > 0 && code.contains(&value) && value - code.start >= 8 && is_after_call(value) {
            found(value);
            left -= 1;
        }
    }
}

fn is_after_call(addr: usize) -> bool {
    // SAFETY: the caller made sure that this is in the code of the kernel.
    let byte = |back: usize| unsafe { ((addr - back) as *const u8).read() };
    // With a distance, or through a pointer in a register or in memory.
    byte(5) == 0xe8 || [2, 3, 6, 7].iter().any(|back| byte(*back) == 0xff)
}
