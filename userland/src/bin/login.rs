#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use ristux_userland::{
    accounts::{self, Account, PASSWD, find_account, run_shell},
    installer_support::{eprint, read_file},
    sys,
};

/// Lets the user open the terminal by its name. `init` takes it back.
fn give_terminal(account: &Account) {
    let _ = sys::fchown(0, account.uid, account.gid);
}

fn main(args: &[&[u8]]) -> i32 {
    // Only root can become somebody without a password, and nobody else gets anything from it.
    if let [_, b"-f", name] = args {
        let passwd = read_file(PASSWD).unwrap_or_default();
        if let Some(account) = find_account(&passwd, name) {
            give_terminal(&account);
            run_shell(&account);
        }
        eprint(b"login: cannot start the shell\n");
        return 1;
    }
    let Some(account) = accounts::log_in() else {
        return 1;
    };
    give_terminal(&account);
    run_shell(&account);
    eprint(b"login: cannot start the shell\n");
    127
}

ristux_userland::program_main!(main);
