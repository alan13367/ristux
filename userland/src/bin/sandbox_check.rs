//! Checks that programs in a sandbox reach nothing that they may not, and that nothing of
//! them is left when it ends.
//!
//! `sandbox_check` runs all checks, and `sandbox_check verbose` also shows those that pass.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String, vec, vec::Vec};
use core::ptr;
use ristux_userland::{
    checks::{Checks, close, exited, millis, pipe, sleep, spawn, wait},
    installer_support::cstr,
    sys::{self, SandboxUsage, SockAddrIn},
};

const EPERM: isize = -1;
const ENOENT: isize = -2;
const ESRCH: isize = -3;
const EBADF: isize = -9;
const EAGAIN: isize = -11;
const EACCES: isize = -13;
const EFAULT: isize = -14;
const EBUSY: isize = -16;
const EXDEV: isize = -18;
const ENOTDIR: isize = -20;
const EINVAL: isize = -22;
const ENOSPC: isize = -28;
const EROFS: isize = -30;
const EUSERS: isize = -87;
const ENETUNREACH: isize = -101;
const EADDRINUSE: isize = -98;
const ECONNREFUSED: isize = -111;
const ECANCELED: isize = -125;

const READ_ONLY: i32 = 0;
const WRITE_ONLY: i32 = 1;
const READ_WRITE: i32 = 2;
const CREATE: i32 = 0o100;
const TRUNCATE: i32 = 0o1000;
const APPEND: i32 = 0o2000;
const ONLY_PATH: i32 = 0o10000000;
const HERE: i32 = -100;
const NO_FOLLOW: i32 = 0x100;

const READ: u32 = 1;
const WRITE: u32 = 2;
const RUN: u32 = 4;
const ALL: u32 = READ | WRITE | RUN;

const MEMORY: u32 = 1;
const DISK: u32 = 2;
const THREADS: u32 = 3;
const CPUS: u32 = 5;
const NETWORK: u32 = 4;

const SIGKILL: u8 = 9;
const NOHANG: i32 = 1;

const MIB: usize = 1024 * 1024;
/// On the disk.
const PLACE: &str = "/var/sandbox_check";

// Files

fn open(path: &str, flags: i32) -> isize {
    sys::open(cstr(path.as_bytes()).as_ptr(), flags, 0o644)
}

/// Opens and closes a file. Returns 0 or the error.
fn try_open(path: &str, flags: i32) -> isize {
    let fd = open(path, flags);
    if fd < 0 {
        return fd;
    }
    sys::close(fd as i32)
}

fn one(call: fn(*const u8) -> isize, path: &str) -> isize {
    call(cstr(path.as_bytes()).as_ptr())
}

fn two(call: fn(*const u8, *const u8) -> isize, from: &str, to: &str) -> isize {
    call(cstr(from.as_bytes()).as_ptr(), cstr(to.as_bytes()).as_ptr())
}

fn mkdir(path: &str) -> isize {
    sys::mkdir(cstr(path.as_bytes()).as_ptr(), 0o755)
}

fn chmod(path: &str, mode: u32) -> isize {
    sys::chmod(cstr(path.as_bytes()).as_ptr(), mode)
}

fn mode(path: &str) -> u32 {
    let mut data = [0; 144];
    let _ = sys::stat(cstr(path.as_bytes()).as_ptr(), data.as_mut_ptr());
    u32::from_le_bytes([data[24], data[25], data[26], data[27]]) & 0o7777
}

/// Of the file itself, and not of what a link leads to.
fn number(path: &str) -> u64 {
    let mut data = [0; 144];
    let _ = sys::lstat(cstr(path.as_bytes()).as_ptr(), data.as_mut_ptr());
    data[8..16].iter().rev().fold(0, |number, byte| number << 8 | u64::from(*byte))
}

/// The working directory.
fn here() -> String {
    let mut path = [0; 128];
    let len = sys::getcwd(path.as_mut_ptr(), path.len()).max(1) as usize;
    String::from_utf8_lossy(&path[..len - 1]).into_owned()
}

fn exists(path: &str) -> isize {
    let mut data = [0; 144];
    sys::stat(cstr(path.as_bytes()).as_ptr(), data.as_mut_ptr())
}

fn put(path: &str, text: &[u8]) {
    let fd = open(path, WRITE_ONLY | CREATE | TRUNCATE) as i32;
    let _ = sys::write(fd, text);
    let _ = sys::close(fd);
}

fn contents(path: &str) -> Vec<u8> {
    let fd = open(path, READ_ONLY) as i32;
    let mut data = vec![0; 256];
    let len = sys::read(fd, &mut data).max(0) as usize;
    let _ = sys::close(fd);
    data.truncate(len);
    data
}

/// The names in a directory without `.` and `..`, separated by spaces.
fn names(path: &str) -> String {
    let fd = open(path, READ_ONLY) as i32;
    let mut found = String::new();
    let mut data = vec![0; 8192];
    loop {
        let len = sys::getdents64(fd, &mut data).max(0) as usize;
        if len == 0 {
            break;
        }
        let mut at = 0;
        while at < len {
            let size = usize::from(u16::from_le_bytes([data[at + 16], data[at + 17]]));
            let name = &data[at + 19..at + size];
            let end = name.iter().position(|byte| *byte == 0).unwrap_or(0);
            let name = String::from_utf8_lossy(&name[..end]);
            if name != "." && name != ".." {
                found += &format!(" {name}");
            }
            at += size;
        }
    }
    let _ = sys::close(fd);
    String::from(found.trim_start())
}

// Sandboxes

fn create() -> i32 {
    sys::sandbox_create(0) as i32
}

fn allow(sandbox: i32, path: &str, rights: u32) -> isize {
    sys::sandbox_allow(sandbox, HERE, cstr(path.as_bytes()).as_ptr(), rights, 0)
}

fn replace(sandbox: i32, path: &str, by: &str) -> isize {
    let (path, by) = (cstr(path.as_bytes()), cstr(by.as_bytes()));
    sys::sandbox_replace(sandbox, path.as_ptr(), by.as_ptr())
}

fn layer(sandbox: i32, path: &str, changes: &str) -> isize {
    let (path, changes) = (cstr(path.as_bytes()), cstr(changes.as_bytes()));
    sys::sandbox_layer(sandbox, path.as_ptr(), changes.as_ptr())
}

fn set_root(sandbox: i32, path: &str) -> isize {
    sys::sandbox_root(sandbox, cstr(path.as_bytes()).as_ptr())
}

fn usage(sandbox: i32) -> SandboxUsage {
    let mut usage = SandboxUsage::default();
    let _ = sys::sandbox_usage(sandbox, &mut usage);
    usage
}

/// Whether `poll` says within some time that nobody is inside any more.
fn is_empty(sandbox: i32, patience: i32) -> bool {
    let mut poll = sys::PollFd {
        fd: sandbox,
        events: 1,
        revents: 0,
    };
    sys::poll(&mut poll, 1, patience) == 1 && poll.revents == 1
}

/// Runs a function in a new process inside a sandbox. Its result is the exit status.
fn start_in(sandbox: i32, run: impl FnOnce() -> i32) -> isize {
    spawn(|| match sys::sandbox_enter(sandbox) {
        0 => run(),
        _ => 99,
    })
}

fn status_in(sandbox: i32, run: impl FnOnce() -> i32) -> i32 {
    wait(start_in(sandbox, run), 0).1
}

/// One that allows what most of the checks need.
fn usual() -> i32 {
    /// `AT_SYMLINK_NOFOLLOW`
    const LINK_ITSELF: i32 = 0x100;
    let sandbox = create();
    // The way to the programs leads over these.
    for link in [c"/bin", c"/system/current"] {
        let _ = sys::sandbox_allow(sandbox, HERE, link.as_ptr().cast(), READ, LINK_ITSELF);
    }
    for (path, rights) in [
        ("/bin", READ | RUN),
        ("/etc", READ),
        ("/proc", READ),
        ("/dev/null", READ | WRITE),
        ("/dev/ptmx", READ | WRITE),
        ("/dev/pts", READ | WRITE),
        ("open", ALL),
        ("open/keep", READ),
        ("open/.env", 0),
        ("open/.later", 0),
        ("read", READ),
        ("other", ALL),
        ("tmp", ALL),
    ] {
        let path = match path.starts_with('/') {
            true => String::from(path),
            false => format!("{PLACE}/{path}"),
        };
        let _ = allow(sandbox, &path, rights);
    }
    let _ = replace(sandbox, "/tmp", &format!("{PLACE}/tmp"));
    sandbox
}

fn prepare() {
    clean();
    // Removed again if nothing else is in it.
    let _ = mkdir("/var");
    for dir in [
        "",
        "/open",
        "/open/keep",
        "/open/dir",
        "/read",
        "/read/dir",
        "/secret",
        "/other",
        "/tmp",
    ] {
        let _ = mkdir(&format!("{PLACE}{dir}"));
    }
    for file in [
        "open/file",
        "open/.env",
        "open/keep/file",
        "read/file",
        "read/dir/file",
        "secret/file",
    ] {
        put(&format!("{PLACE}/{file}"), file.as_bytes());
    }
    put("/tmp/sandbox_check.out", b"outside");
    let links = [
        ("../secret/file", "open/relative"),
        ("/var/sandbox_check/secret/file", "open/absolute"),
        ("../read/file", "open/reading"),
        ("..", "open/up"),
    ];
    for (target, link) in links {
        let _ = two(sys::symlink, target, &format!("{PLACE}/{link}"));
    }
}

/// Removes everything that the checks have made.
fn clean() {
    remove(PLACE);
    let _ = one(sys::rmdir, "/var");
    let _ = one(sys::unlink, "/tmp/sandbox_check.out");
}

fn remove(path: &str) {
    let text = cstr(path.as_bytes());
    if sys::unlink(text.as_ptr()) == 0 || exists(path) < 0 {
        return;
    }
    for name in names(path).split(' ').filter(|name| !name.is_empty()) {
        remove(&format!("{path}/{name}"));
    }
    let _ = sys::rmdir(text.as_ptr());
}

