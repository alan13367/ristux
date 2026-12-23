//! Tries, as a normal user, what the permissions must allow and refuse. Run it
//! as root.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::format;
use core::ptr;
use ristux_userland::{installer_support::cstr, sys};

const EPERM: isize = -1;
const EACCES: isize = -13;
const RDONLY: i32 = 0;
const WRONLY: i32 = 1;
const RDWR: i32 = 2;
const CREATE: i32 = 0o100;
const TRUNCATE: i32 = 0o1000;
const KEEP: u32 = u32::MAX;
const POWER_OFF: usize = 0x4321_fedc;

const USER: u32 = 1000;
const OTHER: u32 = 1001;
const SHARED_GROUP: u32 = 2000;

struct Checks {
    passed: usize,
    failed: usize,
}

impl Checks {
    fn that(&mut self, name: &str, ok: bool) {
        if ok {
            self.passed += 1;
        } else {
            self.failed += 1;
            print(&format!("perm_check: FAILED: {name}\n"));
        }
    }

    fn is(&mut self, name: &str, found: isize, expected: isize) {
        self.that(&format!("{name} ({found})"), found == expected);
    }
}

fn print(text: &str) {
    let _ = sys::write(1, text.as_bytes());
}

fn open(path: &str, flags: i32) -> isize {
    sys::open(cstr(path.as_bytes()).as_ptr(), flags, 0o666)
}

/// Opens and closes a file, and returns 0 or the error.
fn try_open(path: &str, flags: i32) -> isize {
    let fd = open(path, flags);
    if fd < 0 {
        return fd;
    }
    let _ = sys::close(fd as i32);
    0
}

fn write(path: &str, text: &[u8]) -> bool {
    let fd = open(path, WRONLY | CREATE | TRUNCATE);
    let ok = fd >= 0 && sys::write(fd as i32, text) == text.len() as isize;
    let _ = sys::close(fd as i32);
    ok
}

fn read(fd: isize, buffer: &mut [u8]) -> &[u8] {
    let count = sys::read(fd as i32, buffer).max(0) as usize;
    &buffer[..count]
}

/// Mode, owner and group.
fn stat(path: &str) -> (u32, u32, u32) {
    let mut data = [0u8; 144];
    if sys::stat(cstr(path.as_bytes()).as_ptr(), data.as_mut_ptr()) < 0 {
        return (0, KEEP, KEEP);
    }
    let field =
        |at: usize| u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
    (field(24) & 0o7777, field(28), field(32))
}

fn one(call: fn(*const u8) -> isize, path: &str) -> isize {
    call(cstr(path.as_bytes()).as_ptr())
}

fn two(call: fn(*const u8, *const u8) -> isize, from: &str, to: &str) -> isize {
    call(cstr(from.as_bytes()).as_ptr(), cstr(to.as_bytes()).as_ptr())
}

fn mkdir(path: &str, mode: u32) -> isize {
    sys::mkdir(cstr(path.as_bytes()).as_ptr(), mode)
}

fn chmod(path: &str, mode: u32) -> isize {
    sys::chmod(cstr(path.as_bytes()).as_ptr(), mode)
}

fn chown(path: &str, uid: u32, gid: u32) -> isize {
    sys::chown(cstr(path.as_bytes()).as_ptr(), uid, gid)
}

/// Runs checks in a child process with the rights of a user.
fn as_user(checks: &mut Checks, uid: u32, groups: &[u32], run: fn(&mut Checks)) {
    let mut pipe = [0i32; 2];
    if sys::pipe(pipe.as_mut_ptr()) < 0 {
        return checks.that("pipe", false);
    }
    let pid = sys::fork();
    if pid == 0 {
        let mut own = Checks {
            passed: 0,
            failed: 0,
        };
        let changed = sys::setgroups(groups) >= 0 && sys::setgid(uid) >= 0 && sys::setuid(uid) >= 0;
        own.that("become a normal user", changed);
        if changed {
            run(&mut own);
        }
        let _ = sys::write(pipe[1], &[own.passed as u8, own.failed as u8]);
        sys::exit(0);
    }
    let _ = sys::close(pipe[1]);
    let mut counts = [0u8; 2];
    let complete = sys::read(pipe[0], &mut counts) == 2;
    let _ = sys::close(pipe[0]);
    let mut status = 0;
    let _ = sys::wait4(pid, &raw mut status, 0, 0);
    checks.that("the child finished", complete);
    checks.passed += usize::from(counts[0]);
    checks.failed += usize::from(counts[1]);
}

