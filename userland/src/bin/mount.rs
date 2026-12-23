//! Lists the mounted filesystems, or mounts one.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::vec::Vec;
use ristux_userland::{installer_support::cstr, sys};

fn print(fd: i32, parts: &[&[u8]]) {
    let _ = sys::write(fd, &parts.concat());
}

fn list() -> i32 {
    let fd = sys::open(c"/proc/mounts".as_ptr().cast(), 0, 0) as i32;
    let mut text = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        match sys::read(fd, &mut buffer) {
            0 => break,
            count if count > 0 => text.extend_from_slice(&buffer[..count as usize]),
            _ => {
                print(2, &[b"mount: cannot read /proc/mounts\n"]);
                return 1;
            }
        }
    }
    let _ = sys::close(fd);
    for line in text.split(|byte| *byte == b'\n') {
        let fields: Vec<&[u8]> = line.split(|byte| *byte == b' ').collect();
        if let [source, target, kind, options, ..] = fields[..] {
            let parts = [
                source, b" on ", target, b" type ", kind, b" (", options, b")\n",
            ];
            print(1, &parts);
        }
    }
    0
}

fn reason(error: isize) -> &'static [u8] {
    match -error {
        1 => b"only root can do this",
        2 => b"no such file or directory",
        15 => b"not a block device",
        16 => b"it is in use",
        19 => b"unknown filesystem type",
        20 => b"not a directory",
        22 => b"no valid filesystem there",
        _ => b"it failed",
    }
}

fn main(args: &[&[u8]]) -> i32 {
    let (kind, source, target): (&[u8], &[u8], &[u8]) = match args {
        [] | [_] => return list(),
        [_, b"-t", kind, source, target] => (kind, source, target),
        [_, source, target] => (b"ext2", source, target),
        _ => {
            print(2, &[b"usage: mount [[-t TYPE] SOURCE DIRECTORY]\n"]);
            return 2;
        }
    };
    let result = sys::mount(
        cstr(source).as_ptr(),
        cstr(target).as_ptr(),
        cstr(kind).as_ptr(),
    );
    if result < 0 {
        let why = reason(result);
        print(2, &[b"mount: ", source, b" on ", target, b": ", why, b"\n"]);
        return 1;
    }
    0
}

ristux_userland::program_main!(main);
