//! Lists the disks of the computer and their partitions.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use ristux_userland::installer_support as inst;

fn main(_args: &[&[u8]]) -> i32 {
    let disks = inst::disks();
    if disks.is_empty() {
        inst::eprint(b"fdisk: no disk was found\n");
        return 1;
    }
    for disk in &disks {
        inst::print_disk(disk);
    }
    0
}

ristux_userland::program_main!(main);
