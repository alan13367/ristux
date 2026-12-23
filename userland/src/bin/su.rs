#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use ristux_userland::{accounts, installer_support as support, sys};

fn main(args: &[&[u8]]) -> i32 {
    if !accounts::standard_files_open() {
        return 1;
    }
    let name = args.get(1).copied().unwrap_or(b"root");
    let passwd = support::read_file(accounts::PASSWD).unwrap_or_default();
    let Some(account) = accounts::find_account(&passwd, name) else {
        support::eprint(b"su: unknown user\n");
        return 1;
    };
    // The effective user is always root here, because the file has the setuid bit.
    if sys::getuid() != 0 && accounts::authenticate(&account.name).is_none() {
        support::eprint(b"su: authentication failed\n");
        return 1;
    }
    accounts::run_shell(&account, false);
    support::eprint(b"su: cannot start the shell\n");
    127
}

ristux_userland::program_main!(main);