/// Runs a program and returns its exit code.
fn run(path: &str) -> i32 {
    let pid = sys::fork();
    if pid == 0 {
        let path = cstr(path.as_bytes());
        let none = [ptr::null()];
        let _ = sys::execve(
            path.as_ptr(),
            [path.as_ptr(), ptr::null()].as_ptr(),
            none.as_ptr(),
        );
        sys::exit(99);
    }
    let mut status = 0;
    let _ = sys::wait4(pid, &raw mut status, 0, 0);
    sys::exit_code(status)
}

fn as_owner(checks: &mut Checks) {
    // Files of the system.
    checks.is("read /etc/passwd", try_open("/etc/passwd", RDONLY), 0);
    checks.is("write /etc/passwd", try_open("/etc/passwd", WRONLY), EACCES);
    checks.is("read /etc/shadow", try_open("/etc/shadow", RDONLY), EACCES);
    checks.is(
        "create in /etc",
        try_open("/etc/new", WRONLY | CREATE),
        EACCES,
    );
    checks.is("delete in /etc", one(sys::unlink, "/etc/passwd"), EACCES);
    checks.is(
        "rename in /etc",
        two(sys::rename, "/etc/passwd", "/etc/p"),
        EACCES,
    );
    checks.is("chmod /etc/shadow", chmod("/etc/shadow", 0o666), EPERM);
    checks.is(
        "truncate",
        sys::truncate(b"/etc/passwd\0".as_ptr(), 0),
        EACCES,
    );
    for disk in ["/dev/vda", "/dev/sda"] {
        let found = try_open(disk, RDONLY);
        checks.that(&format!("read {disk} ({found})"), found < 0);
    }
    checks.is(
        "read the keyboard",
        try_open("/dev/keyboard", RDONLY),
        EACCES,
    );
    checks.is("use /dev/null", try_open("/dev/null", RDWR), 0);
    let emptied = try_open("/dev/null", WRONLY | CREATE | TRUNCATE);
    checks.is("empty /dev/null", emptied, 0);
    checks.is("power off", sys::reboot(POWER_OFF), EPERM);

    // Directories that nobody else may enter.
    checks.is(
        "read in a closed directory",
        try_open("/root/pc/open", RDONLY),
        EACCES,
    );
    checks.is(
        "stat in a closed directory",
        stat_error("/root/pc/open"),
        EACCES,
    );
    checks.is("enter a closed directory", one(sys::chdir, "/root"), EACCES);
    checks.is("list a closed directory", try_open("/root", RDONLY), EACCES);
    let access = sys::access(b"/root/pc/open\0".as_ptr(), 0);
    checks.is("access in a closed directory", access, EACCES);
    checks.is(
        "run in a closed directory",
        run("/root/pc/program") as isize,
        99,
    );
    let link = two(sys::symlink, "/root/pc/open", "/home/pc/link");
    checks.is("make a link", link, 0);
    checks.is(
        "read through a link",
        try_open("/home/pc/link", RDONLY),
        EACCES,
    );

    // A directory with x but without r, and with r but without x.
    checks.is(
        "read in a hidden directory",
        try_open("/home/pcx/file", RDONLY),
        0,
    );
    checks.is(
        "list a hidden directory",
        try_open("/home/pcx", RDONLY),
        EACCES,
    );
    checks.is(
        "list a readable directory",
        try_open("/home/pcr", RDONLY),
        0,
    );
    checks.is(
        "read in a readable directory",
        try_open("/home/pcr/file", RDONLY),
        EACCES,
    );

    // Own files.
    checks.that("create", write("/home/pc/file", b"mine"));
    checks.that(
        "owner of a new file",
        stat("/home/pc/file") == (0o644, USER, USER),
    );
    checks.is("chmod", chmod("/home/pc/file", 0o200), 0);
    checks.is("read without r", try_open("/home/pc/file", RDONLY), EACCES);
    checks.is("write with w", try_open("/home/pc/file", WRONLY), 0);
    let _ = chmod("/home/pc/file", 0o444);
    checks.is("write without w", try_open("/home/pc/file", WRONLY), EACCES);
    let _ = chmod("/home/pc/file", 0o644);
    checks.is("run without x", run("/home/pc/file") as isize, 99);
    checks.is(
        "give a file away",
        chown("/home/pc/file", OTHER, KEEP),
        EPERM,
    );
    checks.is(
        "give to a foreign group",
        chown("/home/pc/file", KEEP, 0),
        EPERM,
    );
    checks.is(
        "give to an own group",
        chown("/home/pc/file", KEEP, SHARED_GROUP),
        0,
    );
    checks.that("the new group", stat("/home/pc/file").2 == SHARED_GROUP);
    let _ = sys::umask(0o077);
    checks.that("create with a mask", write("/home/pc/masked", b"x"));
    checks.that("mode with a mask", stat("/home/pc/masked").0 == 0o600);
    let _ = sys::umask(0o022);

    // An open file stays the same file.
    let mut buffer = [0u8; 64];
    let fd = open("/home/pc/file", RDWR);
    checks.is("delete an open file", one(sys::unlink, "/home/pc/file"), 0);
    checks.that("read a deleted file", read(fd, &mut buffer) == b"mine");
    let _ = two(sys::symlink, "/etc/shadow", "/home/pc/file");
    let _ = sys::lseek(fd as i32, 0, 0);
    checks.that(
        "an open file after a swap",
        read(fd, &mut buffer) == b"mine",
    );
    let _ = sys::lseek(fd as i32, 0, 0);
    let _ = sys::write(fd as i32, b"MINE");
    checks.is("fchmod after a swap", sys::fchmod(fd as i32, 0o600), 0);
    let _ = sys::close(fd as i32);
    let _ = one(sys::unlink, "/home/pc/file");
    let _ = mkdir("/home/pc/dir", 0o755);
    let fd = open("/home/pc/dir", RDONLY);
    let _ = one(sys::rmdir, "/home/pc/dir");
    let _ = two(sys::symlink, "/root/pc", "/home/pc/dir");
    let count = sys::getdents64(fd as i32, &mut buffer).max(0) as usize;
    let shown = buffer[..count].windows(4).any(|name| name == b"open");
    checks.that("list an open directory after a swap", !shown);
    let _ = sys::close(fd as i32);
    let fd = open("/home/pc/new", WRONLY | CREATE);
    checks.that(
        "read through a write-only file",
        sys::read(fd as i32, &mut buffer) < 0,
    );
    let _ = sys::close(fd as i32);

    // Shared directories.
    checks.that("create in /tmp", write("/tmp/pc-user", b"x"));
    checks.is(
        "delete a file of root in /tmp",
        one(sys::unlink, "/tmp/pc-root"),
        EPERM,
    );
    let moved = two(sys::rename, "/tmp/pc-root", "/tmp/pc-moved");
    checks.is("rename a file of root in /tmp", moved, EPERM);
    let replaced = two(sys::rename, "/tmp/pc-user", "/tmp/pc-root");
    checks.is("replace a file of root in /tmp", replaced, EPERM);
    checks.is(
        "delete in a sticky directory",
        one(sys::unlink, "/home/pcs/root"),
        EPERM,
    );
    checks.that("create for a group", write("/home/pcg/file", b"x"));
    checks.that(
        "group of the directory",
        stat("/home/pcg/file").2 == SHARED_GROUP,
    );
    checks.is("directory for a group", mkdir("/home/pcg/dir", 0o755), 0);
    checks.that(
        "setgid goes on",
        stat("/home/pcg/dir") == (0o2755, USER, SHARED_GROUP),
    );

    // Programs with the rights of their owner.
    checks.is("a setuid program", run("/home/pcx/suid") as isize, 0);
    checks.is(
        "write to a setuid program",
        try_open("/home/pcx/suid", WRONLY),
        0,
    );
    checks.that("writing removes setuid", stat("/home/pcx/suid").0 == 0o777);
    checks.is("become root", sys::setuid(0), EPERM);
    checks.that("join a group", sys::setgroups(&[0]) < 0);
    checks.is("stop init", sys::kill(1, 9), EPERM);
    checks.is("mount", two(mount, "/dev/vda", "/"), EPERM);
}

