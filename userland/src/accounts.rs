//! User accounts: `/etc/passwd`, `/etc/group` and `/etc/shadow`.

use alloc::{format, vec::Vec};
use core::ptr;

use crate::{
    installer_support::{
        chmod, chown, cstr, eprint, fill_random, print, read_file, read_password, write_file,
    },
    password, sys,
};

pub const PASSWD: &[u8] = b"/etc/passwd";
pub const GROUP: &[u8] = b"/etc/group";
pub const SHADOW: &[u8] = b"/etc/shadow";
/// Only root and the group `shadow` may read the hashes, as on Debian.
const SHADOW_MODE: u32 = 0o640;
const SHADOW_GROUP: &[u8] = b"shadow";
/// Members of this group may use `sudo`.
pub const ADMIN_GROUP: &[u8] = b"sudo";
/// The most groups that the kernel accepts for a process.
const MAX_GROUPS: usize = 32;
const F_GETFD: i32 = 1;

pub struct Account {
    pub name: Vec<u8>,
    pub uid: u32,
    pub gid: u32,
    pub home: Vec<u8>,
    pub shell: Vec<u8>,
}

/// Name of a user, from the contents of `/etc/passwd`, or of a group, from
/// `/etc/group`. Both have the number in the third field.
pub fn name_of(file: &[u8], id: u32) -> Option<&[u8]> {
    file.split(|byte| *byte == b'\n').find_map(|line| {
        let mut fields = line.split(|byte| *byte == b':');
        let name = fields.next()?;
        (parse_u32(fields.nth(1)?)? == id).then_some(name)
    })
}

pub fn parse_u32(bytes: &[u8]) -> Option<u32> {
    let mut value = 0u32;
    if bytes.is_empty() {
        return None;
    }
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as u32)?;
    }
    Some(value)
}

pub fn find_account(passwd: &[u8], name: &[u8]) -> Option<Account> {
    for line in passwd.split(|byte| *byte == b'\n') {
        let fields = fields(line);
        if fields.len() < 7 || fields[0] != name {
            continue;
        }
        return Some(Account {
            name: fields[0].to_vec(),
            uid: parse_u32(fields[2])?,
            gid: parse_u32(fields[3])?,
            home: fields[5].to_vec(),
            shell: fields[6].to_vec(),
        });
    }
    None
}

/// The account that started the program, whatever rights the program has.
pub fn caller() -> Option<Account> {
    let passwd = read_file(PASSWD)?;
    let name = name_of(&passwd, sys::getuid() as u32)?;
    find_account(&passwd, name)
}

/// The groups of a user: their own, and those that list them in `/etc/group`.
pub fn groups_of(account: &Account) -> Vec<u32> {
    let mut groups = Vec::from([account.gid]);
    let file = read_file(GROUP).unwrap_or_default();
    for line in file.split(|byte| *byte == b'\n') {
        let fields = fields(line);
        if fields.len() >= 4
            && has_member(fields[3], &account.name)
            && let Some(id) = parse_u32(fields[2])
            && !groups.contains(&id)
        {
            groups.push(id);
        }
    }
    groups.truncate(MAX_GROUPS);
    groups
}

pub fn has_member(members: &[u8], name: &[u8]) -> bool {
    members
        .split(|byte| *byte == b',')
        .any(|member| member == name)
}

pub fn fields(line: &[u8]) -> Vec<&[u8]> {
    line.split(|byte| *byte == b':').collect()
}

/// Gives up all other rights, for good.
fn become_user(account: &Account) -> bool {
    sys::setgroups(&groups_of(account)) >= 0
        && sys::setgid(account.gid) >= 0
        && sys::setuid(account.uid) >= 0
}

/// Runs a program as a user, with a clean environment, which only keeps the kind of the
/// terminal. Returns only if that fails.
pub fn run_as(account: &Account, program: &[u8], args: &[&[u8]], extra: &[(&[u8], &[u8])]) {
    if !become_user(account) {
        eprint(b"cannot change to the user\n");
        return;
    }
    let args: Vec<Vec<u8>> = args.iter().map(|arg| cstr(arg)).collect();
    let mut argv: Vec<*const u8> = args.iter().map(|arg| arg.as_ptr()).collect();
    argv.push(ptr::null());
    let fixed: [(&[u8], &[u8]); 5] = [
        (b"USER", &account.name),
        (b"LOGNAME", &account.name),
        (b"HOME", &account.home),
        (b"SHELL", &account.shell),
        (b"PATH", b"/bin"),
    ];
    let env: Vec<Vec<u8>> = fixed
        .iter()
        .chain(extra)
        .map(|(name, value)| [*name, b"=", *value, b"\0"].concat())
        .chain(
            crate::environment()
                .into_iter()
                .filter(|entry| entry.starts_with(b"TERM=") && entry.len() < 64)
                .map(cstr),
        )
        .collect();
    let mut envp: Vec<*const u8> = env.iter().map(|entry| entry.as_ptr()).collect();
    envp.push(ptr::null());
    let _ = sys::execve(cstr(program).as_ptr(), argv.as_ptr(), envp.as_ptr());
}