fn check_files(checks: &mut Checks) {
    let sandbox = usual();
    checks.in_child("files", |checks| {
        let _ = one(sys::chdir, &format!("{PLACE}/open"));
        checks.is("enter", sys::sandbox_enter(sandbox), 0);
        checks.is("the file is closed", sys::close(sandbox), EBADF);

        checks.that("read a file", contents("file") == b"open/file");
        checks.is("write a file", try_open("file", READ_WRITE), 0);
        checks.is("create a file", try_open("new", WRITE_ONLY | CREATE), 0);
        checks.is("rename it", two(sys::rename, "new", "dir/new"), 0);
        checks.is("remove it", one(sys::unlink, "dir/new"), 0);
        checks.is("create a directory", mkdir("dir/sub"), 0);
        checks.is("remove it, too", one(sys::rmdir, "dir/sub"), 0);

        let read = format!("{PLACE}/read");
        checks.that(
            "read what can only be read",
            contents(&format!("{read}/dir/file")) == b"read/dir/file",
        );
        let file = format!("{read}/file");
        for (name, found) in [
            ("write", try_open(&file, WRITE_ONLY)),
            ("append", try_open(&file, WRITE_ONLY | APPEND)),
            ("empty", try_open(&file, READ_ONLY | TRUNCATE)),
            ("truncate", sys::truncate(cstr(file.as_bytes()).as_ptr(), 0)),
            (
                "create next to",
                try_open(&format!("{read}/new"), WRITE_ONLY | CREATE),
            ),
            ("remove", one(sys::unlink, &file)),
            ("rename", two(sys::rename, &file, "x")),
            ("rename to", two(sys::rename, "file", &file)),
            ("change the mode of", chmod(&file, 0o777)),
            (
                "change the owner of",
                sys::chown(cstr(file.as_bytes()).as_ptr(), 1, 1),
            ),
            (
                "set the times of",
                sys::utimensat(HERE, cstr(file.as_bytes()).as_ptr(), ptr::null(), 0),
            ),
            ("make a directory at", mkdir(&format!("{read}/new"))),
            (
                "remove a directory at",
                one(sys::rmdir, &format!("{read}/dir")),
            ),
            (
                "make a link at",
                two(sys::symlink, "x", &format!("{read}/new")),
            ),
            ("write by a link to", try_open("reading", WRITE_ONLY)),
            (
                "use for writing",
                sys::access(cstr(file.as_bytes()).as_ptr(), 2),
            ),
        ] {
            checks.is(&format!("{name} what can only be read"), found, EROFS);
        }
        checks.is(
            "take a file from there with a link",
            two(sys::link, &file, "stolen"),
            EXDEV,
        );
        // The rights of an open file are its own, but not those of its owner.
        let fd = open(&file, READ_ONLY) as i32;
        checks.is(
            "change the mode of an open one",
            sys::fchmod(fd, 0o777),
            EROFS,
        );
        let _ = sys::close(fd);

        for path in [
            "/var/sandbox_check/secret/file",
            "/var/sandbox_check/secret",
            "../secret/file",
            "relative",
            "absolute",
            "up/secret/file",
            "/root",
            "/var/log",
            "/dev/tty1",
            "/etc/../root",
            "keep/../../secret/file",
            ".env",
            ".later",
        ] {
            checks.is(&format!("{path} does not exist"), exists(path), ENOENT);
            checks.is(
                &format!("{path} cannot be created"),
                try_open(path, WRITE_ONLY | CREATE),
                ENOENT,
            );
        }
        checks.is("create on the way", mkdir(&format!("{PLACE}/new")), ENOENT);
        checks.that(
            "a directory on the way shows what leads on",
            names(PLACE) == "open other read tmp",
        );
        checks.that(
            "so does the root",
            names("/") == "bin dev etc proc system tmp var",
        );
        checks.that(
            "a directory shows no hidden files",
            names(".") == "absolute dir file keep reading relative up",
        );
        let mut path = [0; 128];
        let len = sys::getcwd(path.as_mut_ptr(), path.len());
        checks.that(
            "the path of the working directory",
            len > 0 && path.starts_with(b"/var/sandbox_check/open\0"),
        );

        // Moving a directory would take the rule from its files.
        checks.is("move a rule", two(sys::rename, "keep", "kept"), EBUSY);
        checks.is(
            "move what is above rules",
            two(sys::rename, "../open", "../other/open"),
            EROFS,
        );
        checks.is("write below", try_open("keep/file", WRITE_ONLY), EROFS);

        checks.is(
            "nothing from the real /tmp",
            exists("/tmp/sandbox_check.out"),
            ENOENT,
        );
        put("/tmp/inside", b"inside");
        checks.that("/tmp is empty but for own files", names("/tmp") == "inside");
        let _ = one(sys::chdir, "/tmp");
        let len = sys::getcwd(path.as_mut_ptr(), path.len());
        checks.that(
            "/tmp has its usual path",
            len == 5 && path.starts_with(b"/tmp\0"),
        );
        checks.is("up from /tmp", one(sys::chdir, ".."), 0);
        checks.that("leads to the root", names(".") == names("/"));

        checks.is("chmod with setuid", chmod("/tmp/inside", 0o6755), 0);
        checks.is("has no effect", mode("/tmp/inside") as isize, 0o755);
        checks.is(
            "start what may not run",
            run(&format!("{PLACE}/read/program")),
            126,
        );
        checks.is("start what may run", run("/bin/true"), 0);
        checks.is("chroot", one(sys::chroot, PLACE), EPERM);
        checks.is(
            "mount",
            sys::mount(
                c"tmpfs".as_ptr().cast(),
                c"/etc".as_ptr().cast(),
                c"tmpfs".as_ptr().cast(),
            ),
            EPERM,
        );
        checks.is(
            "name the computer",
            sys::sethostname(b"x".as_ptr(), 1),
            EPERM,
        );
        checks.is(
            "set the clock",
            sys::clock_settime(0, &sys::Timespec::default()),
            EPERM,
        );
        checks.is("turn it off", sys::reboot(0x4321_fedc), EPERM);
    });
    checks.that(
        "what it wrote is where it belongs",
        contents(&format!("{PLACE}/tmp/inside")) == b"inside",
    );
    checks.that(
        "what it could not write is the same",
        contents(&format!("{PLACE}/read/file")) == b"read/file"
            && mode(&format!("{PLACE}/read/file")) == 0o644,
    );
    let _ = sys::close(sandbox);
}

/// Starts a program. Returns its exit status, or 126 if it cannot be started.
fn run(path: &str) -> isize {
    let path = cstr(path.as_bytes());
    let (args, none) = ([path.as_ptr(), ptr::null()], [ptr::null()]);
    let pid = spawn(|| {
        let _ = sys::execve(path.as_ptr(), args.as_ptr(), none.as_ptr());
        126
    });
    (wait(pid, 0).1 >> 8) as isize
}

/// Places that a program had before it came in.
fn check_descriptors(checks: &mut Checks) {
    let sandbox = usual();
    let secret = open(&format!("{PLACE}/secret"), READ_ONLY) as i32;
    let path = open(&format!("{PLACE}/secret"), ONLY_PATH) as i32;
    checks.in_child("descriptors", |checks| {
        let _ = one(sys::chdir, &format!("{PLACE}/secret"));
        let _ = sys::sandbox_enter(sandbox);
        for (name, directory) in [("an open", secret), ("a", path), ("the working", HERE)] {
            for file in [c"file", c".", c"..", c"../read/file"] {
                let found = sys::openat(directory, file.as_ptr().cast(), READ_ONLY, 0);
                let name = format!("{} from {name} directory outside", file.to_string_lossy());
                checks.is(&name, found, ENOENT);
            }
        }
        checks.that(
            "nothing in it is shown",
            names("/proc/self/fd/0/..").is_empty(),
        );
        for fd in [secret, path] {
            let found = exists(&format!("/proc/self/fd/{fd}/file"));
            checks.is("by the links of descriptors", found, ENOENT);
        }
        checks.is("back to it", sys::fchdir(secret), ENOENT);
    });
    let _ = sys::close(secret);
    let _ = sys::close(path);

    // Somebody outside replaces files that have rules.
    let hidden = format!("{PLACE}/open/.env");
    put(&format!("{PLACE}/open/.new"), b"new");
    let _ = two(sys::rename, &format!("{PLACE}/open/.new"), &hidden);
    put(&format!("{PLACE}/open/.later"), b"later");
    let kept = format!("{PLACE}/open/keep");
    let _ = two(sys::rename, &kept, &format!("{PLACE}/open/old"));
    let _ = mkdir(&kept);
    checks.in_child("replaced files", |checks| {
        let _ = sys::sandbox_enter(sandbox);
        let _ = one(sys::chdir, &format!("{PLACE}/open/keep"));
        checks.is("a hidden file", exists(&hidden), ENOENT);
        let later = exists(&format!("{PLACE}/open/.later"));
        checks.is("one that was hidden before it was there", later, ENOENT);
        checks.is("a directory", try_open("new", WRITE_ONLY | CREATE), EROFS);
        let old = format!("{PLACE}/open/old/file");
        checks.is("the old one", try_open(&old, WRITE_ONLY), EROFS);
    });
    let _ = remove(&kept);
    let _ = two(sys::rename, &format!("{PLACE}/open/old"), &kept);
    let _ = sys::close(sandbox);
}

/// Puts a copy of this program somewhere.
fn copy_itself(place: &str) {
    let from = open("/bin/sandbox_check", READ_ONLY) as i32;
    let to = open(place, WRITE_ONLY | CREATE | TRUNCATE) as i32;
    let mut data = vec![0; 64 * 1024];
    loop {
        let len = sys::read(from, &mut data).max(0) as usize;
        if len == 0 {
            break;
        }
        let _ = sys::write(to, &data[..len]);
    }
    let _ = sys::close(from);
    let _ = sys::close(to);
}

/// A program that takes over the rights of root, unless it is in a sandbox.
fn check_setuid(checks: &mut Checks) {
    let program = format!("{PLACE}/other/sandbox_check");
    copy_itself(&program);
    let _ = chmod(&program, 0o4755);
    let text = cstr(program.as_bytes());
    let args = [text.as_ptr(), c"rights".as_ptr().cast(), ptr::null()];
    let become_user_and_run = || {
        let _ = sys::setgroups(&[1000]);
        let _ = sys::setgid(1000);
        let _ = sys::setuid(1000);
        let _ = sys::execve(text.as_ptr(), args.as_ptr(), args[2..].as_ptr());
        126
    };
    let outside = wait(spawn(become_user_and_run), 0).1;
    checks.is("setuid outside", outside as isize, exited(10) as isize);
    let without = wait(
        spawn(|| match sys::prctl(38, [1, 0, 0, 0]) {
            0 => become_user_and_run(),
            _ => 125,
        }),
        0,
    );
    let is_kept = without.1 == exited(11);
    checks.that("setuid without new rights", is_kept);
    let sandbox = usual();
    let inside = status_in(sandbox, become_user_and_run);
    checks.is("setuid inside", inside as isize, exited(11) as isize);
    let _ = sys::close(sandbox);
}

fn is_alive(pid: isize) -> bool {
    wait(pid, NOHANG).0 == 0
}

fn check_processes(checks: &mut Checks) {
    let sandbox = usual();
    let outside = spawn(|| {
        let _ = sleep(60_000);
        0
    });
    let parent = sys::getpid();
    checks.in_child("processes", |checks| {
        let own = sys::getpid();
        let _ = sys::sandbox_enter(sandbox);
        checks.is("signal the parent", sys::kill(parent, 0), ESRCH);
        checks.is("end another one", sys::kill(outside, SIGKILL), ESRCH);
        checks.is("signal init", sys::kill(1, 0), ESRCH);
        checks.is("signal all", sys::kill(-1, SIGKILL), ESRCH);
        checks.is("its priority", sys::getpriority(0, parent as i32), ESRCH);
        let limits = sys::prlimit64(parent, 7, ptr::null(), ptr::null_mut());
        checks.is("its limits", limits, ESRCH);
        checks.is("in /proc", exists(&format!("/proc/{parent}")), ENOENT);
        checks.is("itself in /proc", exists(&format!("/proc/{own}")), 0);
        let shown = names("/proc");
        let numbers = shown.split(' ').filter(|name| name.parse::<u32>().is_ok());
        checks.is("processes that /proc shows", numbers.count() as isize, 1);
        let child = spawn(|| {
            let _ = sleep(60_000);
            0
        });
        checks.is("signal a child", sys::kill(child, SIGKILL), 0);
        checks.is("which ends", wait(child, 0).0, child);
    });
    checks.that("the one outside lives", is_alive(outside));
    let _ = sys::kill(outside, SIGKILL);
    let _ = wait(outside, 0);
    let _ = sys::close(sandbox);
}