fn mount(source: *const u8, target: *const u8) -> isize {
    sys::mount(source, target, b"ext2\0".as_ptr())
}

fn stat_error(path: &str) -> isize {
    let mut data = [0u8; 144];
    sys::stat(cstr(path.as_bytes()).as_ptr(), data.as_mut_ptr())
}

fn as_other(checks: &mut Checks) {
    checks.is(
        "delete a file of another user",
        one(sys::unlink, "/home/pcg/file"),
        EACCES,
    );
    checks.is(
        "write a file of another user",
        try_open("/home/pcg/file", WRONLY),
        EACCES,
    );
    checks.is("read a file for all", try_open("/home/pcg/file", RDONLY), 0);
    checks.is(
        "read a private file",
        try_open("/home/pc/masked", RDONLY),
        EACCES,
    );
    checks.is(
        "enter without the group",
        one(sys::chdir, "/home/pcm"),
        EACCES,
    );
}

fn as_member(checks: &mut Checks) {
    checks.is("enter with the group", one(sys::chdir, "/home/pcm"), 0);
}

/// What a process sees whose root is a directory. Returns the number of what is wrong.
fn confined() -> i32 {
    const ENOENT: isize = -2;
    const ENOTDIR: isize = -20;
    let cwd = || {
        let mut path = [0; 64];
        let len = sys::getcwd(path.as_mut_ptr(), path.len());
        (len, path)
    };
    let pid = sys::fork();
    if pid == 0 {
        let outside = open("/home", RDONLY) as i32;
        let steps = [
            one(sys::chroot, "/home/pcg/file") == ENOTDIR,
            one(sys::chroot, "/home/missing") == ENOENT,
            two(sys::symlink, "/", "/home/pcs/link") == 0,
            one(sys::chdir, "/home/pcs") == 0,
            one(sys::chroot, "/home/pcs") == 0,
            try_open("/root", RDONLY) == 0, // The file of `prepare`.
            try_open("/bin/sh", RDONLY) == ENOENT,
            // Neither `..` nor a link leads out of it.
            try_open("/../../home/pcs/root", RDONLY) == ENOENT,
            try_open("../root", RDONLY) == 0,
            try_open("link/root", RDONLY) == 0,
            cwd().1.starts_with(b"/\0"),
            run("/bin/true") == 99,
            // Those that were open before still are, as on Linux.
            sys::fchdir(outside) == 0,
            try_open("pcs/root", RDONLY) == 0,
            cwd().0 == ENOENT,
            one(sys::chdir, "/") == 0,
            sys::setresuid(USER, USER, USER) == 0,
            one(sys::chroot, "/") == EPERM,
        ];
        let wrong = steps.iter().position(|ok| !ok);
        sys::exit(wrong.map_or(0, |index| index as i32 + 1));
    }
    let mut status = -1;
    let _ = sys::wait4(pid, &mut status, 0, 0);
    let _ = one(sys::unlink, "/home/pcs/link");
    sys::exit_code(status)
}