/// Starts the shell of a user in their home directory.
pub fn run_shell(account: &Account, login: bool) {
    let name = account.shell.rsplit(|byte| *byte == b'/').next();
    let name = [if login { &b"-"[..] } else { b"" }, name.unwrap_or(b"sh")].concat();
    // Only the user may be allowed to enter the directory.
    let groups = groups_of(account);
    if sys::setgroups(&groups) >= 0 && sys::setresuid(u32::MAX, account.uid, u32::MAX) >= 0 {
        if sys::chdir(cstr(&account.home).as_ptr()) < 0 {
            let _ = sys::chdir(b"/\0".as_ptr());
        }
        let _ = sys::setresuid(u32::MAX, 0, u32::MAX);
    }
    run_as(account, &account.shell, &[&name], &[]);
}

/// A setuid program must not write to a file that took the number of a closed
/// standard descriptor.
pub fn standard_files_open() -> bool {
    (0..3).all(|fd| sys::fcntl(fd, F_GETFD, 0) >= 0)
}

pub fn hash_password(password: &[u8]) -> Option<Vec<u8>> {
    let mut salt = [0u8; 16];
    fill_random(&mut salt).then(|| password::hash(password, &salt))
}

/// Replaces a file of the system as a whole. Nobody sees half of it, and its
/// owner does not depend on who runs the program.
fn replace_file(path: &[u8], data: &[u8], group: u32, mode: u32) -> bool {
    let new = [path, b".new"].concat();
    let _ = sys::unlink(cstr(&new).as_ptr());
    // The hashes are written only once nobody else can open the file.
    write_file(&new, &[], 0o600)
        && chown(&new, 0, group)
        && write_file(&new, data, 0o600)
        && chmod(&new, mode)
        && save(&new)
        && sys::rename(cstr(&new).as_ptr(), cstr(path).as_ptr()) >= 0
}

/// Waits until a file is on the disk, so that a power cut leaves the old or the
/// new version, and never an empty one.
fn save(path: &[u8]) -> bool {
    let fd = sys::open(cstr(path).as_ptr(), 0, 0) as i32;
    let saved = sys::fsync(fd) >= 0;
    let _ = sys::close(fd);
    saved
}

/// Writes `/etc/passwd`, `/etc/group` or `/etc/shadow`.
pub fn write_account_file(path: &[u8], data: &[u8]) -> bool {
    // Without the first slash, this is about the system in the current directory,
    // which is being installed.
    let is_relative = !path.starts_with(b"/");
    let here = |path: &'static [u8]| if is_relative { &path[1..] } else { path };
    if path != here(SHADOW) {
        return replace_file(path, data, 0, 0o644);
    }
    let groups = read_file(here(GROUP)).unwrap_or_default();
    let group = find_group(&groups, SHADOW_GROUP).unwrap_or(0);
    replace_file(path, data, group, SHADOW_MODE)
}

pub fn find_group(file: &[u8], name: &[u8]) -> Option<u32> {
    file.split(|byte| *byte == b'\n')
        .map(fields)
        .find(|line| line.len() >= 3 && line[0] == name)
        .and_then(|line| parse_u32(line[2]))
}

/// Changes each line of an account file. A line for which `change` returns
/// nothing is removed.
pub fn edit_file(
    path: &[u8],
    mut change: impl FnMut(&[u8]) -> Option<Vec<u8>>,
    added: &[u8],
) -> bool {
    let Some(old) = read_file(path) else {
        return false;
    };
    let mut new = Vec::with_capacity(old.len() + added.len() + 1);
    for line in old
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        if let Some(line) = change(line) {
            new.extend_from_slice(&line);
            new.push(b'\n');
        }
    }
    new.extend_from_slice(added);
    write_account_file(path, &new)
}

/// Days since 1970, or nothing if the clock is not set.
pub fn today() -> Option<u32> {
    u32::try_from(sys::time() / 86400)
        .ok()
        .filter(|day| *day > 0)
}

