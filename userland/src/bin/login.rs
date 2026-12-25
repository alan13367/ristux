#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use ristux_userland::{
    accounts::{Account, PASSWD, authenticate, find_account, run_shell},
    installer_support::{eprint, print, prompt_password, read_file, read_line},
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
    loop {
        print(b"login: ");
        let Some(name) = read_line() else {
            return 1;
        };
        if name.is_empty() {
            continue;
        }
        let Some(passwd) = read_file(PASSWD) else {
            eprint(b"login: cannot read /etc/passwd\n");
            return 1;
        };
        let Some(account) = find_account(&passwd, &name) else {
            print(b"login: unknown user\n");
            continue;
        };
        if let Some(mut shadow) = authenticate(&account.name) {
            if shadow.needs_new_password() {
                print(b"Your password has expired. Choose a new one.\n");
                let password = prompt_password(b"New password: ");
                if password.is_empty() || !shadow.set_password(&password) {
                    print(b"login: the password was not changed\n");
                    continue;
                }
            }
            give_terminal(&account);
            run_shell(&account);
            eprint(b"login: cannot start the shell\n");
            return 127;
        }
        print(b"login: authentication failed\n");
    }
}

ristux_userland::program_main!(main);