fn copy(from: &str, to: &str) -> bool {
    let (input, output) = (open(from, RDONLY), open(to, WRONLY | CREATE | TRUNCATE));
    let mut buffer = [0u8; 16384];
    let mut ok = input >= 0 && output >= 0;
    while ok {
        let count = sys::read(input as i32, &mut buffer);
        if count <= 0 {
            ok = count == 0;
            break;
        }
        ok = sys::write(output as i32, &buffer[..count as usize]) == count;
    }
    let _ = sys::close(input as i32);
    let _ = sys::close(output as i32);
    ok
}

fn prepare() -> bool {
    mkdir("/root/pc", 0o755) == 0
        && write("/root/pc/open", b"secret")
        && copy("/bin/true", "/root/pc/program")
        && chmod("/root/pc/program", 0o755) == 0
        && mkdir("/home/pc", 0o755) == 0
        && chown("/home/pc", USER, USER) == 0
        && mkdir("/home/pcx", 0o711) == 0
        && write("/home/pcx/file", b"x")
        && copy("/bin/perm_check", "/home/pcx/suid")
        && chmod("/home/pcx/suid", 0o4777) == 0
        && mkdir("/home/pcr", 0o744) == 0
        && write("/home/pcr/file", b"x")
        && mkdir("/home/pcs", 0o755) == 0
        && chmod("/home/pcs", 0o1777) == 0
        && write("/home/pcs/root", b"x")
        && mkdir("/home/pcg", 0o755) == 0
        && chown("/home/pcg", KEEP, SHARED_GROUP) == 0
        && chmod("/home/pcg", 0o2775) == 0
        && mkdir("/home/pcm", 0o750) == 0
        && chown("/home/pcm", KEEP, SHARED_GROUP) == 0
        && write("/tmp/pc-root", b"x")
}