/// Starts a process that leaves its parent and its session behind, as daemons do.
fn daemon(ready: [i32; 2]) -> i32 {
    let _ = spawn(|| {
        let _ = sys::setsid();
        let _ = spawn(|| {
            let _ = sys::write(ready[1], b"x");
            loop {
                let _ = sleep(1000);
            }
        });
        0
    });
    0
}

fn check_end(checks: &mut Checks) {
    let sandbox = usual();
    checks.that("nobody was inside yet", !is_empty(sandbox, 0));
    let ready = pipe();
    let _ = status_in(sandbox, || daemon(ready));
    let mut byte = [0];
    let _ = sys::read(ready[0], &mut byte);
    checks.that("a daemon still runs", !is_empty(sandbox, 50));
    let found = usage(sandbox);
    checks.is("threads", found.threads as isize, 1);
    checks.that("most threads", (2..=3).contains(&found.most_threads));
    checks.that(
        "memory",
        found.memory > 0 && found.most_memory >= found.memory,
    );
    checks.that("time on a CPU", found.runtime > 0);
    checks.is("end", sys::sandbox_end(sandbox), 0);
    checks.that("nothing is left", is_empty(sandbox, 5000));
    checks.is("no threads", usage(sandbox).threads as isize, 0);
    checks.is("no memory", usage(sandbox).memory as isize, 0);
    let late = spawn(|| -sys::sandbox_enter(sandbox) as i32);
    let expected = exited(-ECANCELED as i32);
    checks.is("too late", wait(late, 0).1 as isize, expected as isize);
    let _ = sys::close(sandbox);

    // Nobody has the sandbox any more, as when the program that made it was ended.
    let sandbox = usual();
    let running = pipe();
    let _ = status_in(sandbox, || {
        let _ = sys::close(running[0]);
        daemon(ready)
    });
    let _ = sys::read(ready[0], &mut byte);
    let _ = sys::close(running[1]);
    let _ = sys::close(sandbox);
    let start = millis();
    checks.is("the last file ends it", sys::read(running[0], &mut byte), 0);
    checks.that("soon", millis() - start < 5000);
    let _ = sys::close(running[0]);
    close(ready);
}

fn group() -> i32 {
    const GROUP: u32 = 1;
    sys::sandbox_create(GROUP) as i32
}

/// Groups, which hold services: they forbid nothing, but nobody gets out of them.
fn check_groups(checks: &mut Checks) {
    let own = group();
    checks.that("a group", own >= 0);
    checks.is("without rules", allow(own, "/", READ), EINVAL);
    checks.is("nor a root", set_root(own, "/tmp"), EINVAL);
    checks.is(
        "nor others in a place",
        replace(own, "/tmp", "/var"),
        EINVAL,
    );
    checks.is("nor a network", sys::sandbox_limit(own, NETWORK, 0), EINVAL);
    checks.is("nor a disk", sys::sandbox_limit(own, DISK, 1), EINVAL);
    let status = status_in(own, || {
        let sees_all = exists("/etc/shadow") == 0 && sys::kill(1, 0) == 0;
        // Only those who may administer the computer can do this.
        let name = c"/dev/shm".as_ptr().cast();
        let kind = c"tmpfs".as_ptr().cast();
        let _ = sys::mkdir(c"/tmp/group".as_ptr().cast(), 0o755);
        let place = c"/tmp/group".as_ptr().cast();
        let may_mount = sys::mount(name, place, kind) == 0;
        let _ = sys::umount(place);
        i32::from(!sees_all) + 2 * i32::from(!may_mount)
    });
    checks.is("everything is allowed", status as isize, 0);

    // A daemon that leaves its session and its parent is still inside.
    let ready = pipe();
    let mut byte = [0];
    let _ = status_in(own, || daemon(ready));
    let _ = sys::read(ready[0], &mut byte);
    let mut members = [0; 4];
    let mut list = || sys::sandbox_members(own, members.as_mut_ptr(), members.len());
    // The one that has started it may still be on its way out.
    let start = millis();
    while list() > 1 && millis() - start < 2000 {
        let _ = sleep(5);
    }
    checks.is("its members", list(), 1);
    checks.is("which exist", sys::kill(members[0] as isize, 0), 0);
    let count = sys::sandbox_members(own, ptr::null_mut(), 0);
    checks.is("only their number", count, 1);
    let bad = sys::sandbox_members(own, 8 as *mut u32, 1);
    checks.is("a bad place for them", bad, EFAULT);
    checks.is("ask for them", sys::sandbox_signal(own, 0), 0);
    checks.that("which harms nobody", !is_empty(own, 50));
    checks.is("a signal for all", sys::sandbox_signal(own, SIGKILL), 0);
    checks.that("ends them", is_empty(own, 5000));
    let status = status_in(own, || 7);
    checks.is("others can come", status as isize, exited(7) as isize);

    // It counts and limits memory and threads, also with a sandbox inside.
    let _ = sys::sandbox_limit(own, MEMORY, 32 * MIB as u64);
    let status = status_in(own, || {
        use_memory(64 * MIB);
        0
    });
    checks.is(
        "too much memory in a group",
        status as isize,
        SIGKILL.into(),
    );
    checks.that("counted", usage(own).most_memory as usize >= 32 * MIB);
    let status = status_in(own, || {
        let inner = usual();
        let own_status = status_in(inner, || {
            i32::from(exists("/etc/hostname") != 0) + 2 * i32::from(exists("/var/log") != ENOENT)
        });
        let large = status_in(inner, || {
            use_memory(64 * MIB);
            0
        });
        own_status + i32::from(large != i32::from(SIGKILL)) * 1024
    });
    checks.is("a sandbox in a group", status as isize, 0);
    let _ = sys::sandbox_limit(own, THREADS, 2);
    let status = status_in(own, || {
        let first = spawn(|| sleep(60_000) as i32);
        let second = spawn(|| 0);
        let _ = sys::kill(first, SIGKILL);
        i32::from(first < 0 || second != EAGAIN)
    });
    checks.is("too many in a group", status as isize, 0);
    let _ = sys::close(own);

    let user = spawn(|| {
        let _ = sys::setuid(1000);
        i32::from(sys::sandbox_create(1) != EPERM)
    });
    checks.is("only root makes groups", wait(user, 0).1 as isize, 0);
    let sandbox = usual();
    let status = status_in(sandbox, || i32::from(sys::sandbox_create(1) != EPERM));
    checks.is("and not in a sandbox", status as isize, 0);
    let _ = sys::close(sandbox);
    let _ = sys::rmdir(c"/tmp/group".as_ptr().cast());

    // The service manager has crashed.
    let own = group();
    let running = pipe();
    let _ = status_in(own, || {
        let _ = sys::close(running[0]);
        daemon(ready)
    });
    let _ = sys::read(ready[0], &mut byte);
    let _ = sys::close(running[1]);
    let _ = sys::close(own);
    checks.is(
        "without its file, all end",
        sys::read(running[0], &mut byte),
        0,
    );
    let _ = sys::close(running[0]);
    close(ready);
}

fn check_limits(checks: &mut Checks) {
    let sandbox = usual();
    let _ = sys::sandbox_limit(sandbox, THREADS, 4);
    checks.in_child("threads", |checks| {
        let _ = sys::sandbox_enter(sandbox);
        let mut children = Vec::new();
        let result = loop {
            let pid = spawn(|| {
                let _ = sys::pause();
                0
            });
            if pid < 0 || children.len() > 10 {
                break pid;
            }
            children.push(pid);
        };
        checks.is("too many processes", result, EAGAIN);
        checks.is("as many as allowed", children.len() as isize, 3);
        for pid in children {
            let _ = sys::kill(pid, SIGKILL);
            let _ = wait(pid, 0);
        }
        checks.is("then others again", wait(spawn(|| 0), 0).1 as isize, 0);
    });
    let _ = sys::close(sandbox);

    let sandbox = usual();
    let _ = sys::sandbox_limit(sandbox, MEMORY, 32 * MIB as u64);
    let status = status_in(sandbox, || {
        use_memory(16 * MIB);
        0
    });
    checks.is("less memory than allowed", status as isize, 0);
    let status = status_in(sandbox, || {
        use_memory(64 * MIB);
        0
    });
    checks.is("too much memory", status as isize, SIGKILL.into());
    let most = usage(sandbox).most_memory as usize;
    checks.that("not much more", (32 * MIB..40 * MIB).contains(&most));
    // The larger one ends, and not the one that asked last.
    let status = status_in(sandbox, || {
        let ready = pipe();
        let large = spawn(|| {
            use_memory(24 * MIB);
            let _ = sys::write(ready[1], b"x");
            let _ = sleep(60_000);
            0
        });
        let _ = sys::read(ready[0], &mut [0]);
        use_memory(12 * MIB);
        i32::from(wait(large, 0).1 != i32::from(SIGKILL))
    });
    checks.is("the largest one ends", status as isize, 0);
    // Both have the same pages.
    let status = status_in(sandbox, || {
        use_memory(20 * MIB);
        let child = spawn(|| {
            use_memory(MIB);
            0
        });
        wait(child, 0).1
    });
    checks.is("a copy of a process takes little", status as isize, 0);
    let status = status_in(sandbox, || {
        let file = sys::memfd_create(c"x".as_ptr().cast(), 0) as i32;
        let (written, error) = fill(file, 64 * MIB);
        i32::from(error != ENOSPC || !(16 * MIB..32 * MIB).contains(&written))
    });
    checks.is("files in memory count", status as isize, 0);
    checks.that("nothing is left of all this", is_empty(sandbox, 0));
    checks.is("in memory", usage(sandbox).memory as isize, 0);
    let _ = sys::close(sandbox);

    let sandbox = usual();
    let _ = sys::sandbox_limit(sandbox, DISK, MIB as u64);
    checks.in_child("disk", |checks| {
        let _ = sys::sandbox_enter(sandbox);
        let _ = one(sys::chdir, &format!("{PLACE}/other"));
        let file = open("large", READ_WRITE | CREATE) as i32;
        let (written, error) = fill(file, 8 * MIB);
        checks.is("too much on the disk", error, ENOSPC);
        checks.that(
            &format!("as much as allowed ({written})"),
            (MIB * 9 / 10..=MIB).contains(&written),
        );
        checks.is(
            "nor another file",
            try_open("x", WRITE_ONLY | CREATE),
            ENOSPC,
        );
        let _ = sys::pwrite64(file, b"changed", 0);
        checks.that("but changes", contents("large").starts_with(b"changed"));
        // Holes need room later, although the size stays.
        let _ = sys::ftruncate(file, 64 * MIB as i64);
        let _ = sys::lseek(file, 2 * MIB, 0);
        checks.is("a hole", fill(file, MIB).1, ENOSPC);
        let _ = sys::close(file);
        checks.is("remove it", one(sys::unlink, "large"), 0);
        let file = open("small", READ_WRITE | CREATE) as i32;
        checks.is(
            "then there is room",
            fill(file, MIB / 2).0 as isize,
            MIB as isize / 2,
        );
        let _ = sys::close(file);
    });
    let disk = usage(sandbox).disk as usize;
    checks.that(
        &format!("the use of the disk ({disk})"),
        (MIB / 2..MIB * 6 / 10).contains(&disk),
    );
    let _ = sys::close(sandbox);
}

