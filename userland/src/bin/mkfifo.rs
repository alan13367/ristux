//! `mkfifo [-m MODE] NAME...`: creates named pipes.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::format;
use ristux_userland::{installer_support::cstr, sys};

const EACCES: isize = -13;
const EEXIST: isize = -17;
const ENOENT: isize = -2;

fn report(text: &str) {
    let _ = sys::write(2, text.as_bytes());
}

fn parse_mode(text: &[u8]) -> Option<u32> {
    let text = core::str::from_utf8(text).ok()?;
    u32::from_str_radix(text, 8)
        .ok()
        .filter(|mode| *mode <= 0o777)
}

fn main(args: &[&[u8]]) -> i32 {
    let (mode, names) = match &args[1..] {
        [flag, mode, names @ ..] if *flag == b"-m" => match parse_mode(mode) {
            Some(mode) => (Some(mode), names),
            None => {
                report("mkfifo: the mode must be an octal number up to 777\n");
                return 1;
            }
        },
        names => (None, names),
    };
    if names.is_empty() {
        report("usage: mkfifo [-m MODE] NAME...\n");
        return 1;
    }
    if mode.is_some() {
        // A mode that is asked for holds without the usual restrictions.
        let _ = sys::umask(0);
    }
    let mut status = 0;
    for name in names {
        let result = sys::mknod(cstr(name).as_ptr(), sys::S_IFIFO | mode.unwrap_or(0o666));
        if result < 0 {
            let name = alloc::string::String::from_utf8_lossy(name);
            let reason = match result {
                ENOENT => "no such directory",
                EACCES => "permission denied",
                EEXIST => "file exists",
                _ => "cannot create it",
            };
            report(&format!("mkfifo: {name}: {reason}\n"));
            status = 1;
        }
    }
    status
}

ristux_userland::program_main!(main);
