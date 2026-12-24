//! `useradd`, `userdel`, `usermod`, `groupadd` and `groupdel`.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, vec::Vec};
use core::ptr;
use ristux_userland::{
    accounts::{self, Account, GROUP, PASSWD, SHADOW, Shadow, edit_file, fields, parse_u32},
    installer_support as support, sys,
};

const FIRST_ID: u32 = 1000;

type Result<T = ()> = core::result::Result<T, &'static [u8]>;

fn check(ok: bool, message: &'static [u8]) -> Result {
    ok.then_some(()).ok_or(message)
}

fn read(path: &[u8]) -> Vec<u8> {
    support::read_file(path).unwrap_or_default()
}

fn has_name(file: &[u8], name: &[u8]) -> bool {
    file.split(|byte| *byte == b'\n')
        .any(|line| fields(line)[0] == name)
}

/// The first number that neither a user nor a group has.
fn free_id() -> u32 {
    let (users, groups) = (read(PASSWD), read(GROUP));
    let used = |file: &[u8], id| accounts::name_of(file, id).is_some();
    (FIRST_ID..)
        .find(|id| !used(&users, *id) && !used(&groups, *id))
        .unwrap_or(u32::MAX)
}

fn account(name: &[u8]) -> Result<Account> {
    accounts::find_account(&read(PASSWD), name).ok_or(b"unknown user")
}

fn check_groups(list: &[u8]) -> Result {
    let groups = read(GROUP);
    check(
        list.split(|byte| *byte == b',')
            .all(|name| !name.is_empty() && has_name(&groups, name)),
        b"unknown group",
    )
}

/// Puts a user in the listed groups, and takes them out of the others unless
/// `keep` is set.
fn set_groups(user: &[u8], list: &[u8], keep: bool) -> Result {
    let change = |line: &[u8]| {
        let mut parts = fields(line);
        if parts.len() < 4 {
            return Some(Vec::from(line));
        }
        let member = accounts::has_member(parts[3], user);
        let wanted = accounts::has_member(list, parts[0]) || (keep && member);
        let mut members: Vec<&[u8]> = parts[3]
            .split(|byte| *byte == b',')
            .filter(|name| !name.is_empty() && (wanted || *name != user))
            .collect();
        if wanted && !member {
            members.push(user);
        }
        let members = members.join(&b',');
        parts[3] = &members;
        Some(parts.join(&b':'))
    };
    check(edit_file(GROUP, change, b""), b"cannot write /etc/group")
}

fn add_group(name: &[u8], id: u32) -> Result {
    check(support::valid_username(name), b"invalid name")?;
    check(!has_name(&read(GROUP), name), b"the group already exists")?;
    let line = [name, format!(":x:{id}:\n").as_bytes()].concat();
    let keep = |line: &[u8]| Some(Vec::from(line));
    check(edit_file(GROUP, keep, &line), b"cannot write /etc/group")
}

fn add_user(name: &[u8], groups: Option<&[u8]>) -> Result {
    check(support::valid_username(name), b"invalid name")?;
    check(!has_name(&read(PASSWD), name), b"the user already exists")?;
    if let Some(groups) = groups {
        check_groups(groups)?;
    }
    let id = free_id();
    add_group(name, id)?;
    let home = support::path_with_name(b"/home", name);
    let keep = |line: &[u8]| Some(Vec::from(line));
    // No password opens the account until `passwd` sets one.
    let mut shadow = Shadow::new(name, b"!".to_vec()).line();
    shadow.push(b'\n');
    check(
        edit_file(SHADOW, keep, &shadow),
        b"cannot write /etc/shadow",
    )?;
    let ids = format!(":x:{id}:{id}:");
    let user = [name, ids.as_bytes(), name, b":", &home, b":/bin/bash\n"].concat();
    check(edit_file(PASSWD, keep, &user), b"cannot write /etc/passwd")?;
    if let Some(groups) = groups {
        set_groups(name, groups, true)?;
    }
    check(
        support::mkdir(&home, 0o750) && support::chown(&home, id, id),
        b"cannot create the home directory",
    )
}