/// Changes every page of some new memory.
fn use_memory(len: usize) {
    let start = sys::mmap(0, len, 3, 0x22, -1, 0) as usize;
    for page in (start..start + len).step_by(4096) {
        // SAFETY: this memory is new.
        unsafe { (page as *mut u8).write_volatile(1) };
    }
}

/// Writes until a length or an error. Returns how much, and the error.
fn fill(file: i32, len: usize) -> (usize, isize) {
    let data = vec![b'x'; 64 * 1024];
    let mut done = 0;
    while done < len {
        match sys::write(file, &data[..data.len().min(len - done)]) {
            count @ 1.. => done += count as usize,
            error => return (done, error),
        }
    }
    (done, 0)
}

fn address(ip: [u8; 4], port: u16) -> SockAddrIn {
    SockAddrIn {
        family: 2,
        port: port.to_be(),
        addr: ip,
        zero: [0; 8],
    }
}

const LOOPBACK: [u8; 4] = [127, 0, 0, 1];

fn listener(port: u16) -> i32 {
    let socket = sys::socket(2, 1, 0) as i32;
    let _ = sys::bind(socket, &address([0; 4], port));
    let _ = sys::listen(socket, 5);
    socket
}

/// Connects to a port of this computer. Returns 0 or the error.
fn try_connect(ip: [u8; 4], port: u16) -> isize {
    let socket = sys::socket(2, 1, 0) as i32;
    let result = sys::connect(socket, &address(ip, port));
    let _ = sys::close(socket);
    result
}

/// A sandbox without a network has its own ports, so that a program finds the usual one free.
fn check_ports(checks: &mut Checks) {
    const PORT: u16 = 7103;
    /// Connects, and reads a letter from who listens.
    fn who() -> u8 {
        let socket = sys::socket(2, 1, 0) as i32;
        let _ = sys::connect(socket, &address(LOOPBACK, PORT));
        let mut letter = [b'-'];
        let _ = sys::read(socket, &mut letter);
        let _ = sys::close(socket);
        letter[0]
    }
    let answer = |server: i32, letter: u8, count: usize| {
        for _ in 0..count {
            let client = sys::accept4(server, 0) as i32;
            let _ = sys::write(client, &[letter]);
            let _ = sys::close(client);
        }
    };
    let bind = || {
        let socket = sys::socket(2, 1, 0) as i32;
        // Connections of the last run can still be there.
        let _ = sys::setsockopt(socket, 1, 2, 1i32.to_ne_bytes().as_ptr(), 4);
        let result = sys::bind(socket, &address(LOOPBACK, PORT));
        (socket, result.min(sys::listen(socket, 5)))
    };
    let (outside, result) = bind();
    checks.is("a port outside", result, 0);
    let mut children = Vec::new();
    let mut sandboxes = Vec::new();
    for letter in [b'a', b'b'] {
        let sandbox = usual();
        let _ = sys::sandbox_limit(sandbox, NETWORK, 0);
        children.push(start_in(sandbox, || {
            let (server, result) = bind();
            if result != 0 {
                return 1;
            }
            if bind().1 != EADDRINUSE {
                return 2;
            }
            let client = spawn(|| i32::from((0..20).any(|_| who() != letter)));
            answer(server, letter, 20);
            if wait(client, 0).1 == 0 { 0 } else { 3 }
        }));
        // Closing them ends the programs.
        sandboxes.push(sandbox);
    }
    let client = spawn(|| i32::from((0..20).any(|_| who() != b'o')));
    answer(outside, b'o', 20);
    checks.is("the own one outside", wait(client, 0).1 as isize, 0);
    for child in children {
        checks.is("the own one in a sandbox", wait(child, 0).1 as isize, 0);
    }
    for sandbox in sandboxes {
        let _ = sys::close(sandbox);
    }
    // One with a network shares those of the system.
    let sandbox = usual();
    let status = status_in(sandbox, || i32::from(bind().1 != EADDRINUSE));
    checks.is("a sandbox with a network", status as isize, 0);
    let _ = sys::close(sandbox);
    let _ = sys::close(outside);
}

fn try_connect_v6(ip: [u8; 16], port: u16) -> isize {
    // `struct sockaddr_in6`
    let mut address = [0u8; 28];
    address[0] = 10;
    address[2..4].copy_from_slice(&port.to_be_bytes());
    address[8..24].copy_from_slice(&ip);
    let socket = sys::socket(10, 1, 0);
    let place = address.as_ptr() as usize;
    // SAFETY: the address is as long as this says.
    let result = unsafe { sys::syscall3(sys::NR_CONNECT, socket as usize, place, address.len()) };
    let _ = sys::close(socket as i32);
    result
}

/// The CPUs that the current thread may use, as bits.
fn own_cpus() -> u64 {
    let mut mask = [0; 8];
    let _ = sys::sched_getaffinity(0, &mut mask);
    u64::from_le_bytes(mask)
}

fn check_cpus(checks: &mut Checks) {
    let all = own_cpus();
    if all.count_ones() < 2 {
        return;
    }
    let first = all & all.wrapping_neg();
    let second = (all & !first) & (all & !first).wrapping_neg();
    let sandbox = usual();
    checks.is("no CPU", sys::sandbox_limit(sandbox, CPUS, 0), EINVAL);
    let offline = 1 << 63;
    if all & offline == 0 {
        checks.is(
            "one that is not there",
            sys::sandbox_limit(sandbox, CPUS, offline),
            EINVAL,
        );
    }
    checks.is("one CPU", sys::sandbox_limit(sandbox, CPUS, first), 0);
    checks.in_child("processors", |checks| {
        let _ = sys::sandbox_enter(sandbox);
        checks.that("only this CPU is left", own_cpus() == first);
        checks.is("another one", sys::sched_setaffinity(0, second), EINVAL);
        checks.is("all of them", sys::sched_setaffinity(0, all), 0);
        checks.that("are still one", own_cpus() == first);
        let child = wait(spawn(|| i32::from(own_cpus() != first)), 0).1;
        checks.is("a child has the same", child as isize, exited(0) as isize);
        let inner = create();
        checks.is(
            "more inside",
            sys::sandbox_limit(inner, CPUS, second),
            EINVAL,
        );
        let _ = sys::close(inner);
    });
    let _ = sys::close(sandbox);
    // Whoever may only use others before gets those of the sandbox.
    let sandbox = usual();
    let _ = sys::sandbox_limit(sandbox, CPUS, first);
    let status = wait(
        spawn(|| {
            let _ = sys::sched_setaffinity(0, second);
            i32::from(sys::sandbox_enter(sandbox) != 0 || own_cpus() != first)
        }),
        0,
    );
    checks.is("moved to it", status.1 as isize, exited(0) as isize);
    let _ = sys::close(sandbox);
    checks.that("nothing changed outside", own_cpus() == all);
}

