//! Unmounts filesystems.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use ristux_userland::{installer_support::cstr, sys};

fn print(parts: &[&[u8]]) {
    let _ = sys::write(2, &parts.concat());
}

fn main(args: &[&[u8]]) -> i32 {
    let targets = args.get(1..).unwrap_or_default();
    if targets.is_empty() {
        print(&[b"usage: umount DIRECTORY...\n"]);
        return 2;
    }
    let mut status = 0;
    for target in targets {
        let why: &[u8] = match -sys::umount(cstr(target).as_ptr()) {
            0 => continue,
            1 => b"only root can do this",
            2 => b"no such file or directory",
            16 => b"it is in use",
            22 => b"not mounted",
            _ => b"it failed",
        };
        print(&[b"umount: ", target, b": ", why, b"\n"]);
        status = 1;
    }
    status
}

ristux_userland::program_main!(main);