/// A line of `/etc/shadow`, with the fields that Linux defines.
pub struct Shadow {
    pub name: Vec<u8>,
    /// Empty: no password is needed. Starts with `!`: no password works.
    pub hash: Vec<u8>,
    /// Day of the last change. 0 asks for a new password at the next login, and
    /// nothing turns the limits below off.
    pub changed: Option<u32>,
    pub min_days: Option<u32>,
    pub max_days: Option<u32>,
    pub warn_days: Option<u32>,
    /// Days that an expired password still works.
    pub inactive_days: Option<u32>,
    /// Day on which the account closes.
    pub expires: Option<u32>,
}

impl Shadow {
    pub fn new(name: &[u8], hash: Vec<u8>) -> Self {
        Self {
            name: name.to_vec(),
            hash,
            changed: today(),
            min_days: Some(0),
            max_days: Some(99999),
            warn_days: Some(7),
            inactive_days: None,
            expires: None,
        }
    }

    fn parse(line: &[u8]) -> Option<Self> {
        let fields = fields(line);
        let number = |index: usize| fields.get(index).and_then(|field| parse_u32(field));
        Some(Self {
            name: fields[0].to_vec(),
            hash: fields.get(1)?.to_vec(),
            changed: number(2),
            min_days: number(3),
            max_days: number(4),
            warn_days: number(5),
            inactive_days: number(6),
            expires: number(7),
        })
    }

    pub fn find(name: &[u8]) -> Option<Self> {
        read_file(SHADOW)?
            .split(|byte| *byte == b'\n')
            .filter_map(Self::parse)
            .find(|entry| entry.name == name)
    }

    pub fn line(&self) -> Vec<u8> {
        let mut out = [&self.name[..], b":", &self.hash].concat();
        for number in [
            self.changed,
            self.min_days,
            self.max_days,
            self.warn_days,
            self.inactive_days,
            self.expires,
        ] {
            out.push(b':');
            if let Some(number) = number {
                out.extend_from_slice(format!("{number}").as_bytes());
            }
        }
        out.push(b':');
        out
    }

    /// Writes the entry over the one with the same name.
    pub fn save(&self) -> bool {
        let mut found = false;
        edit_file(
            SHADOW,
            |line| {
                if fields(line)[0] != self.name {
                    return Some(line.to_vec());
                }
                found = true;
                Some(self.line())
            },
            b"",
        ) && found
    }

    pub fn is_locked(&self) -> bool {
        self.hash.starts_with(b"!") || self.hash.starts_with(b"*")
    }

    pub fn set_password(&mut self, password: &[u8]) -> bool {
        let Some(hash) = hash_password(password) else {
            return false;
        };
        self.hash = hash;
        self.changed = today();
        self.save()
    }

    /// Whether the account, or a password that nobody renewed, is too old to use.
    fn is_closed(&self) -> bool {
        let Some(today) = today() else {
            return false;
        };
        let password_end = match (self.changed, self.max_days, self.inactive_days) {
            (Some(changed), Some(max), Some(inactive)) if changed > 0 => {
                changed.saturating_add(max).saturating_add(inactive)
            }
            _ => u32::MAX,
        };
        self.expires.is_some_and(|day| day <= today) || password_end < today
    }

    pub fn needs_new_password(&self) -> bool {
        match (self.changed, self.max_days, today()) {
            (Some(0), _, _) => true,
            (Some(changed), Some(max), Some(today)) => changed.saturating_add(max) < today,
            _ => false,
        }
    }

    /// Whether the user has to wait before another change.
    pub fn is_too_new(&self) -> bool {
        match (self.changed, self.min_days, today()) {
            (Some(changed), Some(min), Some(today)) if changed > 0 => {
                today < changed.saturating_add(min)
            }
            _ => false,
        }
    }
}

/// Asks for the password, if the account has one, and returns its entry if the
/// account may be used.
pub fn authenticate(name: &[u8]) -> Option<Shadow> {
    let entry = Shadow::find(name)?;
    if !entry.hash.is_empty() {
        print(b"Password: ");
        let password = read_password();
        print(b"\n");
        if !password::verify(&entry.hash, &password) {
            let _ = sys::nanosleep(&sys::Timespec {
                tv_sec: 2,
                tv_nsec: 0,
            });
            return None;
        }
    }
    if entry.is_closed() {
        eprint(b"This account has expired.\n");
        return None;
    }
    Some(entry)
}
