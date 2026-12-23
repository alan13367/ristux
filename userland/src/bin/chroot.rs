//! `chroot DIRECTORY [COMMAND [ARGUMENT...]]`: runs a program, by default a shell, for
//! which a directory is the root of all files.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::vec::Vec;
use core::ptr;
use ristux_userland::{installer_support::cstr, sys};

const EPERM: isize = -1;
const ENOENT: isize = -2;

fn report(parts: &[&[u8]]) {
    let _ = sys::write(2, &[b"chroot: ", parts.concat().as_slice(), b"\n"].concat());
}

fn main(args: &[&[u8]], env: &[*const u8]) -> i32 {
    let (directory, command) = match &args[1..] {
        [] => {
            let _ = sys::write(2, b"usage: chroot DIRECTORY [COMMAND [ARGUMENT...]]\n");
            return 125;
        }
        [directory] => (*directory, &[b"/bin/sh".as_slice()][..]),
        [directory, command @ ..] => (*directory, command),
    };
    let result = match sys::chroot(cstr(directory).as_ptr()) {
        0 => sys::chdir(b"/\0".as_ptr()),
        err => err,
    };
    if result < 0 {
        let reason: &[u8] = match result {
            EPERM => b": only root may do this",
            ENOENT => b": no such directory",
            _ => b": cannot use this directory",
        };
        report(&[directory, reason]);
        return 125;
    }
    let texts: Vec<Vec<u8>> = command.iter().map(|arg| cstr(arg)).collect();
    let argv: Vec<*const u8> = texts
        .iter()
        .map(|text| text.as_ptr())
        .chain([ptr::null()])
        .collect();
    let result = sys::execve(argv[0], argv.as_ptr(), env.as_ptr());
    report(&[command[0], b": cannot run this program"]);
    if result == ENOENT { 127 } else { 126 }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _start(argc: i64, argv: *const *const u8, envp: *const *const u8) -> ! {
    let args = ristux_userland::argv_slice(argc.max(0) as usize, argv);
    let env: Vec<Vec<u8>> = ristux_userland::envp_slice(envp)
        .into_iter()
        .map(cstr)
        .collect();
    let env: Vec<*const u8> = env
        .iter()
        .map(|entry| entry.as_ptr())
        .chain([ptr::null()])
        .collect();
    sys::exit(main(&args, &env))
}