fn check_network(checks: &mut Checks) {
    const OUTSIDE: u16 = 7101;
    const INSIDE: u16 = 7102;
    let sandbox = usual();
    checks.is("no network", sys::sandbox_limit(sandbox, NETWORK, 0), 0);
    let tcp = listener(OUTSIDE);
    let udp = sys::socket(2, 2, 0) as i32;
    let _ = sys::bind(udp, &address(LOOPBACK, OUTSIDE));
    let named = sys::socket(1, 1, 0) as i32;
    let _ = sys::bind_unix(named, b"\0sandbox_check");
    let _ = sys::listen(named, 5);
    let hidden = sys::socket(1, 1, 0) as i32;
    let hidden_path = format!("{PLACE}/secret/socket");
    let _ = sys::bind_unix(hidden, hidden_path.as_bytes());
    let _ = sys::listen(hidden, 5);
    let readable = sys::socket(1, 1, 0) as i32;
    let readable_path = format!("{PLACE}/read/socket");
    let _ = sys::bind_unix(readable, readable_path.as_bytes());
    let _ = sys::listen(readable, 5);
    let near = sys::socket(1, 1, 0) as i32;
    let near_path = format!("{PLACE}/open/near");
    let _ = sys::bind_unix(near, near_path.as_bytes());
    let _ = sys::listen(near, 5);
    let given = sys::socket(1, 1, 0) as i32;
    let given_path = format!("{PLACE}/open/given");
    let _ = sys::bind_unix(given, given_path.as_bytes());
    let _ = sys::listen(given, 5);
    let _ = allow(sandbox, &given_path, READ | WRITE);
    let ready = pipe();
    let done = pipe();
    checks.is("a connection outside", try_connect(LOOPBACK, OUTSIDE), 0);
    let server = start_in(sandbox, || {
        let _server = listener(INSIDE);
        let _ = sys::write(ready[1], b"x");
        let _ = sys::read(done[0], &mut [0]);
        0
    });
    let _ = sys::read(ready[0], &mut [0]);
    checks.in_child("network", |checks| {
        let _ = sys::sandbox_enter(sandbox);
        checks.is(
            "another computer",
            try_connect([10, 0, 2, 2], 80),
            ENETUNREACH,
        );
        checks.is(
            "a program outside",
            try_connect(LOOPBACK, OUTSIDE),
            ECONNREFUSED,
        );
        checks.is("a program inside", try_connect(LOOPBACK, INSIDE), 0);
        let far = [0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        let near = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        checks.is(
            "another one with IPv6",
            try_connect_v6(far, 80),
            ENETUNREACH,
        );
        checks.is(
            "IPv6 to outside",
            try_connect_v6(near, OUTSIDE),
            ECONNREFUSED,
        );
        checks.is("IPv6 to inside", try_connect_v6(near, INSIDE), ECONNREFUSED);
        let socket = sys::socket(2, 2, 0) as i32;
        let far = sys::connect(socket, &address([10, 0, 2, 3], 53));
        checks.is("a datagram to another computer", far, ENETUNREACH);
        let _ = sys::connect(socket, &address(LOOPBACK, OUTSIDE));
        let _ = sys::sendto(socket, b"leak", 0);
        let _ = sys::close(socket);
        let socket = sys::socket(1, 1, 0) as i32;
        let found = sys::connect_unix(socket, b"\0sandbox_check");
        checks.is("a name outside", found, ECONNREFUSED);
        let found = sys::connect_unix(socket, hidden_path.as_bytes());
        checks.is("a hidden socket", found, ENOENT);
        let found = sys::connect_unix(socket, readable_path.as_bytes());
        checks.is("a socket in a directory for reading", found, EACCES);
        let found = sys::connect_unix(socket, near_path.as_bytes());
        checks.is("one from outside in a directory for writing", found, EACCES);
        let other = sys::socket(1, 1, 0) as i32;
        let found = sys::connect_unix(other, given_path.as_bytes());
        checks.is("one from outside with its own rule", found, 0);
        let own = sys::socket(1, 1, 0) as i32;
        let own_path = format!("{PLACE}/open/own");
        let _ = sys::bind_unix(own, own_path.as_bytes());
        let _ = sys::listen(own, 5);
        let found = sys::connect_unix(socket, own_path.as_bytes());
        checks.is("one from inside", found, 0);
        let raw = sys::socket(2, 3, 1);
        checks.is("all packets", raw, EPERM);
    });
    checks.is("from outside to inside", try_connect(LOOPBACK, INSIDE), 0);
    let received = sys::recvfrom(udp, &mut [0; 8], 0x40);
    checks.is("no datagram came out", received, EAGAIN);
    let _ = sys::write(done[1], b"x");
    let _ = wait(server, 0);
    close(ready);
    close(done);
    let _ = sys::close(sandbox);

    let sandbox = usual();
    let status = status_in(sandbox, || try_connect(LOOPBACK, OUTSIDE) as i32);
    checks.is("with a network", status as isize, 0);
    let _ = sys::close(sandbox);
    for socket in [tcp, udp, named, hidden, readable] {
        let _ = sys::close(socket);
    }
}

/// Makes a pseudoterminal. Returns its master and the path of the other end.
fn terminal() -> (i32, String) {
    const LOCK: usize = 0x4004_5431;
    const NUMBER: usize = 0x8004_5430;
    let master = open("/dev/ptmx", READ_WRITE) as i32;
    let (unlocked, mut number) = (0i32, 0u32);
    let _ = sys::ioctl(master, LOCK, &raw const unlocked as usize);
    let _ = sys::ioctl(master, NUMBER, &raw mut number as usize);
    (master, format!("/dev/pts/{number}"))
}

fn check_terminals(checks: &mut Checks) {
    let sandbox = usual();
    let (master, slave) = terminal();
    checks.is("a terminal", try_open(&slave, READ_WRITE | 0o400), 0);
    checks.in_child("terminals", |checks| {
        let _ = sys::sandbox_enter(sandbox);
        let found = try_open(&slave, READ_WRITE | 0o400);
        checks.is("one from outside", found, EACCES);
        let (own, slave) = terminal();
        checks.is("an own one", try_open(&slave, READ_WRITE | 0o400), 0);
        let _ = sys::close(own);
    });
    let _ = sys::close(master);
    let _ = sys::close(sandbox);
}

fn check_nested(checks: &mut Checks) {
    let sandbox = usual();
    checks.in_child("inner sandboxes", |checks| {
        let outer = sys::fcntl(sandbox, 0, 0) as i32;
        let _ = sys::sandbox_enter(sandbox);
        // A program inside could give itself more rights with it.
        let found = allow(outer, &format!("{PLACE}/read"), ALL);
        checks.is("change the own sandbox", found, EPERM);
        checks.is("its limits", sys::sandbox_limit(outer, MEMORY, 1), EPERM);
        checks.is("enter it again", sys::sandbox_enter(outer), EPERM);
        checks.is("end it", sys::sandbox_end(outer), EPERM);
        let _ = sys::close(outer);

        let inner = create();
        let secret = allow(inner, &format!("{PLACE}/secret"), ALL);
        checks.is("allow what is hidden", secret, ENOENT);
        for path in [
            "/proc",
            &format!("{PLACE}/read"),
            &format!("{PLACE}/open/dir"),
        ] {
            checks.is(&format!("allow {path}"), allow(inner, path, ALL), 0);
        }
        // The outer one looks at the place where these really are.
        let _ = allow(inner, &format!("{PLACE}/other"), ALL);
        let dir = format!("{PLACE}/other");
        checks.is("replace /tmp again", replace(inner, "/tmp", &dir), 0);
        let dir = format!("{PLACE}/read");
        checks.is("replace /etc", replace(inner, "/etc", &dir), 0);
        let (own, file) = (format!("{PLACE}/other/group"), format!("{PLACE}/read/file"));
        put(&own, b"");
        checks.is("replace a file", replace(inner, &own, &file), 0);
        checks.in_child("the inner one", |checks| {
            let _ = sys::sandbox_enter(inner);
            checks.is("write to /tmp", try_open("/tmp/x", WRITE_ONLY | CREATE), 0);
            checks.is(
                "write to /etc",
                try_open("/etc/x", WRITE_ONLY | CREATE),
                EROFS,
            );
            checks.that(
                "a file in another place",
                contents("/tmp/group") == b"read/file",
            );
            checks.is("write to it", try_open("/tmp/group", WRITE_ONLY), EROFS);
            let file = format!("{PLACE}/read/file");
            checks.is("read", try_open(&file, READ_ONLY), 0);
            checks.is("write", try_open(&file, WRITE_ONLY), EROFS);
            let new = format!("{PLACE}/open/dir/inner");
            checks.is(
                "where both allow it",
                try_open(&new, WRITE_ONLY | CREATE),
                0,
            );
            let file = format!("{PLACE}/open/file");
            checks.is("what only the outer one allows", exists(&file), ENOENT);
            checks.is("/tmp of the outer one", exists("/tmp/inside"), ENOENT);
        });
        let _ = sys::close(inner);
    });
    let _ = sys::close(sandbox);

    let sandbox = usual();
    let _ = sys::sandbox_limit(sandbox, THREADS, 3);
    let ready = pipe();
    let pid = start_in(sandbox, || {
        let inner = create();
        let _ = allow(inner, "/proc", READ);
        let _ = sys::sandbox_limit(inner, THREADS, 100);
        let status = status_in(inner, || {
            let one = spawn(|| 0);
            let two = spawn(|| 0);
            let _ = wait(one, 0);
            i32::from(!(one > 0 && two == EAGAIN))
        });
        let _ = start_in(inner, || {
            let _ = sys::write(ready[1], &[status as u8]);
            let _ = sleep(60_000);
            0
        });
        let _ = sleep(60_000);
        0
    });
    let mut status = [1];
    let _ = sys::read(ready[0], &mut status);
    checks.is("the limit of the outer one counts", status[0].into(), 0);
    let _ = sys::sandbox_end(sandbox);
    checks.is("ended", wait(pid, 0).1 as isize, SIGKILL.into());
    checks.that("with the inner one", is_empty(sandbox, 5000));
    let _ = sys::close(sandbox);
    close(ready);

    let status = wait(spawn(|| deepest(0)), 0).1;
    checks.is("inside of each other", status as isize, exited(8) as isize);
}

/// Goes into sandboxes in sandboxes until there is an error. Returns how many there are.
/// All files below a directory with their modes, links, and contents.
fn tree(path: &str) -> String {
    let mut found = String::new();
    for name in names(path).split(' ').filter(|name| !name.is_empty()) {
        let place = format!("{path}/{name}");
        let mut data = [0; 144];
        let _ = sys::lstat(cstr(place.as_bytes()).as_ptr(), data.as_mut_ptr());
        let mode = u32::from_le_bytes([data[24], data[25], data[26], data[27]]);
        found += &format!("{name} {mode:o}");
        match mode & 0o170000 {
            0o040000 => found += &format!(" [{}]", tree(&place)),
            0o120000 => {
                let mut target = [0; 64];
                let len = sys::readlink(cstr(place.as_bytes()).as_ptr(), &mut target);
                let target = &target[..len.max(0) as usize];
                found += &format!(" -> {}", String::from_utf8_lossy(target));
            }
            _ => {
                let links = data[16];
                let text = contents(&place);
                found += &format!(" {links} '{}'", String::from_utf8_lossy(&text));
            }
        }
        found += "; ";
    }
    found
}

/// A directory with something in it, and an empty one for changes.
fn prepare_layer() -> (String, String) {
    let (base, changes) = (format!("{PLACE}/base"), format!("{PLACE}/changes"));
    remove(&base);
    remove(&changes);
    for dir in ["", "/dir", "/dir/deep", "/empty", "/full"] {
        let _ = mkdir(&format!("{base}{dir}"));
    }
    let _ = mkdir(&changes);
    for file in [
        "file",
        "other",
        "dir/file",
        "dir/deep/file",
        "full/a",
        "full/b",
    ] {
        put(&format!("{base}/{file}"), file.as_bytes());
    }
    let _ = two(sys::symlink, "dir/file", &format!("{base}/link"));
    (base, changes)
}

fn layered(base: &str, changes: &str) -> i32 {
    let sandbox = usual();
    let _ = allow(sandbox, base, ALL);
    let _ = layer(sandbox, base, changes);
    sandbox
}

fn check_layers(checks: &mut Checks) {
    let (base, changes) = prepare_layer();
    let before = tree(&base);
    let sandbox = usual();
    checks.is("allow the directory", allow(sandbox, &base, ALL), 0);
    checks.is("a layer over it", layer(sandbox, &base, &changes), 0);
    checks.is("only one", layer(sandbox, &base, &changes), EINVAL);
    // A descriptor from before must not lead around the layer.
    let outside = open(&base, READ_ONLY) as i32;
    checks.in_child("layers", |checks| {
        checks.is("enter", sys::sandbox_enter(sandbox), 0);
        checks.is("go there", one(sys::chdir, &base), 0);
        checks.that("the same is there", tree(".") == before);
        let early = open("file", READ_ONLY) as i32;
        put("file", b"changed");
        checks.that("a changed file", contents("file") == b"changed");
        let mut text = [0; 16];
        let len = sys::read(early, &mut text);
        checks.that(
            "an old descriptor has the old one",
            &text[..len.max(0) as usize] == b"file",
        );
        let _ = sys::close(early);

        let end = open("dir/file", WRITE_ONLY | APPEND) as i32;
        checks.is("append", sys::write(end, b"+more"), 5);
        let _ = sys::close(end);
        checks.that(
            "both parts are there",
            contents("dir/file") == b"dir/file+more",
        );
        checks.that("also by a link", contents("link") == b"dir/file+more");
        checks.is("remove a file", one(sys::unlink, "other"), 0);
        checks.is("it is gone", exists("other"), ENOENT);
        checks.is("not twice", one(sys::unlink, "other"), ENOENT);
        checks.is("remove a full directory", one(sys::rmdir, "full"), -39);
        let _ = one(sys::unlink, "full/a");
        let _ = one(sys::unlink, "full/b");
        checks.is("remove an empty one", one(sys::rmdir, "full"), 0);
        checks.is("make it again", mkdir("full"), 0);
        checks.that("nothing comes back", names("full").is_empty());
        checks.is(
            "rename a file",
            two(sys::rename, "dir/deep/file", "full/moved"),
            0,
        );
        checks.that("it has moved", contents("full/moved") == b"dir/deep/file");
        checks.that("and is not there any more", names("dir/deep").is_empty());
        checks.is(
            "move a directory from below",
            two(sys::rename, "dir", "x"),
            0,
        );
        checks.is("it is gone there", exists("dir"), ENOENT);
        checks.that("and here", contents("x/file") == b"dir/file+more");
        checks.is("move it back", two(sys::rename, "x", "dir"), 0);
        checks.is("move a new directory", two(sys::rename, "full", "new"), 0);
        checks.that("with what is in it", names("new") == "moved");
        checks.is("into itself", two(sys::rename, "new", "new/x"), EINVAL);
        checks.is(
            "a second name",
            two(sys::link, "dir/deep/../file", "second"),
            0,
        );
        put("second", b"both");
        checks.that("for the same file", contents("dir/file") == b"both");
        checks.is("change a mode", chmod("dir", 0o700), 0);
        checks.is(
            "of an open file",
            {
                put("empty/x", b"x");
                let fd = open("empty/x", READ_ONLY) as i32;
                sys::fchmod(fd, 0o600)
            },
            0,
        );
        checks.that(
            "the modes",
            mode("dir") == 0o700 && mode("empty/x") == 0o600,
        );
        let _ = one(sys::chdir, "dir/deep");
        checks.that("the path", here() == format!("{base}/dir/deep"));
        checks.is(
            "the way up",
            try_open("../../by_dots", WRITE_ONLY | CREATE),
            0,
        );
        let _ = one(sys::chdir, &base);
        let name = c"by_descriptor".as_ptr().cast();
        let found = sys::openat(outside, name, WRITE_ONLY | CREATE, 0o600);
        checks.that("with a descriptor from outside", found >= 0);
        let own = format!("/proc/self/fd/{outside}/by_proc");
        checks.is("and by its name", try_open(&own, WRITE_ONLY | CREATE), 0);
        checks.is("the changes are not visible", exists(&changes), ENOENT);
        let names = names(".");
        checks.that(
            "all names",
            names == "by_descriptor by_dots by_proc dir empty file link new second",
        );
    });
    let _ = sys::close(outside);
    let _ = sys::close(sandbox);
    checks.that("nothing has changed below", tree(&base) == before);
    checks.that(
        "the changes are kept",
        contents(&format!("{changes}/files/file")) == b"changed",
    );
    let gone = names(&format!("{changes}/gone"));
    checks.that("and what is gone", gone == "dir full other");
    checks.that(
        "no copy is left",
        names(&format!("{changes}/new")).is_empty(),
    );

    let again = layered(&base, &changes);
    let status = status_in(again, || {
        let _ = one(sys::chdir, &base);
        let is_same = contents("file") == b"changed"
            && exists("other") == ENOENT
            && names("dir/deep").is_empty()
            && names("new") == "moved"
            && contents("dir/file") == b"both";
        i32::from(!is_same)
    });
    checks.is("a later sandbox goes on with them", status as isize, 0);
    let _ = sys::close(again);
}

/// Directories from below that move, also when the layer is used again.
fn check_moves(checks: &mut Checks) {
    let (base, changes) = prepare_layer();
    let before = tree(&base);
    let moved = format!("{changes}/moved");
    let in_layer = |checks: &mut Checks, name: &str, act: &dyn Fn() -> Vec<bool>| {
        let sandbox = layered(&base, &changes);
        let status = status_in(sandbox, || {
            let _ = one(sys::chdir, &base);
            let wrong = act().iter().position(|works| !works);
            wrong.map_or(0, |index| index as i32 + 1)
        });
        let _ = sys::close(sandbox);
        checks.is(name, status as isize, 0);
    };
    let is_right = || {
        contents("dir/deep/file") == b"dir/deep/file"
            && contents("dir/deep/new") == b"new"
            && names("dir") == "a b deep"
            && names("moved").is_empty()
            && names("full").is_empty()
            && names(".") == "dir file full link moved other"
    };
    in_layer(checks, "move directories", &|| {
        let old = number("dir/deep");
        put("dir/deep/new", b"new");
        let open = open("dir/deep/file", READ_ONLY) as i32;
        let results = vec![
            one(sys::unlink, "dir/file") == 0,
            two(sys::rename, "dir", "moved") == 0,
            names("moved") == "deep",
            exists("dir") == ENOENT,
            mkdir("dir") == 0,
            names("dir").is_empty(),
            // Something in it was removed, and the new one has a name that was, too.
            two(sys::rename, "moved", "dir/x") == 0,
            names("dir/x") == "deep",
            two(sys::rename, "dir/x", "moved") == 0,
            two(sys::rename, "moved", "moved/x") == EINVAL,
            two(sys::rename, "moved", "full") == -39,
            two(sys::rename, "file", "moved") == -21,
            two(sys::rename, "moved", "file") == ENOTDIR,
            one(sys::chdir, "moved/deep") == 0,
            two(sys::rename, "../../moved/deep", "../../full/deep") == 0,
            here() == format!("{base}/full/deep"),
            contents("file") == b"dir/deep/file",
            one(sys::chdir, "../..") == 0,
            two(sys::rename, "full", "dir") == 0,
            two(sys::rename, "empty", "full") == 0,
            number("dir/deep") == old,
            sys::read(open, &mut [0; 32]) == 13,
            is_right(),
        ];
        let _ = sys::close(open);
        results
    });
    in_layer(checks, "after a while", &|| vec![is_right()]);
    checks.that("nothing has moved below", tree(&base) == before);
    let count = || names(&moved).split_whitespace().count();
    checks.that("each move is noted", count() == 4);

    // What was hidden there must not come back when what is in front of it goes.
    remove(&format!("{base}/empty"));
    in_layer(checks, "without the old directory", &|| {
        vec![
            is_right(),
            one(sys::rmdir, "full") == 0,
            exists("full") == ENOENT,
            mkdir("full") == 0,
            names("full").is_empty(),
        ]
    });
    in_layer(checks, "remove one that has moved", &|| {
        remove("dir");
        vec![
            exists("dir") == ENOENT,
            mkdir("dir") == 0,
            names("dir").is_empty(),
            one(sys::rmdir, "moved") == 0,
        ]
    });
    checks.that("no notes are left", count() == 0);
    checks.that("nor marks", names(&format!("{changes}/hidden")).is_empty());
    in_layer(checks, "and later", &|| {
        vec![names(".") == "dir file full link other", names("dir").is_empty()]
    });
}

/// Writes down a move as the kernel does. Returns the path of the link.
fn forge(changes: &str, new: &str, old: &str) -> String {
    let mut place = format!("{changes}/files");
    let _ = mkdir(&place);
    for name in new.split('/') {
        place += &format!("/{name}");
        let _ = mkdir(&place);
    }
    let moved = format!("{changes}/moved");
    let _ = mkdir(&moved);
    let hidden = format!("{changes}/hidden");
    let _ = mkdir(&hidden);
    let _ = mkdir(&format!("{hidden}/{}", number(&place)));
    let link = format!("{moved}/{}", number(&place));
    let _ = two(sys::symlink, old, &link);
    link
}

/// Links that programs have written must not lead out of the directory, or around rules.
fn check_forged_moves(checks: &mut Checks) {
    let (base, changes) = prepare_layer();
    for (old, error) in [
        ("../read", EINVAL),
        ("dir/../../read", EINVAL),
        ("/etc", EINVAL),
        ("dir//deep", EINVAL),
        ("dir/.", EINVAL),
    ] {
        let link = forge(&changes, "x", old);
        checks.is(old, layer(create(), &base, &changes), error);
        let _ = one(sys::unlink, &link);
    }
    put(&format!("{changes}/moved/x"), b"");
    checks.is("not a link", layer(create(), &base, &changes), EINVAL);
    let _ = one(sys::unlink, &format!("{changes}/moved/x"));

    let outer = usual();
    let _ = allow(outer, &base, ALL);
    let _ = allow(outer, &changes, ALL);
    let _ = allow(outer, &format!("{base}/dir"), 0);
    let _ = allow(outer, &format!("{base}/full"), READ);
    let status = status_in(outer, || {
        let attempt = |old: &str| {
            let link = forge(&changes, "x", old);
            let sandbox = create();
            let _ = allow(sandbox, "/", ALL);
            let result = layer(sandbox, &base, &changes);
            let mut found = String::new();
            if result == 0 {
                let status = status_in(sandbox, || {
                    i32::from(!names(&format!("{base}/x")).is_empty())
                });
                found = format!("{status}");
            }
            let _ = sys::close(sandbox);
            let _ = one(sys::unlink, &link);
            (result, found)
        };
        let results = [
            // It does not exist for these programs, like the next one, which nobody has.
            attempt("dir/deep") == (0, String::from("0")),
            attempt("none/deep") == (0, String::from("0")),
            attempt("full").0 == EACCES,
        ];
        let wrong = results.iter().position(|works| !works);
        wrong.map_or(0, |index| index as i32 + 1)
    });
    let _ = sys::close(outer);
    checks.is("links around rules", status as isize, 0);
}

fn check_layer_rules(checks: &mut Checks) {
    let (base, changes) = prepare_layer();
    let own = format!("{PLACE}/tmp");
    let sandbox = usual();
    let bad = [
        (
            "for a file",
            format!("{base}/file"),
            changes.clone(),
            ENOTDIR,
        ),
        ("in a file", base.clone(), format!("{base}/file"), ENOTDIR),
        ("in itself", base.clone(), base.clone(), EINVAL),
        (
            "in what it covers",
            base.clone(),
            format!("{base}/empty"),
            EINVAL,
        ),
        (
            "over its changes",
            String::from(PLACE),
            changes.clone(),
            EINVAL,
        ),
        (
            "over nothing",
            format!("{base}/none"),
            changes.clone(),
            ENOENT,
        ),
        ("over the root", String::from("/"), changes.clone(), EINVAL),
    ];
    for (name, path, by, error) in bad {
        checks.is(name, layer(sandbox, &path, &by), error);
    }
    let _ = chmod(&changes, 0o777);
    checks.is(
        "where all can write",
        layer(sandbox, &base, &changes),
        EPERM,
    );
    let _ = chmod(&changes, 0o755);

    let hidden = format!("{base}/dir/file");
    let fixed = format!("{base}/full");
    let inner = format!("{base}/dir/deep");
    let _ = allow(sandbox, &base, ALL);
    let _ = allow(sandbox, &hidden, 0);
    let _ = allow(sandbox, &fixed, READ);
    checks.is("the layer", layer(sandbox, &base, &changes), 0);
    let _ = replace(sandbox, "/tmp", &own);
    let private = format!("{PLACE}/other");
    checks.is(
        "replace something in it",
        replace(sandbox, &inner, &private),
        0,
    );
    checks.is(
        "the same changes for another one",
        layer(sandbox, &format!("{PLACE}/read"), &changes),
        EBUSY,
    );
    let status = status_in(sandbox, || {
        let _ = one(sys::chdir, &base);
        let results = [
            exists("dir/file") == ENOENT,
            names("dir") == "deep",
            two(sys::rename, "file", "dir/file") == ENOENT,
            try_open("full/a", WRITE_ONLY) == EROFS,
            try_open("full/new", WRITE_ONLY | CREATE) == EROFS,
            one(sys::unlink, "full/a") == EROFS,
            chmod("full/a", 0o777) == EROFS,
            two(sys::rename, "full", "x") == EBUSY,
            contents("full/a") == b"full/a",
            // From the replaced directory up, this must still be the layer.
            one(sys::chdir, "dir/deep") == 0,
            try_open("private", WRITE_ONLY | CREATE) == 0,
            try_open("../up", WRITE_ONLY | CREATE) == 0,
            one(sys::chdir, "..") == 0,
            try_open("up", WRITE_ONLY) == 0,
            one(sys::unlink, "up") == 0,
            try_open("up2", WRITE_ONLY | CREATE) == 0,
        ];
        results
            .iter()
            .position(|works| !works)
            .map_or(0, |index| index as i32 + 1)
    });
    checks.is("rules hold in a layer", status as isize, 0);
    checks.that(
        "nothing got around it",
        names(&format!("{base}/dir")) == "deep file",
    );
    checks.that(
        "but in the layer",
        exists(&format!("{changes}/files/dir/up2")) == 0,
    );
    checks.that(
        "the replaced one is as before",
        exists(&format!("{private}/private")) == 0,
    );
    let _ = sys::close(sandbox);

    // The rules of the outer one know nothing of the layer of the inner one.
    let (base, changes) = prepare_layer();
    let inside = format!("{PLACE}/other/changes");
    let _ = mkdir(&inside);
    let outer = layered(&base, &changes);
    let _ = allow(outer, &format!("{base}/dir/file"), 0);
    let _ = allow(outer, &format!("{base}/full"), READ);
    let status = status_in(outer, || {
        put(&format!("{base}/file"), b"outer");
        let sandbox = create();
        let _ = allow(sandbox, "/", ALL);
        if layer(sandbox, &base, &inside) != 0 {
            return 90;
        }
        let status = status_in(sandbox, || {
            let _ = one(sys::chdir, &base);
            let results = [
                contents("file") == b"outer",
                exists("dir/file") == ENOENT,
                names("dir") == "deep",
                try_open("full/a", WRITE_ONLY) == EROFS,
                {
                    put("file", b"inner");
                    contents("file") == b"inner"
                },
                one(sys::unlink, "other") == 0,
                one(sys::rmdir, "empty") == 0,
                mkdir("empty") == 0,
                try_open("dir/deep/new", WRITE_ONLY | CREATE) == 0,
                chmod("dir/deep", 0o700) == 0,
                // Programs copy it then.
                two(sys::rename, "dir/deep", "x") == EXDEV,
                names(".") == "dir empty file full link",
            ];
            results
                .iter()
                .position(|works| !works)
                .map_or(0, |index| index as i32 + 1)
        });
        if status != 0 {
            return status;
        }
        let is_kept = contents(&format!("{base}/file")) == b"outer"
            && exists(&format!("{base}/other")) == 0
            && names(&format!("{base}/dir/deep")) == "file";
        if is_kept { 0 } else { 91 }
    });
    checks.is("layers inside of each other", status as isize, 0);
    let _ = sys::close(outer);
    checks.that(
        "the real files",
        contents(&format!("{base}/file")) == b"file",
    );
}

/// The entries that can be read now, as text.
fn entries(record: i32) -> String {
    let mut data = vec![0; 65536];
    let len = sys::read(record, &mut data).max(0) as usize;
    let mut found = String::new();
    let mut at = 0;
    while at < len {
        let word = |index: usize| {
            let at = at + 8 + index * 4;
            u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
        };
        let size = word(3) as usize;
        let text = String::from_utf8_lossy(&data[at + 24..at + 24 + size]).replace('\0', ",");
        // Numbers of processes are different each time.
        let value = if word(0) == 1 { 0 } else { word(2) };
        found += &format!("{} {value:x} {text}; ", word(0));
        at += 24 + size.next_multiple_of(8);
    }
    found
}

fn check_record(checks: &mut Checks) {
    let sandbox = usual();
    let _ = sys::sandbox_limit(sandbox, NETWORK, 0);
    let record = sys::sandbox_record(sandbox) as i32;
    checks.that("record", record >= 0);
    checks.is("only one record", sys::sandbox_record(sandbox), EBUSY);
    checks.is(
        "a small buffer without entries",
        sys::fcntl(record, 4, 0o4000),
        0,
    );
    checks.is("nothing yet", sys::read(record, &mut [0; 64]), EAGAIN);
    let _ = sys::fcntl(record, 4, 0);
    let child = start_in(sandbox, || {
        // Nobody can hide by another sandbox, and nobody inside can record.
        let inner = create();
        let _ = allow(inner, "/", ALL);
        let _ = status_in(inner, || {
            for _ in 0..3 {
                let _ = try_connect([10, 0, 2, 2], 9);
            }
            let _ = try_connect(LOOPBACK, 9);
            let path: *const u8 = c"/bin/sandbox_check".as_ptr().cast();
            let args = [path, c"rights".as_ptr().cast(), ptr::null()];
            let _ = sys::execve(path, args.as_ptr(), [ptr::null()].as_ptr());
            126
        });
        3
    });
    // Reading waits for the first one.
    let mut found = entries(record);
    checks.is("ends", wait(child, 0).1 as isize, 0x300);
    loop {
        let more = entries(record);
        if more.is_empty() {
            break;
        }
        found += &more;
    }
    checks.is("at the end", sys::read(record, &mut [0; 64]), 0);
    let wanted = "3 10006 10.0.2.2:9; 1 0 /bin/sandbox_check,/bin/sandbox_check,rights; \
                  2 a00 ; 2 300 ; ";
    if found != wanted {
        let _ = sys::write(2, format!("{found}\n").as_bytes());
    }
    checks.that("all entries", found == wanted);
    let _ = sys::close(record);
    let _ = sys::close(sandbox);

    // More than anybody keeps.
    let sandbox = usual();
    let record = sys::sandbox_record(sandbox) as i32;
    let status = status_in(sandbox, || {
        for _ in 0..200 {
            let _ = wait(spawn(|| 0), 0);
        }
        0
    });
    checks.is("many", status as isize, 0);
    checks.that(
        "all of them",
        entries(record).matches("2 0 ;").count() == 201,
    );
    checks.is(
        "too small a buffer",
        {
            let _ = status_in(sandbox, || 0);
            sys::read(record, &mut [0; 8])
        },
        EINVAL,
    );
    let _ = sys::close(record);
    let again = sys::sandbox_record(sandbox);
    checks.that("a new one after the first", again >= 0);
    let _ = sys::close(again as i32);
    let _ = sys::close(sandbox);
}

/// A user must not get rights by a layer over directories of others.
fn check_layers_of_users(checks: &mut Checks) {
    let (base, changes) = prepare_layer();
    let _ = mkdir(&format!("{base}/shared"));
    let _ = chmod(&format!("{base}/shared"), 0o1777);
    let _ = mkdir(&format!("{base}/secret"));
    put(&format!("{base}/secret/file"), b"secret");
    let _ = mkdir(&format!("{base}/secret/inner"));
    let _ = chmod(&format!("{base}/secret"), 0o700);
    put(&format!("{base}/shared/program"), b"#!/bin/true\n");
    let _ = chmod(&format!("{base}/shared/program"), 0o4777);
    let _ = chmod(&format!("{PLACE}/tmp"), 0o1777);
    checks.in_child("layers of users", |checks| {
        let _ = sys::setgid(1000);
        let _ = sys::setuid(1000);
        checks.is(
            "changes at somebody else",
            layer(create(), &base, &changes),
            EPERM,
        );
        let own = format!("{PLACE}/tmp/changes");
        checks.is("an own place", mkdir(&own), 0);
        // Prepared in the hope that the kernel takes the rights from here.
        let _ = mkdir(&format!("{own}/files"));
        let _ = mkdir(&format!("{own}/files/secret"));
        let _ = chmod(&format!("{own}/files/secret"), 0o777);
        let link = forge(&own, "shared/x", "secret/inner");
        checks.is(
            "a link into a secret directory",
            layer(create(), &base, &own),
            EACCES,
        );
        let _ = one(sys::unlink, &link);
        let sandbox = create();
        let _ = allow(sandbox, "/", ALL);
        checks.is("a layer", layer(sandbox, &base, &own), 0);
        let status = status_in(sandbox, || {
            let _ = one(sys::chdir, &base);
            let results = [
                try_open("secret/file", READ_ONLY) == EACCES,
                exists("secret/file") == EACCES,
                mode("secret") == 0o700,
                try_open("new", WRITE_ONLY | CREATE) == EACCES,
                try_open("file", WRITE_ONLY) == EACCES,
                one(sys::unlink, "file") == EACCES,
                chmod("shared", 0o777) == EPERM,
                try_open("shared/new", WRITE_ONLY | CREATE) == 0,
                mode("shared") == 0o1777,
                one(sys::unlink, "shared/program") == EPERM,
                try_open("shared/program", WRITE_ONLY) == 0,
                mode("shared/program") == 0o777,
            ];
            results
                .iter()
                .position(|works| !works)
                .map_or(0, |index| index as i32 + 1)
        });
        checks.is("permissions hold", status as isize, 0);
        let _ = sys::close(sandbox);
        checks.that("no rights in the copy", {
            mode(&format!("{own}/files/shared/program")) == 0o777
        });
        remove(&own);
        checks.is("the user can remove it", exists(&own), ENOENT);
    });
    checks.that("the real one keeps its mode", {
        mode(&format!("{base}/shared/program")) == 0o4777
    });
}

/// Does the same things at random in a layer and in a real directory.
fn check_same_as_real(checks: &mut Checks) {
    let real = format!("{PLACE}/real");
    let mut seed = 12345_u64;
    for round in 0..6 {
        let (base, changes) = prepare_layer();
        remove(&real);
        let _ = sys::rename(
            cstr(base.as_bytes()).as_ptr(),
            cstr(real.as_bytes()).as_ptr(),
        );
        let (base, _) = prepare_layer();
        let before = tree(&base);
        for part in 0..3 {
            let sandbox = layered(&base, &changes);
            let _ = allow(sandbox, &real, ALL);
            seed = seed.wrapping_add(1);
            let status = status_in(sandbox, || same_at_random(&base, &real, seed));
            let _ = sys::close(sandbox);
            checks.is(
                &format!("the same as real {round}.{part}"),
                status as isize,
                0,
            );
        }
        checks.that("nothing has changed below", tree(&base) == before);
    }
}

fn same_at_random(base: &str, real: &str, seed: u64) -> i32 {
    const NAMES: [&str; 7] = ["file", "dir", "deep", "empty", "full", "a", "x"];
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut random = |count: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 8) as usize % count
    };
    for step in 0..400 {
        let mut path = || {
            let mut path = String::new();
            for _ in 0..=random(3) {
                path += "/";
                path += NAMES[random(NAMES.len())];
            }
            path
        };
        let (first, second) = (path(), path());
        let what = random(11);
        let mode = [0o700, 0o755, 0o777][random(3)];
        let act = |root: &str| {
            let (from, to) = (format!("{root}{first}"), format!("{root}{second}"));
            let write = |flags| {
                let fd = open(&from, flags) as i32;
                if fd < 0 {
                    return fd as isize;
                }
                let result = sys::write(fd, format!("{step}").as_bytes());
                let _ = sys::close(fd);
                result
            };
            match what {
                0 => write(WRITE_ONLY | CREATE | TRUNCATE),
                1 => write(WRITE_ONLY | APPEND),
                2 => write(READ_WRITE | CREATE),
                3 | 4 => mkdir(&from),
                5 => one(sys::unlink, &from),
                6 => one(sys::rmdir, &from),
                7 => two(sys::rename, &from, &to),
                8 => two(sys::link, &from, &to),
                9 => chmod(&from, mode),
                _ => two(sys::symlink, "file", &from),
            }
        };
        let found = act(base);
        let wanted = act(real);
        if found != wanted {
            let _ = sys::write(
                2,
                format!("step {step}: {what} {first} {second}: {found}, not {wanted}\n").as_bytes(),
            );
            return 1;
        }
    }
    let (found, wanted) = (tree(base), tree(real));
    if found != wanted {
        let _ = sys::write(
            2,
            format!("seed {seed}:\n{found}\nnot\n{wanted}\n").as_bytes(),
        );
        return 2;
    }
    0
}

