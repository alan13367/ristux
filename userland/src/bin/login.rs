#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::vec::Vec;
use core::ptr;
use ristux_userland::{
    accounts::{Account, authenticate, find_account},
    installer_support::{cstr, read_file, read_line},
    sys,
};

fn env_cstr(name: &[u8], value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len() + value.len() + 2);
    out.extend_from_slice(name);
    out.push(b'=');
    out.extend_from_slice(value);
    out.push(0);
    out
}

fn exec_shell(account: &Account) -> ! {
    let groups = [account.gid];
    let _ = sys::setgroups(&groups);
    if sys::setgid(account.gid) < 0 || sys::setuid(account.uid) < 0 {
        let _ = sys::write(2, b"login: cannot set credentials\n");
        sys::exit(1);
    }

    let home = cstr(&account.home);
    let _ = sys::chdir(home.as_ptr());

    let shell = cstr(&account.shell);
    let argv0 = cstr(b"-sh");
    let argv: [*const u8; 2] = [argv0.as_ptr(), ptr::null()];
    let env = [
        env_cstr(b"USER", &account.name),
        env_cstr(b"LOGNAME", &account.name),
        env_cstr(b"HOME", &account.home),
        env_cstr(b"SHELL", &account.shell),
        env_cstr(b"PATH", b"/bin"),
    ];
    let mut envp: Vec<*const u8> = env.iter().map(|entry| entry.as_ptr()).collect();
    envp.push(ptr::null());
    let _ = sys::execve(shell.as_ptr(), argv.as_ptr(), envp.as_ptr());
    let _ = sys::write(2, b"login: exec shell failed\n");
    sys::exit(127);
}

fn main(_args: &[&[u8]]) -> i32 {
    let passwd = match read_file(b"/etc/passwd") {
        Some(data) => data,
        None => {
            let _ = sys::write(2, b"login: cannot read /etc/passwd\n");
            return 1;
        }
    };

    loop {
        let _ = sys::write(1, b"login: ");
        let Some(name) = read_line() else {
            return 1;
        };
        if name.is_empty() {
            continue;
        }
        if let Some(account) = find_account(&passwd, &name) {
            if !authenticate(&account.name) {
                let _ = sys::write(1, b"login: authentication failed\n");
                continue;
            }
            exec_shell(&account);
        }
        let _ = sys::write(1, b"login: unknown user\n");
    }
}

ristux_userland::program_main!(main);
