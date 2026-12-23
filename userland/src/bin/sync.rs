//! Writes everything that is still in memory to the disks.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use ristux_userland::sys;

fn main(args: &[&[u8]]) -> i32 {
    if args.len() > 1 {
        let _ = sys::write(2, b"usage: sync\n");
        return 2;
    }
    if sys::sync() < 0 {
        let _ = sys::write(2, b"sync: not everything could be saved\n");
        return 1;
    }
    0
}

ristux_userland::program_main!(main);
