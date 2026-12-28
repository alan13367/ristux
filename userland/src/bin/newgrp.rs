//! `newgrp` and `sg`: a shell, or one command, with another main group. This is how somebody who
//! was just put into a group can use it without a new login.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::vec::Vec;
use ristux_userland::{
    accounts::{self, Environment, GROUP},
    installer_support::{eprint, print, read_file},
    sys,
};

const HELP: &[u8] = b"\
Usage: newgrp [-] [GROUP]
       sg [-] GROUP [[-c] COMMAND]
Start a shell, or run COMMAND, with GROUP as the main group. Only those who are in it can do this.

  -, -l   as after a login
";

fn fail(parts: &[&[u8]]) -> i32 {
    parts.iter().for_each(|part| eprint(part));
    eprint(b"\n");
    1
}

fn main(args: &[&[u8]]) -> i32 {
    if !accounts::standard_files_open() {
        return 1;
    }
    let name = args.first().copied().unwrap_or(b"newgrp");
    let name = name.rsplit(|byte| *byte == b'/').next().unwrap_or(name);
    let mut rest = Vec::from(args.get(1..).unwrap_or(&[]));
    if matches!(rest.first(), Some(&(b"-h" | b"--help"))) {
        print(HELP);
        return 0;
    }
    let is_login = matches!(rest.first(), Some(&(b"-" | b"-l")));
    if is_login {
        rest.remove(0);
    }
    let Some(mut account) = accounts::caller() else {
        return fail(&[name, b": unknown user"]);
    };
    let mut rest = rest.into_iter();
    if let Some(wanted) = rest.next() {
        let groups = read_file(GROUP).unwrap_or_default();
        let id = accounts::find_group(&groups, wanted);
        let id = id.or_else(|| {
            // A number, but only one that has a name.
            accounts::parse_u32(wanted).filter(|id| accounts::name_of(&groups, *id).is_some())
        });
        let Some(id) = id else {
            return fail(&[name, b": group '", wanted, b"' does not exist"]);
        };
        // The effective user is always root here, because the file has the setuid bit.
        if sys::getuid() != 0 && !accounts::groups_of(&account).contains(&id) {
            return fail(&[name, b": you are not in the group '", wanted, b"'"]);
        }
        account.gid = id;
    } else if name == b"sg" {
        eprint(HELP);
        return 1;
    }
    let mut command: Vec<&[u8]> = rest.collect();
    // Only the first one belongs to `sg`, and others to the command.
    if command.first() == Some(&&b"-c"[..]) {
        command.remove(0);
    }
    let command = command.join(&b' ');
    if name != b"sg" && !command.is_empty() {
        eprint(HELP);
        return 1;
    }
    let mut environment = match is_login {
        true => Environment::clean(),
        false => Environment::of_caller(),
    };
    if is_login {
        environment.set_user(&account);
        environment.set_home(&account);
        let _ = accounts::enter(&account, &account.home);
    }
    let shell_name = accounts::shell_name(&account.shell, is_login);
    let mut words: Vec<&[u8]> = Vec::from([shell_name.as_slice()]);
    if !command.is_empty() {
        words.extend([b"-c", command.as_slice()]);
    }
    // The groups from before stay, also the main one.
    let mut groups = Vec::from([account.gid]);
    let others = sys::getgroups().into_iter().chain([sys::getgid() as u32]);
    groups.extend(others.chain(accounts::groups_of(&account)));
    groups.sort_unstable();
    groups.dedup();
    let is_changed = sys::setgroups(&groups) >= 0
        && sys::setgid(account.gid) >= 0
        && sys::setuid(account.uid) >= 0;
    if !is_changed {
        return fail(&[name, b": cannot change the group"]);
    }
    accounts::execute(&account.shell, &words, &environment);
    fail(&[name, b": failed to execute ", &account.shell]);
    127
}

ristux_userland::program_main!(main);