fn clean() {
    for file in [
        "/root/pc/open",
        "/root/pc/program",
        "/home/pc/link",
        "/home/pc/masked",
        "/home/pc/file",
        "/home/pc/dir",
        "/home/pc/new",
        "/home/pcx/file",
        "/home/pcx/suid",
        "/home/pcr/file",
        "/home/pcs/root",
        "/home/pcg/file",
        "/tmp/pc-root",
        "/tmp/pc-user",
    ] {
        let _ = one(sys::unlink, file);
    }
    for directory in [
        "/root/pc",
        "/home/pc",
        "/home/pcx",
        "/home/pcr",
        "/home/pcs",
        "/home/pcg/dir",
        "/home/pcg",
        "/home/pcm",
    ] {
        let _ = one(sys::rmdir, directory);
    }
}

fn main(args: &[&[u8]]) -> i32 {
    // The copy with the setuid bit: is it root, for a user who is not?
    if args.first().is_some_and(|name| name.ends_with(b"suid")) {
        return i32::from(sys::geteuid() != 0 || sys::getuid() != USER as isize);
    }
    if sys::getuid() != 0 {
        print("perm_check: run this as root\n");
        return 2;
    }
    clean();
    let mut checks = Checks {
        passed: 0,
        failed: 0,
    };
    checks.that("prepare the files", prepare());
    as_user(&mut checks, USER, &[USER, SHARED_GROUP], as_owner);
    as_user(&mut checks, OTHER, &[OTHER], as_other);
    as_user(&mut checks, OTHER, &[OTHER, SHARED_GROUP], as_member);
    checks.is("chroot", confined() as isize, 0);
    // Root needs one execute bit to run a file, and no other permission.
    checks.is("root runs without x", run("/home/pcs/root") as isize, 99);
    checks.is(
        "root reads without r",
        try_open("/home/pc/masked", RDONLY),
        0,
    );
    clean();
    print(&format!(
        "perm_check: {} passed, {} failed\n",
        checks.passed, checks.failed
    ));
    i32::from(checks.failed != 0)
}

ristux_userland::program_main!(main);