fn delete_user(name: &[u8], delete_home: bool) -> Result {
    let user = account(name)?;
    check(user.uid != 0, b"root cannot be deleted")?;
    let others = |line: &[u8]| (fields(line)[0] != name).then(|| Vec::from(line));
    // The password goes first, so that a failure never leaves a usable account.
    check(
        edit_file(SHADOW, others, b"") && edit_file(PASSWD, others, b""),
        b"cannot change the account files",
    )?;
    set_groups(name, b"", false)?;
    if accounts::name_of(&read(GROUP), user.gid) == Some(name) {
        delete_group(name)?;
    }
    if delete_home && user.home.starts_with(b"/home/") && user.home.len() > 6 {
        check(remove_tree(&user.home), b"cannot delete the home directory")?;
    }
    Ok(())
}

fn delete_group(name: &[u8]) -> Result {
    let file = read(GROUP);
    let id = accounts::find_group(&file, name).ok_or(&b"unknown group"[..])?;
    check(id >= FIRST_ID, b"the system needs this group")?;
    let users = read(PASSWD);
    let is_primary = users.split(|byte| *byte == b'\n').any(|line| {
        let fields = fields(line);
        fields.len() >= 4 && parse_u32(fields[3]) == Some(id)
    });
    check(!is_primary, b"it is the main group of a user")?;
    let others = |line: &[u8]| (fields(line)[0] != name).then(|| Vec::from(line));
    check(edit_file(GROUP, others, b""), b"cannot write /etc/group")
}

fn remove_tree(path: &[u8]) -> bool {
    let path = support::cstr(path);
    let argv = [
        b"rm\0".as_ptr(),
        b"-r\0".as_ptr(),
        path.as_ptr(),
        ptr::null(),
    ];
    let pid = sys::fork();
    if pid == 0 {
        let _ = sys::execve(b"/bin/rm\0".as_ptr(), argv.as_ptr(), [ptr::null()].as_ptr());
        sys::exit(127);
    }
    let mut status = 0;
    pid > 0 && sys::wait4(pid, &raw mut status, 0, 0) == pid && status == 0
}

fn run(command: &[u8], args: &[&[u8]]) -> Result {
    match (command, args) {
        (b"useradd", [name]) | (b"useradd", [b"-m", name]) => add_user(name, None),
        (b"useradd", [b"-G", groups, name] | [b"-m", b"-G", groups, name]) => {
            add_user(name, Some(groups))
        }
        (b"userdel", [b"-r", name]) => delete_user(name, true),
        (b"userdel", [name]) => delete_user(name, false),
        (b"usermod", [flags @ (b"-aG" | b"-G"), groups, name]) => {
            account(name)?;
            check_groups(groups)?;
            set_groups(name, groups, *flags == b"-aG")
        }
        (b"groupadd", [name]) => add_group(name, free_id()),
        (b"groupdel", [name]) => delete_group(name),
        _ => Err(b"usage: useradd [-G GROUP,...] NAME | userdel [-r] NAME | usermod -aG|-G GROUP,... NAME | groupadd NAME | groupdel NAME"),
    }
}

fn main(args: &[&[u8]]) -> i32 {
    let command = args.first().copied().unwrap_or_default();
    let command = command
        .rsplit(|byte| *byte == b'/')
        .next()
        .unwrap_or(command);
    let result = if sys::geteuid() == 0 {
        run(command, args.get(1..).unwrap_or_default())
    } else {
        Err(&b"only root can do this"[..])
    };
    let Err(message) = result else {
        return 0;
    };
    support::eprint(command);
    support::eprint(b": ");
    support::eprint(message);
    support::eprint(b"\n");
    1
}

ristux_userland::program_main!(main);
