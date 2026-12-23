//! Lists the computer's disk and its partitions.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use ristux_userland::{installer_support as inst, sys};

fn main(_args: &[&[u8]]) -> i32 {
    let Some((path, fd)) = inst::open_disk(inst::O_RDONLY) else {
        inst::eprint(b"fdisk: no disk was found\n");
        return 1;
    };
    inst::print_disk(path, fd);
    let _ = sys::close(fd);
    0
}

ristux_userland::program_main!(main);
