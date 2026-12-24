//! `su`: a shell, or one command, as another user.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::vec::Vec;
use ristux_userland::{
    accounts::{self, Account, Environment, PASSWD, Source},
    installer_support::{eprint, print, read_file},
    sys,
};

const HELP: &[u8] = b"
Usage:
 su [options] [-] [<user> [<argument>...]]

Change the effective user ID and group ID to that of <user>.
A mere - implies -l.  If <user> is not given, root is assumed.

Options:
 -m, -p, --preserve-environment  do not reset environment variables
 -g, --group <group>             specify the primary group
 -, -l, --login                  make the shell a login shell
 -c, --command <command>         pass a single command to the shell with -c
 -s, --shell <shell>             run <shell>, if the user may choose one
 -h, --help                      display this help
 -V, --version                   display version
";

#[derive(Default)]
struct Options<'a> {
    is_login: bool,
    keeps_environment: bool,
    command: Option<&'a [u8]>,
    shell: Option<&'a [u8]>,
    group: Option<&'a [u8]>,
    /// The user, and what the shell gets.
    rest: Vec<&'a [u8]>,
}

fn fail(parts: &[&[u8]]) -> i32 {
    eprint(b"su: ");
    parts.iter().for_each(|part| eprint(part));
    eprint(b"\n");
    1
}

/// Gives the status to end with if there is nothing to do.
fn parse<'a>(args: &[&'a [u8]]) -> Result<Options<'a>, i32> {
    let mut options = Options::default();
    let mut args = args.iter().copied();
    let wrong = |parts: &[&[u8]]| {
        fail(parts);
        eprint(b"Try 'su --help' for more information.\n");
        Err(1)
    };
    while let Some(arg) = args.next() {
        if arg == b"--" {
            options.rest.extend(args);
            break;
        }
        if arg == b"-" {
            options.is_login = true;
            continue;
        }
        let Some(short) = arg.strip_prefix(b"-") else {
            options.rest.push(arg);
            continue;
        };
        if let Some(long) = short.strip_prefix(b"-") {
            let at = long.iter().position(|byte| *byte == b'=');
            let name = &long[..at.unwrap_or(long.len())];
            let mut value = || at.map(|at| &long[at + 1..]).or_else(|| args.next());
            match name {
                b"login" => options.is_login = true,
                b"preserve-environment" => options.keeps_environment = true,
                b"command" | b"session-command" => options.command = value(),
                b"shell" => options.shell = value(),
                b"group" => options.group = value(),
                b"fast" | b"pty" | b"no-pty" => {}
                b"help" => {
                    print(HELP);
                    return Err(0);
                }
                b"version" => {
                    print(b"su (ristux)\n");
                    return Err(0);
                }
                _ => return wrong(&[b"unrecognized option '", arg, b"'"]),
            }
            continue;
        }
        let mut letters = short;
        while let Some((letter, after)) = letters.split_first() {
            letters = after;
            match letter {
                b'l' => options.is_login = true,
                b'm' | b'p' => options.keeps_environment = true,
                b'f' | b'P' | b'T' => {}
                b'h' => {
                    print(HELP);
                    return Err(0);
                }
                b'V' => {
                    print(b"su (ristux)\n");
                    return Err(0);
                }
                b'c' | b's' | b'g' => {
                    let value = match after {
                        [] => args.next(),
                        after => Some(after),
                    };
                    if value.is_none() {
                        return wrong(&[b"option requires an argument -- '", &[*letter], b"'"]);
                    }
                    match letter {
                        b'c' => options.command = value,
                        b's' => options.shell = value,
                        _ => options.group = value,
                    }
                    letters = &[];
                }
                _ => return wrong(&[b"invalid option -- '", &[*letter], b"'"]),
            }
        }
    }
    Ok(options)
}

/// Whether somebody with this shell may do whatever they want, unlike an account that only
/// runs one program.
fn is_usual_shell(account: &Account) -> bool {
    matches!(account.shell.as_slice(), b"/bin/bash" | b"/bin/sh")
}

fn main(args: &[&[u8]]) -> i32 {
    if !accounts::standard_files_open() {
        return 1;
    }
    let options = match parse(args.get(1..).unwrap_or(&[])) {
        Ok(options) => options,
        Err(status) => return status,
    };
    let name = options.rest.first().copied().unwrap_or(b"root");
    let passwd = read_file(PASSWD).unwrap_or_default();
    let Some(mut account) = accounts::find_account(&passwd, name) else {
        return fail(&[
            b"user ",
            name,
            b" does not exist or the user entry does not contain all the required fields",
        ]);
    };
    // The effective user is always root here, because the file has the setuid bit.
    let is_root = sys::getuid() == 0;
    if !is_root && options.group.is_some() {
        return fail(&[b"only root can specify alternative groups"]);
    }
    if !is_root {
        // Scripts can write the password into a pipe.
        if accounts::check(&account.name, b"Password: ", Source::Input).is_err() {
            return fail(&[b"Authentication failure"]);
        }
    }
    if let Some(group) = options.group {
        let groups = read_file(accounts::GROUP).unwrap_or_default();
        match accounts::find_group(&groups, group) {
            Some(id) => account.gid = id,
            None => return fail(&[b"group ", group, b" does not exist"]),
        }
    }
    let mut environment = match options.is_login {
        true => Environment::clean(),
        false => Environment::of_caller(),
    };
    let keeps = options.keeps_environment && !options.is_login;
    if is_root || is_usual_shell(&account) {
        let kept = if keeps {
            environment.get(b"SHELL")
        } else {
            None
        };
        if let Some(shell) = options.shell.or(kept) {
            account.shell = shell.to_vec();
        }
    } else if options.shell.is_some() {
        eprint(b"su: using restricted shell ");
        eprint(&account.shell);
        eprint(b"\n");
    }
    if !keeps {
        environment.set_home(&account);
        if account.uid != 0 || options.is_login {
            environment.set_user(&account);
        }
    }
    if options.is_login && !accounts::enter(&account, &account.home) {
        eprint(b"su: warning: cannot change directory to ");
        eprint(&account.home);
        eprint(b"\n");
    }
    let shell_name = accounts::shell_name(&account.shell, options.is_login);
    let mut shell: Vec<&[u8]> = Vec::from([shell_name.as_slice()]);
    if let Some(command) = options.command {
        shell.extend([b"-c", command]);
    }
    shell.extend(options.rest.iter().skip(1));
    accounts::run_as(&account, &account.shell, &shell, &environment);
    fail(&[b"failed to execute ", &account.shell]);
    127
}

ristux_userland::program_main!(main);
