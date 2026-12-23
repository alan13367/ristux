//! Shows how much memory is in use, in KiB, and how much of the kernel's heap, in bytes.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String};
use ristux_userland::sys;

fn read_info() -> Option<String> {
    let fd = sys::open(c"/proc/meminfo".as_ptr().cast(), 0, 0) as i32;
    let mut data = [0; 4096];
    let len = usize::try_from(sys::read(fd, &mut data));
    let _ = sys::close(fd);
    Some(String::from(core::str::from_utf8(&data[..len.ok()?]).ok()?))
}

/// The number after a name.
fn find(info: &str, name: &str) -> Option<u64> {
    let line = info.lines().find_map(|line| line.strip_prefix(name))?;
    line.strip_prefix(':')?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn table(info: &str) -> Option<String> {
    let find = |name| find(info, name);
    let (total, free, cached) = (find("MemTotal")?, find("MemFree")?, find("Cached")?);
    let used = total.saturating_sub(free + cached);
    let available = find("MemAvailable")?;
    let (heap_used, heap_free) = (find("HeapUsed")?, find("HeapFree")?);
    let heap = heap_used + heap_free;
    Some(format!(
        "       {:>12}{:>12}{:>12}{:>12}{:>12}\n\
         Mem:   {total:>12}{used:>12}{free:>12}{cached:>12}{available:>12}\n\
         Heap:  {heap:>12}{heap_used:>12}{heap_free:>12}\n",
        "total", "used", "free", "cache", "available",
    ))
}

fn main(args: &[&[u8]]) -> i32 {
    if args.len() != 1 {
        let _ = sys::write(2, b"usage: free\n");
        return 2;
    }
    match read_info().as_deref().and_then(table) {
        Some(table) => i32::from(sys::write(1, table.as_bytes()) < 0),
        None => {
            let _ = sys::write(2, b"free: cannot read /proc/meminfo\n");
            1
        }
    }
}

ristux_userland::program_main!(main);
