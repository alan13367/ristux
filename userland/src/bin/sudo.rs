#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::vec::Vec;
use ristux_userland::{
    accounts::{self, ADMIN_GROUP, GROUP, PASSWD},
    installer_support as support, sys,
};

fn fail(message: &[u8]) -> i32 {
    support::eprint(b"sudo: ");
    support::eprint(message);
    support::eprint(b"\n");
    1
}

fn is_admin(name: &[u8]) -> bool {
    let groups = support::read_file(GROUP).unwrap_or_default();
    groups.split(|byte| *byte == b'\n').any(|line| {
        let fields = accounts::fields(line);
        fields.len() >= 4 && fields[0] == ADMIN_GROUP && accounts::has_member(fields[3], name)
    })
}

fn main(args: &[&[u8]]) -> i32 {
    if !accounts::standard_files_open() {
        return 1;
    }
    let Some(command) = args.get(1) else {
        support::eprint(b"usage: sudo COMMAND [ARGUMENT...]\n");
        return 2;
    };
    let Some(caller) = accounts::caller() else {
        return fail(b"unknown user");
    };
    if sys::getuid() != 0 {
        if !is_admin(&caller.name) {
            return fail(b"you are not in the group sudo");
        }
        if accounts::authenticate(&caller.name).is_none() {
            return fail(b"authentication failed");
        }
    }
    let passwd = support::read_file(PASSWD).unwrap_or_default();
    let Some(root) = accounts::find_account(&passwd, b"root") else {
        return fail(b"there is no root account");
    };
    // Names come from the system's own directory, never from the user's PATH.
    let program = if command.contains(&b'/') {
        Vec::from(*command)
    } else {
        support::path_with_name(b"/bin", command)
    };
    accounts::run_as(&root, &program, &args[1..], &[(b"SUDO_USER", &caller.name)]);
    support::eprint(command);
    fail(b": cannot run the command");
    127
}

ristux_userland::program_main!(main);
