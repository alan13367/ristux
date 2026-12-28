//! Checks the functions for memory that the compiler calls: in the kernel for checks when it starts, and
//! in `std_check` for programs.

use core::{
    ffi::{c_int, c_void},
    hint::black_box,
};

unsafe extern "C" {
    fn memcpy(target: *mut c_void, source: *const c_void, len: usize) -> *mut c_void;
    fn memmove(target: *mut c_void, source: *const c_void, len: usize) -> *mut c_void;
    fn memset(target: *mut c_void, byte: c_int, len: usize) -> *mut c_void;
    fn memcmp(one: *const c_void, other: *const c_void, len: usize) -> c_int;
}

/// How long each of the three areas for the check has to be.
pub const ROOM: usize = 4096 + 256;

/// Tries all short lengths and some long ones, at many places in a word, and overlapping. Says what is wrong.
pub fn check(area: &mut [u8], source: &mut [u8], expected: &mut [u8]) -> Result<(), &'static str> {
    const START: usize = 64;
    let step = |place: &mut u8, index: usize| *place = (index * 7 + index / 256 + 1) as u8;
    let same = |one: &[u8], other: &[u8]| one.iter().zip(other).all(|(one, other)| one == other);
    let lengths = (0..100).chain([127, 128, 129, 255, 257, 1000, 2047, 2048, 2049, 2055, 4096]);
    for len in lengths {
        for shift in [0, 1, 3, 7, 8, 9, 16, 31, 40] {
            let (from, to) = (START, START + shift);
            let used = to + len + START;
            for kind in 0..4 {
                for index in 0..used {
                    step(&mut source[index], index);
                    // For moving, the area contains what is moved.
                    match kind {
                        0 | 1 => step(&mut area[index], index),
                        _ => area[index] = 0x55,
                    }
                    expected[index] = area[index];
                }
                let (from, to) = if kind == 1 { (to, from) } else { (from, to) };
                for index in 0..len {
                    // Without `black_box`, the compiler would use what is checked here.
                    expected[to + index] = black_box(if kind == 3 { 0xa5 } else { source[from + index] });
                }
                let start = area.as_mut_ptr();
                // SAFETY: all of it is inside of the areas, which are `ROOM` long.
                let end = unsafe {
                    let target = start.add(to).cast();
                    match kind {
                        0 | 1 => memmove(target, start.add(from).cast(), len),
                        2 => memcpy(target, source.as_ptr().add(from).cast(), len),
                        _ => memset(target, 0x7a5, len),
                    }
                };
                if end as usize != start as usize + to || !same(&area[..used], expected) {
                    return Err(["memmove", "memmove", "memcpy", "memset"][kind]);
                }
            }
            // Both are equal now. The first byte that differs decides, also when the next one says the
            // opposite.
            let compare = |one: &[u8], other: &[u8]| {
                // SAFETY: as above.
                unsafe { memcmp(one.as_ptr().add(to).cast(), other.as_ptr().add(to).cast(), len) }
            };
            let mut is_right = compare(area, expected) == 0;
            for place in [0, len / 2, len.wrapping_sub(1)] {
                if place < len {
                    let place = to + place;
                    let next = expected[place + 1];
                    (area[place], expected[place + 1]) = (0xa6, 0xff);
                    is_right &= compare(area, expected) > 0 && compare(expected, area) < 0;
                    (area[place], expected[place + 1]) = (0xa5, next);
                }
            }
            // What is behind the end does not matter.
            area[to + len] = !expected[to + len];
            is_right &= compare(area, expected) == 0;
            if !is_right {
                return Err("memcmp");
            }
        }
    }
    Ok(())
}
