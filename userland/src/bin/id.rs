//! `id`, `whoami` and `groups`.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String, vec::Vec};
use ristux_userland::{
    accounts::{self, GROUP, PASSWD},
    installer_support::read_file,
    sys,
};

fn name(file: &[u8], id: u32) -> String {
    match accounts::name_of(file, id) {
        Some(name) => String::from_utf8_lossy(name).into_owned(),
        None => format!("{id}"),
    }
}

fn label(file: &[u8], id: u32) -> String {
    format!("{id}({})", name(file, id))
}

fn main(args: &[&[u8]]) -> i32 {
    let users = read_file(PASSWD).unwrap_or_default();
    let group_names = read_file(GROUP).unwrap_or_default();
    let (uid, euid) = (sys::getuid() as u32, sys::geteuid() as u32);
    let gid = sys::getgid() as u32;
    let mut groups = Vec::from([gid]);
    groups.extend(sys::getgroups().into_iter().filter(|group| *group != gid));

    let command = args.first().copied().unwrap_or_default();
    let mut line = if command.ends_with(b"whoami") {
        name(&users, euid)
    } else if command.ends_with(b"groups") {
        let names: Vec<String> = groups.iter().map(|id| name(&group_names, *id)).collect();
        names.join(" ")
    } else {
        let labels: Vec<String> = groups.iter().map(|id| label(&group_names, *id)).collect();
        let effective = if euid == uid {
            String::new()
        } else {
            format!(" euid={}", label(&users, euid))
        };
        format!(
            "uid={} gid={}{effective} groups={}",
            label(&users, uid),
            label(&group_names, gid),
            labels.join(",")
        )
    };
    line.push('\n');
    let _ = sys::write(1, line.as_bytes());
    0
}

ristux_userland::program_main!(main);
