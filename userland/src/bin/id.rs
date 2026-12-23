#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String};
use ristux_userland::{accounts, installer_support::read_file, sys};

fn label(file: &[u8], id: isize) -> String {
    let name = accounts::name_of(file, id as u32).unwrap_or(b"?");
    format!("{}({})", id, String::from_utf8_lossy(name))
}

fn main(_args: &[&[u8]]) -> i32 {
    let users = read_file(b"/etc/passwd").unwrap_or_default();
    let groups = read_file(b"/etc/group").unwrap_or_default();
    let (uid, euid) = (sys::getuid(), sys::geteuid());
    let mut line = format!(
        "uid={} gid={}",
        label(&users, uid),
        label(&groups, sys::getgid())
    );
    if euid != uid {
        line.push_str(" euid=");
        line.push_str(&label(&users, euid));
    }
    line.push('\n');
    let _ = sys::write(1, line.as_bytes());
    0
}

ristux_userland::program_main!(main);