fn deepest(count: i32) -> i32 {
    let sandbox = sys::sandbox_create(0);
    if sandbox == EUSERS {
        return count;
    }
    status_in(sandbox as i32, || deepest(count + 1)) >> 8
}

/// A directory as `/`, with directories from outside in it, also for users without rights.
fn check_root(checks: &mut Checks) {
    const USER: u32 = 1000;
    let own = |path: &str| format!("{PLACE}/{path}");
    for dir in ["system", "system/etc", "system/proc", "system/work"] {
        let _ = mkdir(&own(dir));
    }
    put(&own("system/etc/name"), b"inside");
    let _ = two(sys::symlink, "/etc/name", &own("system/link"));
    let _ = two(sys::symlink, "../../../../etc/name", &own("system/etc/up"));
    let sandbox = || {
        let sandbox = create();
        for (path, rights) in [
            (own("system"), READ | RUN),
            (own("read"), READ),
            (String::from("/proc"), READ),
        ] {
            let _ = allow(sandbox, &path, rights);
        }
        let _ = replace(sandbox, &own("system/proc"), "/proc");
        let _ = replace(sandbox, &own("system/work"), &own("read"));
        sandbox
    };
    let look = || {
        let has = |path: &str, text: &str| contents(path) == text.as_bytes();
        let is_at = |path: &str| {
            let mut place = [0; 64];
            let len = sys::getcwd(place.as_mut_ptr(), place.len()).max(1) as usize;
            &place[..len - 1] == path.as_bytes()
        };
        let go = |path: &str| one(sys::chdir, path) == 0;
        let steps = [
            is_at("/"),
            has("/etc/name", "inside"),
            has("etc/name", "inside"),
            has("/link", "inside"),
            has("/etc/up", "inside"),
            names("/") == names("/work/.."),
            // Out of what comes from outside, and not to where that really is.
            has("/work/file", "read/file") && has("/work/../etc/name", "inside"),
            go("/work/dir") && is_at("/work/dir") && has("../../etc/name", "inside"),
            go("..") && go("..") && go("..") && is_at("/"),
            has("/proc/self/root/etc/name", "inside"),
            exists("/bin") == ENOENT && exists(&own("read")) == ENOENT,
            exists("/proc/self/status") == 0,
            open("/etc/new", READ_WRITE | CREATE) == EROFS,
            one(sys::chroot, "/work") < 0,
        ];
        steps
            .iter()
            .position(|is_right| !is_right)
            .map_or(0, |step| step as i32 + 1)
    };
    let first = sandbox();
    checks.is("set a root", set_root(first, &own("system")), 0);
    checks.is(
        "a system in a directory",
        status_in(first, look) as isize,
        0,
    );
    checks.is("the root outside stays", exists("/bin"), 0);
    // One inside of it keeps that root, and finds its own from there.
    let status = status_in(first, || {
        let inner = |place: Option<&str>| {
            let sandbox = create();
            let _ = allow(sandbox, "/", READ);
            if let Some(place) = place {
                let _ = set_root(sandbox, place);
            }
            sandbox
        };
        let same = status_in(inner(None), || {
            i32::from(contents("/etc/name") != b"inside")
        });
        let deeper = status_in(inner(Some("/etc")), || {
            i32::from(contents("/name") != b"inside")
        });
        i32::from(same != 0) + 2 * i32::from(deeper != 0)
    });
    checks.is("in another sandbox", status as isize, 0);

    // A program there finds itself.
    let program = own("system/program");
    copy_itself(&program);
    let _ = chmod(&program, 0o755);
    let status = status_in(first, || {
        let path: *const u8 = c"/program".as_ptr().cast();
        let args = [path, c"place".as_ptr().cast(), ptr::null()];
        -sys::execve(path, args.as_ptr(), args[2..].as_ptr()) as i32
    });
    checks.is("the place of a program", status as isize, 0);
    let _ = sys::close(first);

    let other = create();
    let _ = set_root(other, &own("system"));
    let status = status_in(other, || i32::from(exists("/etc/name") != ENOENT));
    checks.is("a root needs a rule", status as isize, 0);
    let _ = sys::close(other);

    let user = spawn(|| {
        if sys::setgroups(&[]) != 0 || sys::setgid(USER) != 0 || sys::setuid(USER) != 0 {
            return 98;
        }
        let sandbox = sandbox();
        match set_root(sandbox, &own("system")) {
            0 => status_in(sandbox, look) >> 8,
            _ => 97,
        }
    });
    checks.is("any user can do this", (wait(user, 0).1 >> 8) as isize, 0);
}

fn check_errors(checks: &mut Checks) {
    let sandbox = create();
    checks.that("create", sandbox >= 0);
    let null = open("/dev/null", READ_ONLY) as i32;
    let mut found = SandboxUsage::default();
    for (fd, error) in [(null, EINVAL), (-1, EBADF)] {
        checks.is("limit", sys::sandbox_limit(fd, MEMORY, 1), error);
        checks.is("allow", allow(fd, "/", READ), error);
        checks.is("replace", replace(fd, "/tmp", "/var"), error);
        checks.is("layer", layer(fd, "/tmp", "/var"), error);
        checks.is("record", sys::sandbox_record(fd), error);
        checks.is("root", set_root(fd, "/tmp"), error);
        checks.is("enter", sys::sandbox_enter(fd), error);
        checks.is("end", sys::sandbox_end(fd), error);
        checks.is("signal", sys::sandbox_signal(fd, 0), error);
        let mut none = [0];
        let count = sys::sandbox_members(fd, none.as_mut_ptr(), 1);
        checks.is("members", count, error);
        checks.is("usage", sys::sandbox_usage(fd, &mut found), error);
    }
    let _ = sys::close(null);
    checks.is(
        "a limit for nothing",
        sys::sandbox_limit(sandbox, 9, 1),
        EINVAL,
    );
    checks.is(
        "half a network",
        sys::sandbox_limit(sandbox, NETWORK, 1),
        EINVAL,
    );
    checks.is("an unknown kind", sys::sandbox_create(2), EINVAL);
    checks.is("a bad signal", sys::sandbox_signal(sandbox, 99), EINVAL);
    checks.is("unknown rights", allow(sandbox, "/", 8), EINVAL);
    let root = c"/".as_ptr().cast();
    let flags = sys::sandbox_allow(sandbox, HERE, root, READ, 1);
    checks.is("unknown flags", flags, EINVAL);
    checks.is("no such file", allow(sandbox, "/none", READ), ENOENT);
    checks.is("hide it", allow(sandbox, "/none", 0), 0);
    let bad = 0xbad0_0000_0000_0bad_usize as *const u8;
    let found = sys::sandbox_allow(sandbox, HERE, bad, READ, 0);
    checks.is("a bad path", found, EFAULT);
    let found = sys::sandbox_replace(sandbox, bad, root);
    checks.is("a bad path to replace", found, EFAULT);
    let found = sys::sandbox_layer(sandbox, root, bad);
    checks.is("a bad path for a layer", found, EFAULT);
    checks.is(
        "a bad path for a root",
        sys::sandbox_root(sandbox, bad),
        EFAULT,
    );
    checks.is("a root that is missing", set_root(sandbox, "/none"), ENOENT);
    checks.is("a file as root", set_root(sandbox, "/etc/passwd"), ENOTDIR);
    checks.is("replace the root", replace(sandbox, "/", "/tmp"), EINVAL);
    checks.is("by itself", replace(sandbox, "/tmp", "/tmp"), EINVAL);
    checks.is(
        "by what is above it",
        replace(sandbox, "/usr/share", "/usr"),
        EINVAL,
    );
    checks.is("a file", replace(sandbox, "/etc/passwd", "/tmp"), ENOTDIR);
    checks.is(
        "something missing",
        replace(sandbox, "/none", "/tmp"),
        ENOENT,
    );
    checks.is("read it", sys::read(sandbox, &mut [0; 8]), EINVAL);
    let number = 1;
    checks.is(
        "closed for the next program",
        sys::fcntl(sandbox, number, 0),
        1,
    );
    // Without any rule, there is nothing at all.
    let status = status_in(sandbox, || {
        i32::from(exists("/") != ENOENT || exists("/bin") != ENOENT || exists(".") != ENOENT)
    });
    checks.is("nothing is allowed at first", status as isize, 0);
    // A symbolic link can have a rule of its own.
    let link = cstr(format!("{PLACE}/open/reading").as_bytes());
    let only_link = sys::sandbox_allow(sandbox, HERE, link.as_ptr(), READ, NO_FOLLOW);
    checks.is("allow a link", only_link, 0);
    let status = status_in(sandbox, || {
        let mut target = [0; 64];
        let len = sys::readlink(link.as_ptr(), &mut target);
        i32::from(len != 12 || exists(&format!("{PLACE}/open/reading")) != ENOENT)
    });
    checks.is("but not what it leads to", status as isize, 0);
    let _ = sys::close(sandbox);

    // More than fit at the same time, one after the other.
    let mut works = true;
    for _ in 0..1500 {
        let sandbox = create();
        works &= sandbox >= 0;
        let _ = sys::close(sandbox);
    }
    checks.that("they are given back", works);
}

fn main(args: &[&[u8]]) -> i32 {
    if args.get(1) == Some(&&b"rights"[..]) {
        return if sys::geteuid() == 0 { 10 } else { 11 };
    }
    if args.get(1) == Some(&&b"place"[..]) {
        let mut path = [0; 64];
        let len = sys::readlink(c"/proc/self/exe".as_ptr().cast(), &mut path).max(0);
        let is_named = &path[..len as usize] == b"/program";
        let is_found = try_open("/proc/self/exe", READ_ONLY) == 0;
        let maps = String::from_utf8(contents("/proc/self/maps")).unwrap_or_default();
        let is_mapped = maps.lines().any(|line| line.ends_with(" /program"));
        return i32::from(!is_named) + 2 * i32::from(!is_found) + 4 * i32::from(!is_mapped);
    }
    let is_verbose = args.get(1) == Some(&&b"verbose"[..]);
    let mut checks = Checks::new("sandbox_check", is_verbose);
    prepare();
    let _ = chmod("/bin/sandbox_check", 0o755);
    put(&format!("{PLACE}/read/program"), b"#!/bin/true\n");
    let _ = chmod(&format!("{PLACE}/read/program"), 0o755);
    check_root(&mut checks);
    check_errors(&mut checks);
    check_files(&mut checks);
    check_descriptors(&mut checks);
    check_setuid(&mut checks);
    check_processes(&mut checks);
    check_end(&mut checks);
    check_groups(&mut checks);
    check_limits(&mut checks);
    check_cpus(&mut checks);
    check_network(&mut checks);
    check_ports(&mut checks);
    check_terminals(&mut checks);
    check_nested(&mut checks);
    check_layers(&mut checks);
    check_moves(&mut checks);
    check_forged_moves(&mut checks);
    check_layer_rules(&mut checks);
    check_layers_of_users(&mut checks);
    check_same_as_real(&mut checks);
    check_record(&mut checks);
    clean();
    checks.finish()
}

ristux_userland::program_main!(main);
