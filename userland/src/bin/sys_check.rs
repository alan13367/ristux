//! Tests what all system calls have in common: how they treat bad pointers and
//! descriptors, that exactly those exist that `docs/abi.md` lists, and that nothing that
//! a program asks for can harm the kernel. Also how programs are loaded, and what the
//! system says about itself. Run it as root.
//!
//! `sys_check random <seconds> [<seed>]` makes random calls for a longer time.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String, vec, vec::Vec};
use core::{
    ptr,
    sync::atomic::{AtomicU32, Ordering},
};
use ristux_userland::{
    checks::{self, Checks, duration, exited, millis, print, sleep, spawn, status_of, wait},
    installer_support::cstr,
    sys,
};

const EPERM: isize = -1;
const ENOENT: isize = -2;
const E2BIG: isize = -7;
const ENOEXEC: isize = -8;
const EBADF: isize = -9;
const EACCES: isize = -13;
const EFAULT: isize = -14;
const ENOTDIR: isize = -20;
const EINVAL: isize = -22;
const ESRCH: isize = -3;
const ESPIPE: isize = -29;
const ENOSPC: isize = -28;
const EAGAIN: isize = -11;
const ENOSYS: isize = -38;
const ENOTSOCK: isize = -88;
const EOPNOTSUPP: isize = -95;

const PAGE: usize = 4096;
const PLACE: &str = "/tmp/sys_check";
const AT_CWD: usize = -100isize as usize;
const KERNEL: usize = 0xffff_8000_0000_1000;
/// A user without a name, who owns nothing.
const NOBODY: u32 = 54_321;

const READ_WRITE: i32 = 2;
const CREATE: i32 = 0o100;
const TRUNCATE: i32 = 0o1000;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _start(argc: usize, argv: *const *const u8) -> ! {
    // SAFETY: these come from the kernel.
    let args = unsafe { ristux_userland::argv_slice(argc, argv) };
    let argument = |index| args.get(index).copied().map(String::from_utf8_lossy);
    let number = |index| argument(index).and_then(|text| text.parse::<u64>().ok());
    if argument(1).as_deref() == Some("stack") {
        sys::exit(use_stack(number(2).unwrap_or(1)));
    }
    // Every check starts with a new directory.
    remove_all();
    let _ = sys::mkdir(c"/tmp/sys_check".as_ptr().cast(), 0o777);
    let _ = sys::chmod(c"/tmp/sys_check".as_ptr().cast(), 0o777);

    let mode = argument(1);
    let is_verbose = mode.as_deref() == Some("-v");
    let mut checks = Checks::new("sys_check", is_verbose);
    if mode.as_deref() == Some("random") {
        let seconds = number(2).unwrap_or(60);
        random_calls(&mut checks, seconds * 1000, number(3).unwrap_or(millis()));
    } else {
        // With `-f`, only what calls do, and not how they fail.
        let is_complete = mode.as_deref() != Some("-f");
        if is_complete {
            known_calls(&mut checks);
            bad_pointers(&mut checks);
            bad_descriptors(&mut checks);
        }
        older_calls(&mut checks);
        programs(&mut checks);
        scripts(&mut checks);
        arguments(&mut checks);
        about_the_system(&mut checks);
        times(&mut checks);
        reading_the_clock(&mut checks);
        setting_the_clock(&mut checks);
        in_child(&mut checks, "identities", identities);
        in_child(&mut checks, "names in directories", names_in_directories);
        in_child(&mut checks, "other calls", other_calls);
        limits(&mut checks);
        devices(&mut checks);
        messages(&mut checks);
        start_facts(&mut checks, argc, argv);
        clones(&mut checks);
        threads_of_clone(&mut checks);
        futexes(&mut checks);
        owned_locks(&mut checks);
        many_messages(&mut checks);
        socket_options(&mut checks);
        small_numbers(&mut checks);
        failed_calls_leave_nothing(&mut checks);
        process_files(&mut checks);
        if is_complete {
            random_calls(&mut checks, 3000, 1);
        }
    }
    remove_all();
    sys::exit(checks.finish())
}

fn remove_all() {
    let _ = status_of(|| run("/bin/rm", &["rm", "-rf", PLACE]) as i32);
}

/// Replaces this process. Returns only with an error.
fn run(program: &str, args: &[&str]) -> isize {
    run_with(program, args, &[])
}

fn run_with(program: &str, args: &[&str], environment: &[&str]) -> isize {
    let list = |texts: &[&str]| -> Vec<Vec<u8>> {
        texts.iter().map(|text| cstr(text.as_bytes())).collect()
    };
    let (args, environment) = (list(args), list(environment));
    let pointers = |texts: &[Vec<u8>]| -> Vec<*const u8> {
        let ends = [ptr::null()];
        texts.iter().map(|text| text.as_ptr()).chain(ends).collect()
    };
    sys::execve(
        cstr(program.as_bytes()).as_ptr(),
        pointers(&args).as_ptr(),
        pointers(&environment).as_ptr(),
    )
}

fn open(path: &str, flags: i32) -> i32 {
    sys::open(cstr(path.as_bytes()).as_ptr(), flags, 0o666) as i32
}

/// Writes a file, and gives it a mode.
fn write_file(path: &str, data: &[u8], mode: u32) {
    let fd = open(path, READ_WRITE | CREATE | TRUNCATE);
    let _ = sys::write(fd, data);
    let _ = sys::fchmod(fd, mode);
    let _ = sys::close(fd);
}

fn read_file(path: &str) -> Vec<u8> {
    let fd = open(path, 0);
    let mut data = vec![0; 64 * 1024];
    let mut len = 0;
    while let count @ 1.. = sys::read(fd, &mut data[len..]) {
        len += count as usize;
    }
    let _ = sys::close(fd);
    data.truncate(len);
    data
}

fn call(number: usize, args: [usize; 6]) -> isize {
    let [a, b, c, d, e, f] = args;
    // SAFETY: the kernel must survive all arguments. Those that make it write to the memory
    // of this program are given by functions that expect this.
    unsafe { sys::syscall6(number, a, b, c, d, e, f) }
}

fn call_with(number: usize, args: &[usize]) -> isize {
    let mut all = [0; 6];
    all[..args.len()].copy_from_slice(args);
    call(number, all)
}

fn map(len: usize, protection: i32) -> usize {
    sys::mmap(0, len, protection, 0x22, -1, 0) as usize
}

/// Calls that end or stop the caller, or make another one.
const NOT_ALONE: [&str; 10] = [
    "rt_sigreturn",
    "pause",
    "clone",
    "fork",
    "vfork",
    "exit",
    "exit_group",
    "rt_sigsuspend",
    "sync",
    "ristux_thread_create",
];

fn known_calls(checks: &mut Checks) {
    let documented: Vec<_> = checks::documented_calls().collect();
    checks.that("the documentation has a table", documented.len() > 150);
    let mut wrong = String::new();
    for number in (0..1024).chain([usize::MAX, 1 << 32, 1 << 63]) {
        if !documented.iter().any(|(known, _)| *known == number) && call(number, [0; 6]) != ENOSYS {
            wrong += &format!(" {number}");
        }
    }
    checks.that(&format!("no other calls exist:{wrong}"), wrong.is_empty());

    // Each in its own process, because many change what it may do. Without rights, and with
    // arguments that nothing can accept.
    let mut wrong = String::new();
    for (number, name) in documented {
        if NOT_ALONE.contains(&name) {
            continue;
        }
        let status = status_of(|| {
            let _ = sys::setuid(NOBODY);
            let _ = sys::alarm(5);
            i32::from(call(number, [usize::MAX; 6]) == ENOSYS)
        });
        if status == exited(1) {
            wrong += &format!(" {name}");
        }
    }
    checks.that(&format!("all of them exist:{wrong}"), wrong.is_empty());
}

/// Stands for the bad pointer in a list of arguments.
const BAD: usize = 0xbad0_0000_0000_0bad;

/// What the calls in the lists below use besides the bad pointer.
struct Things {
    /// Memory that a program can use.
    memory: usize,
    path: usize,
    file: usize,
    directory: usize,
    socket: usize,
    /// Two ends of a connection. There is something to read from the first one.
    ends: [usize; 2],
    epoll: usize,
    timer: usize,
    notices: usize,
    pipe: [usize; 2],
}

impl Things {
    fn new() -> Self {
        let memory = map(4 * PAGE, 3);
        let path = format!("{PLACE}/file\0");
        let file = open(path.trim_end_matches('\0'), READ_WRITE | CREATE) as usize;
        let _ = sys::pwrite64(file as i32, &[b'x'; 100], 0);
        // SAFETY: this memory is new.
        unsafe {
            ptr::copy_nonoverlapping(path.as_ptr(), (memory + PAGE) as *mut u8, path.len());
        }
        let mut ends = [-1; 2];
        let _ = sys::socketpair(1, &mut ends);
        let _ = sys::write(ends[1], b"something");
        let epoll = sys::epoll_create(0) as i32;
        let _ = sys::epoll_ctl(epoll, 1, ends[0], 1, 0);
        let pipe = checks::pipe();
        let _ = sys::write(pipe[1], b"something");
        Self {
            memory,
            path: memory + PAGE,
            file,
            directory: open(PLACE, 0) as usize,
            socket: sys::socket(2, 1, 0) as usize,
            ends: ends.map(|end| end as usize),
            epoll: epoll as usize,
            timer: sys::timerfd_create(1, 0) as usize,
            notices: sys::inotify_init(0) as usize,
            pipe: pipe.map(|end| end as usize),
        }
    }
}

type Case = (&'static str, Vec<usize>);

/// Calls that read from an address.
fn calls_that_read(things: &Things) -> Vec<Case> {
    let Things {
        memory: m,
        path: p,
        file: f,
        directory: d,
        socket: s,
        ends: [_, end],
        epoll,
        timer,
        notices,
        ..
    } = *things;
    vec![
        ("open", vec![BAD, 0, 0]),
        ("stat", vec![BAD, m]),
        ("lstat", vec![BAD, m]),
        ("access", vec![BAD, 0]),
        ("execve", vec![BAD, 0, 0]),
        ("execve", vec![p, BAD, 0]),
        ("execve", vec![p, 0, BAD]),
        ("truncate", vec![BAD, 0]),
        ("chdir", vec![BAD]),
        ("rename", vec![BAD, p]),
        ("rename", vec![p, BAD]),
        ("mkdir", vec![BAD, 0o777]),
        ("rmdir", vec![BAD]),
        ("link", vec![BAD, p]),
        ("link", vec![p, BAD]),
        ("unlink", vec![BAD]),
        ("symlink", vec![BAD, p]),
        ("symlink", vec![p, BAD]),
        ("readlink", vec![BAD, m, 10]),
        ("chmod", vec![BAD, 0o777]),
        ("chown", vec![BAD, 0, 0]),
        ("lchown", vec![BAD, 0, 0]),
        ("creat", vec![BAD, 0]),
        ("mknod", vec![BAD, 0o010666, 0]),
        ("statfs", vec![BAD, m]),
        ("chroot", vec![BAD]),
        ("umount2", vec![BAD, 0]),
        ("utime", vec![BAD, 0]),
        ("utime", vec![p, BAD]),
        ("utimes", vec![BAD, 0]),
        ("utimes", vec![p, BAD]),
        ("openat", vec![d, BAD, 0, 0]),
        ("mkdirat", vec![d, BAD, 0o777]),
        ("mknodat", vec![d, BAD, 0o010666, 0]),
        ("fchownat", vec![d, BAD, 0, 0, 0]),
        ("futimesat", vec![d, BAD, 0]),
        ("newfstatat", vec![d, BAD, m, 0]),
        ("unlinkat", vec![d, BAD, 0]),
        ("renameat", vec![d, BAD, d, p]),
        ("renameat", vec![d, p, d, BAD]),
        ("renameat2", vec![d, BAD, d, p, 0]),
        ("renameat2", vec![d, p, d, BAD, 0]),
        ("linkat", vec![d, BAD, d, p, 0]),
        ("linkat", vec![d, p, d, BAD, 0]),
        ("symlinkat", vec![BAD, d, p]),
        ("symlinkat", vec![p, d, BAD]),
        ("readlinkat", vec![d, BAD, m, 10]),
        ("fchmodat", vec![d, BAD, 0o777]),
        ("fchmodat2", vec![d, BAD, 0o777, 0]),
        ("faccessat", vec![d, BAD, 0]),
        ("utimensat", vec![d, BAD, 0, 0]),
        ("utimensat", vec![d, p, BAD, 0]),
        ("statx", vec![d, BAD, 0, 0xfff, m]),
        ("write", vec![f, BAD, 10]),
        ("write", vec![end, BAD, 10]),
        ("pwrite64", vec![f, BAD, 10, 0]),
        ("writev", vec![f, BAD, 1]),
        ("sendto", vec![end, BAD, 10, 0, 0, 0]),
        ("sendmsg", vec![end, BAD, 0]),
        ("sendmmsg", vec![end, BAD, 1, 0]),
        ("connect", vec![s, BAD, 16]),
        ("bind", vec![s, BAD, 16]),
        ("setsockopt", vec![s, 1, 2, BAD, 4]),
        ("pwritev", vec![f, BAD, 1, 0]),
        ("pwritev2", vec![f, BAD, 1, 0, 0, 0]),
        ("faccessat2", vec![d, BAD, 0, 0]),
        ("inotify_add_watch", vec![notices, BAD, 2]),
        ("memfd_create", vec![BAD, 0]),
        ("signalfd", vec![usize::MAX, BAD, 8]),
        ("signalfd4", vec![usize::MAX, BAD, 8, 0]),
        ("settimeofday", vec![BAD, 0]),
        ("settimeofday", vec![0, BAD]),
        ("adjtimex", vec![BAD]),
        ("clock_adjtime", vec![0, BAD]),
        ("clock_settime", vec![0, BAD]),
        ("nanosleep", vec![BAD, 0]),
        ("clock_nanosleep", vec![1, 0, BAD, 0]),
        ("rt_sigaction", vec![10, BAD, 0, 8]),
        ("rt_sigprocmask", vec![0, BAD, 0, 8]),
        ("rt_sigtimedwait", vec![BAD, 0, 0, 8]),
        ("sigaltstack", vec![BAD, 0]),
        ("epoll_ctl", vec![epoll, 1, s, BAD]),
        ("timerfd_settime", vec![timer, 0, BAD, 0]),
        ("setitimer", vec![0, BAD, 0]),
        ("setrlimit", vec![7, BAD]),
        ("prlimit64", vec![0, 7, BAD, 0]),
        ("setgroups", vec![1, BAD]),
        ("sethostname", vec![BAD, 4]),
        ("sched_setparam", vec![0, BAD]),
        ("sched_setscheduler", vec![0, 0, BAD]),
        ("sched_setattr", vec![0, BAD, 0]),
        ("sched_setaffinity", vec![0, 8, BAD]),
        // These read a list, and write to it afterwards.
        ("poll", vec![BAD, 1, 0]),
        ("ppoll", vec![BAD, 1, 0, 0, 8]),
        ("select", vec![1, BAD, 0, 0, 0]),
        ("pselect6", vec![1, 0, BAD, 0, 0, 0]),
        ("readv", vec![f, BAD, 1]),
        ("preadv", vec![f, BAD, 1, 0]),
        ("preadv2", vec![f, BAD, 1, 0, 0, 0]),
        ("recvmsg", vec![end, BAD, 0]),
        ("recvmmsg", vec![end, BAD, 1, 0, 0]),
        ("sendfile", vec![f, f, BAD, 1]),
        ("copy_file_range", vec![f, BAD, f, 0, 1, 0]),
    ]
}

/// Calls that write to an address.
fn calls_that_write(things: &Things) -> Vec<Case> {
    let Things {
        memory: m,
        path: p,
        file: f,
        directory: d,
        socket: s,
        ends: [end, _],
        epoll,
        timer,
        pipe: [output, _],
        ..
    } = *things;
    vec![
        ("read", vec![end, BAD, 1]),
        ("read", vec![output, BAD, 1]),
        ("pread64", vec![f, BAD, 1, 0]),
        ("stat", vec![p, BAD]),
        ("lstat", vec![p, BAD]),
        ("fstat", vec![f, BAD]),
        ("newfstatat", vec![d, p, BAD, 0]),
        ("statx", vec![d, p, 0, 0xfff, BAD]),
        ("statfs", vec![p, BAD]),
        ("fstatfs", vec![f, BAD]),
        ("getdents", vec![d, BAD, 1000]),
        ("getdents64", vec![d, BAD, 1000]),
        ("getcwd", vec![BAD, 1000]),
        ("pipe", vec![BAD]),
        ("pipe2", vec![BAD, 0]),
        ("socketpair", vec![1, 1, 0, BAD]),
        ("getsockname", vec![s, m, BAD]),
        ("getsockopt", vec![s, 1, 3, m, BAD]),
        ("recvfrom", vec![end, BAD, 1, 0, 0, 0]),
        ("epoll_wait", vec![epoll, BAD, 1, 0]),
        ("epoll_pwait", vec![epoll, BAD, 1, 0, 0, 8]),
        ("timerfd_gettime", vec![timer, BAD]),
        ("getitimer", vec![0, BAD]),
        ("uname", vec![BAD]),
        ("gettimeofday", vec![BAD, 0]),
        ("time", vec![BAD]),
        ("times", vec![BAD]),
        ("clock_gettime", vec![1, BAD]),
        ("clock_getres", vec![1, BAD]),
        ("sysinfo", vec![BAD]),
        ("syslog", vec![3, BAD, 4096]),
        ("getrusage", vec![0, BAD]),
        ("getrlimit", vec![7, BAD]),
        ("prlimit64", vec![0, 7, 0, BAD]),
        ("getgroups", vec![10, BAD]),
        ("getresuid", vec![BAD, m, m]),
        ("getresuid", vec![m, BAD, m]),
        ("getresuid", vec![m, m, BAD]),
        ("getresgid", vec![BAD, m, m]),
        ("getresgid", vec![m, BAD, m]),
        ("getresgid", vec![m, m, BAD]),
        ("rt_sigaction", vec![10, 0, BAD, 8]),
        ("rt_sigprocmask", vec![0, 0, BAD, 8]),
        ("rt_sigpending", vec![BAD, 8]),
        ("sigaltstack", vec![0, BAD]),
        ("sched_getaffinity", vec![0, 128, BAD]),
        ("sched_getparam", vec![0, BAD]),
        ("sched_rr_get_interval", vec![0, BAD]),
        ("getcpu", vec![BAD, 0]),
        ("getcpu", vec![0, BAD]),
        ("getrandom", vec![BAD, 8, 0]),
        ("get_robust_list", vec![0, BAD, m]),
        ("get_robust_list", vec![0, m, BAD]),
    ]
}

fn bad_pointers(checks: &mut Checks) {
    let numbers: Vec<_> = checks::documented_calls().collect();
    let things = Things::new();
    let _ = sys::setgroups(&[1, 2, 3]);
    let read_only = map(PAGE, 1);
    let no_access = map(PAGE, 0);
    let edge = map(2 * PAGE, 3);
    // Last, because later mappings would use it.
    let hole = edge + PAGE;
    let _ = sys::munmap(hole, PAGE);
    let everywhere = [
        ("a low address", 1),
        ("a hole", hole),
        ("no access", no_access),
        ("the kernel", KERNEL),
        ("no real address", 1 << 63),
        ("the end of all addresses", usize::MAX - 1),
        ("the first address after the program", 0x7fff_ffff_f000),
    ];
    let mut try_all = |cases: Vec<Case>, places: &[(&str, usize)]| {
        for (name, args) in cases {
            let number = numbers.iter().find(|(_, known)| *known == name);
            let Some((number, _)) = number else {
                checks.that(&format!("{name} is in the documentation"), false);
                continue;
            };
            let position = args.iter().position(|arg| *arg == BAD).unwrap_or(0);
            let mut wrong = String::new();
            for (place, address) in places {
                let mut args = args.clone();
                args[position] = *address;
                let found = call_with(*number, &args);
                if found != EFAULT {
                    wrong += &format!(" {place}: {found};");
                }
            }
            let name = format!("{name} with a bad argument {}{wrong}", position + 1);
            checks.that(&name, wrong.is_empty());
        }
    };
    try_all(calls_that_read(&things), &everywhere);
    let mut places = everywhere.to_vec();
    places.push(("memory that is only for reading", read_only));
    try_all(calls_that_write(&things), &places);

    // A failed call must not use up what it could not hand over.
    let mut data = [0; 20];
    checks.is(
        "the data is still there",
        sys::read(things.ends[0] as i32, &mut data),
        9,
    );
    checks.is(
        "also in the pipe",
        sys::read(things.pipe[0] as i32, &mut data),
        9,
    );
    let next = sys::dup(0);
    let _ = sys::close(next as i32);
    let _ = sys::pipe(hole as *mut i32);
    checks.is("no descriptor is lost", sys::dup(0), next);
    let _ = sys::close(next as i32);

    // Half of the output fits.
    let end = hole;
    let file = things.file;
    checks.is("read to the edge", call_with(17, &[file, end - 4, 4, 0]), 4);
    let over = call_with(17, &[file, end - 4, 8, 0]);
    checks.that(
        &format!("read over the edge ({over})"),
        over == EFAULT || over == 4,
    );
    checks.is(
        "a structure over the edge",
        call_with(5, &[file, end - 8]),
        EFAULT,
    );
    let text = format!("{PLACE}/file");
    // SAFETY: this ends where the memory ends, without a zero.
    unsafe {
        ptr::copy_nonoverlapping(text.as_ptr(), (end - text.len()) as *mut u8, text.len());
    }
    checks.is(
        "a path without an end",
        call_with(21, &[end - text.len(), 0]),
        EFAULT,
    );
    checks.is(
        "a length that wraps",
        call_with(1, &[file, edge, usize::MAX - 100]),
        EFAULT,
    );
}

fn bad_descriptors(checks: &mut Checks) {
    let numbers: Vec<_> = checks::documented_calls().collect();
    let number = |name: &str| {
        let found = numbers.iter().find(|(_, known)| *known == name);
        found.map_or(usize::MAX, |(number, _)| *number)
    };
    let things = Things::new();
    let Things {
        memory: m,
        file: f,
        directory: d,
        pipe,
        ..
    } = things;
    // SAFETY: this memory is new. It is a path that needs a directory.
    unsafe { ptr::copy_nonoverlapping(b"file\0".as_ptr(), (m + 2 * PAGE) as *mut u8, 5) };
    let relative = m + 2 * PAGE;

    let on_descriptors: [(&str, &[usize]); 54] = [
        ("read", &[m, 1]),
        ("write", &[m, 1]),
        ("close", &[]),
        ("fstat", &[m]),
        ("lseek", &[0, 0]),
        ("ioctl", &[0x5401, m]),
        ("pread64", &[m, 1, 0]),
        ("pwrite64", &[m, 1, 0]),
        ("readv", &[m, 1]),
        ("writev", &[m, 1]),
        ("preadv", &[m, 1, 0]),
        ("pwritev", &[m, 1, 0]),
        ("preadv2", &[m, 1, 0, 0, 0]),
        ("pwritev2", &[m, 1, 0, 0, 0]),
        ("inotify_add_watch", &[relative, 2]),
        ("inotify_rm_watch", &[1]),
        ("dup", &[]),
        ("dup2", &[500]),
        ("dup3", &[500, 0]),
        ("fcntl", &[1, 0]),
        ("fsync", &[]),
        ("fdatasync", &[]),
        ("ftruncate", &[0]),
        ("fallocate", &[0, 0, 1]),
        ("getdents", &[m, 1000]),
        ("getdents64", &[m, 1000]),
        ("fchdir", &[]),
        ("fchmod", &[0o666]),
        ("fchown", &[0, 0]),
        ("fstatfs", &[m]),
        ("flock", &[2]),
        ("fadvise64", &[0, 0, 0]),
        ("epoll_wait", &[m, 1, 0]),
        ("epoll_ctl", &[1, 0, m]),
        ("timerfd_gettime", &[m]),
        ("timerfd_settime", &[0, m, 0]),
        ("openat", &[relative, 0, 0]),
        ("newfstatat", &[relative, m, 0]),
        ("faccessat", &[relative, 0]),
        ("faccessat2", &[relative, 0, 0]),
        ("fchmodat", &[relative, 0o666]),
        ("readlinkat", &[relative, m, 10]),
        ("unlinkat", &[relative, 0]),
        ("mkdirat", &[relative, 0o777]),
        ("connect", &[m, 16]),
        ("accept", &[0, 0]),
        ("bind", &[m, 16]),
        ("listen", &[1]),
        ("shutdown", &[2]),
        ("getsockname", &[m, m + 100]),
        ("getsockopt", &[1, 3, m, m + 100]),
        ("setsockopt", &[1, 2, m, 4]),
        ("sendto", &[m, 1, 0, 0, 0]),
        ("recvfrom", &[m, 1, 0, 0, 0]),
    ];
    for (name, rest) in on_descriptors {
        let mut wrong = String::new();
        for fd in [-1isize as usize, 700, 1 << 20, i32::MIN as usize] {
            let mut args = vec![fd];
            args.extend_from_slice(rest);
            let found = call_with(number(name), &args);
            if found != EBADF {
                wrong += &format!(" {}: {found};", fd as i32);
            }
        }
        checks.that(&format!("{name} without a file{wrong}"), wrong.is_empty());
    }

    let mut expect = |name: &str, args: &[usize], expected: isize| {
        checks.is(
            &format!("{name}, wrong kind of file"),
            call_with(number(name), args),
            expected,
        );
    };
    expect("lseek", &[pipe[0], 0, 0], ESPIPE);
    expect("pread64", &[pipe[0], m, 1, 0], ESPIPE);
    expect("getdents64", &[f, m, 1000], ENOTDIR);
    expect("fchdir", &[f], ENOTDIR);
    expect("openat", &[f, relative, 0, 0], ENOTDIR);
    expect("unlinkat", &[f, relative, 0], ENOTDIR);
    expect("read", &[d, m, 1], -21);
    expect("read", &[pipe[1], m, 1], EBADF);
    expect("write", &[pipe[0], m, 1], EBADF);
    expect("fsync", &[pipe[0]], EINVAL);
    expect("ftruncate", &[pipe[1], 0], EINVAL);
    expect("epoll_wait", &[f, m, 1, 0], EINVAL);
    expect("timerfd_gettime", &[f, m], EINVAL);
    for (name, args) in [
        ("connect", &[f, m, 16][..]),
        ("accept", &[f, 0, 0]),
        ("bind", &[f, m, 16]),
        ("listen", &[f, 1]),
        ("shutdown", &[f, 2]),
        ("getsockname", &[f, m, m + 100]),
        ("getpeername", &[f, m, m + 100]),
        ("getsockopt", &[f, 1, 3, m, m + 100]),
        ("setsockopt", &[f, 1, 2, m, 4]),
        ("sendto", &[f, m, 1, 0, 0, 0]),
        ("recvfrom", &[f, m, 1, 0, 0, 0]),
    ] {
        expect(name, args, ENOTSOCK);
    }
}

/// Programs rarely use these, because newer ones do more. They must do the same.
fn older_calls(checks: &mut Checks) {
    let directory = open(PLACE, 0) as usize;
    let path = |name: &str| cstr(format!("{PLACE}/{name}").as_bytes());
    let exists = |name: &str| sys::access(path(name).as_ptr(), 0) == 0;
    write_file(&format!("{PLACE}/one"), b"one", 0o644);
    let (one, two, three) = (path("one"), path("two"), path("three"));
    let address = |text: &[u8]| text.as_ptr() as usize;

    checks.is("rename", call_with(82, &[address(&one), address(&two)]), 0);
    checks.that("the name is new", exists("two") && !exists("one"));
    checks.is("link", call_with(86, &[address(&two), address(&one)]), 0);
    checks.is(
        "symlink",
        call_with(88, &[address(b"two\0"), address(&three)]),
        0,
    );
    no_attributes(checks, &one, &three);
    let mut text = [0; 10];
    checks.is("readlink", sys::readlink(three.as_ptr(), &mut text), 3);
    checks.that("where it leads", text.starts_with(b"two\0"));
    let mut stat = [0u64; 18];
    let output = stat.as_mut_ptr() as usize;
    checks.is("stat", call_with(4, &[address(&three), output]), 0);
    checks.is("two names", stat[2] as isize, 2);

    let times = [5i64, 6];
    let _ = call_with(132, &[address(&two), times.as_ptr() as usize]);
    let _ = call_with(4, &[address(&two), output]);
    checks.that("utime", stat[9] == 5 && stat[11] == 6);
    let times = [7i64, 8, 9, 10];
    let _ = call_with(235, &[address(&two), times.as_ptr() as usize]);
    let _ = call_with(4, &[address(&two), output]);
    checks.that("utimes", stat[9..13] == [7, 8000, 9, 10_000]);
    let times = [11i64, 12, 13, 14];
    let _ = call_with(
        261,
        &[directory, address(b"two\0"), times.as_ptr() as usize],
    );
    let _ = call_with(4, &[address(&two), output]);
    checks.that("futimesat", stat[9..13] == [11, 12_000, 13, 14_000]);

    checks.is("rmdir of a file", call_with(84, &[address(&two)]), ENOTDIR);
    let _ = sys::mkdirat(directory as i32, c"sub".as_ptr().cast(), 0o755);
    checks.is("rmdir", call_with(84, &[address(&path("sub"))]), 0);
    checks.is("again", call_with(84, &[address(&path("sub"))]), ENOENT);

    // The old list of names has the kind at the end of each entry.
    let mut data = vec![0u8; 4096];
    let len = call_with(78, &[directory, data.as_mut_ptr() as usize, 4096]);
    let mut names = Vec::new();
    let mut at = 0;
    while at < len.max(0) as usize {
        let entry_len = usize::from(u16::from_le_bytes([data[at + 16], data[at + 17]]));
        let name = data[at + 18..].split(|byte| *byte == 0).next();
        names.push(String::from_utf8_lossy(name.unwrap_or_default()).into_owned());
        if names.last().is_some_and(|name| name == "three") {
            checks.is("the kind of a link", data[at + entry_len - 1] as isize, 10);
        }
        at += entry_len.max(1);
    }
    for name in [".", "..", "one", "two", "three"] {
        checks.that(
            &format!("getdents finds {name}"),
            names.iter().any(|n| n == name),
        );
    }
    let _ = sys::close(directory as i32);

    // Which of these pipes are ready?
    let full = checks::pipe();
    let empty = checks::pipe();
    let _ = sys::write(full[1], b"x");
    let mut set = 1u64 << full[0] | 1 << empty[0];
    let count = full[0].max(empty[0]) as usize + 1;
    let mut time = [0i64, 0];
    let time = time.as_mut_ptr() as usize;
    let place = &raw mut set as usize;
    checks.is("select", call_with(23, &[count, place, 0, 0, time]), 1);
    checks.that("the right one", set == 1 << full[0]);
    set = 1 << empty[0];
    checks.is("pselect6", call_with(270, &[count, place, 0, 0, time]), 0);
    checks.that("no one", set == 0);
    checks::close(full);
    checks::close(empty);
}

/// A program that ends with 42, and what is wrong with it.
struct Elf {
    kind: u16,
    machine: u16,
    class: u8,
    entry: u64,
    table: u64,
    entry_len: u16,
    /// Flags, position in the file, address, and lengths in the file and in memory.
    segments: Vec<[u64; 5]>,
    /// What has to load it, with the zero at the end.
    interpreter: Option<&'static [u8]>,
    len: usize,
}

const CODE: u64 = 0x5000_0000;
const READ: u64 = 4;
const WRITE: u64 = 2;
const EXECUTE: u64 = 1;

impl Elf {
    fn new() -> Self {
        Self {
            kind: 2,
            machine: 0x3e,
            class: 2,
            entry: CODE + 0x800,
            table: 64,
            entry_len: 56,
            segments: vec![[READ | EXECUTE, 0, CODE, 0x1000, 0x1000]],
            interpreter: None,
            len: 0x1000,
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut data = vec![0; 0x1000];
        let mut put = |at: usize, bytes: &[u8]| data[at..at + bytes.len()].copy_from_slice(bytes);
        put(0, b"\x7fELF");
        put(4, &[self.class, 1, 1]);
        put(16, &self.kind.to_le_bytes());
        put(18, &self.machine.to_le_bytes());
        put(24, &self.entry.to_le_bytes());
        put(32, &self.table.to_le_bytes());
        put(54, &self.entry_len.to_le_bytes());
        let count = self.segments.len() + usize::from(self.interpreter.is_some());
        put(56, &(count as u16).to_le_bytes());
        for (index, [flags, offset, address, in_file, in_memory]) in
            self.segments.iter().enumerate()
        {
            let at = 64 + 56 * index;
            put(at, &1u32.to_le_bytes());
            put(at + 4, &(*flags as u32).to_le_bytes());
            put(at + 8, &offset.to_le_bytes());
            put(at + 16, &address.to_le_bytes());
            put(at + 32, &in_file.to_le_bytes());
            put(at + 40, &in_memory.to_le_bytes());
            put(at + 48, &0x1000u64.to_le_bytes());
        }
        if let Some(path) = self.interpreter {
            let at = 64 + 56 * self.segments.len();
            put(at, &3u32.to_le_bytes());
            put(at + 8, &0xe00u64.to_le_bytes());
            put(at + 32, &(path.len() as u64).to_le_bytes());
            put(0xe00, path);
        }
        // Ends with the number at the start of the stack.
        // mov rdi, [rsp]; mov eax, 60; syscall
        put(
            0xa00,
            &[0x48, 0x8b, 0x3c, 0x24, 0xb8, 60, 0, 0, 0, 0x0f, 0x05],
        );
        // mov eax, 60; mov edi, 42; syscall
        put(0x800, &[0xb8, 60, 0, 0, 0, 0xbf, 42, 0, 0, 0, 0x0f, 0x05]);
        // Gets memory for everything, writes a function that returns 1 there, calls it, changes
        // that to 41, calls it again, and ends with the sum. Without the memory, it ends with
        // the error.
        put(
            0xb00,
            &[
                0xb8, 9, 0, 0, 0, 0x31, 0xff, 0xbe, 0, 0x10, 0, 0, 0xba, 7, 0, 0, 0, 0x41, 0xba,
                0x22, 0, 0, 0, 0x49, 0xc7, 0xc0, 0xff, 0xff, 0xff, 0xff, 0x45, 0x31, 0xc9, 0x0f,
                0x05, 0x48, 0x85, 0xc0, 0x78, 0x1e, 0x48, 0x89, 0xc3, 0xc7, 0x03, 0xb8, 1, 0, 0,
                0x66, 0xc7, 0x43, 4, 0, 0xc3, 0xff, 0xd3, 0x89, 0xc5, 0xc6, 0x43, 1, 41, 0xff,
                0xd3, 0x8d, 0x3c, 0x28, 0xeb, 2, 0x89, 0xc7, 0xb8, 60, 0, 0, 0, 0x0f, 0x05,
            ],
        );
        // Ends with the sum of the first and last byte of what must be zero.
        // mov rsi, CODE + 0x3000; movzx edi, [rsi - 0x1000]; add dil, [rsi - 1]; syscall
        let zero_test: &[u8] = &[
            0xb8, 60, 0, 0, 0, 0xbe, 0, 0x30, 0, 0x50, 0x0f, 0xb6, 0xbe, 0, 0xf0, 0xff, 0xff, 0x40,
            0x02, 0x7e, 0xff, 0x0f, 0x05,
        ];
        put(0x900, zero_test);
        data[0xf00..].fill(0xee);
        data.resize(self.len, 0);
        data
    }
}

/// Tries to run a file. Returns the status, or the error of `execve` as a negative number.
fn result_of(path: &str, args: &[&str]) -> isize {
    let [output, input] = checks::pipe();
    let _ = sys::fcntl(input, 2, 1);
    let pid = spawn(|| {
        let error = run(path, args);
        let _ = sys::write(input, &error.to_le_bytes());
        0
    });
    let _ = sys::close(input);
    let mut error = [0; 8];
    let len = sys::read(output, &mut error);
    let _ = sys::close(output);
    let status = wait(pid, 0).1;
    if len == 8 {
        isize::from_le_bytes(error)
    } else {
        status as isize
    }
}

fn programs(checks: &mut Checks) {
    let path = format!("{PLACE}/program");
    let mut try_bytes = |name: &str, data: &[u8], expected: isize| {
        let _ = sys::unlink(cstr(path.as_bytes()).as_ptr());
        write_file(&path, data, 0o755);
        checks.is(name, result_of(&path, &["program"]), expected);
    };
    const FINE: isize = 42 << 8;

    let good = Elf::new().to_bytes();
    try_bytes("a small program", &good, FINE);
    try_bytes("an empty file", b"", ENOEXEC);
    try_bytes("a text", b"exit 42\n", ENOEXEC);
    try_bytes("half a header", &good[..40], ENOEXEC);
    try_bytes("only a header", &good[..64], ENOEXEC);
    try_bytes("half a table", &good[..100], ENOEXEC);

    type Change = fn(&mut Elf);
    let changes: [(&str, isize, Change); 24] = [
        ("for another machine", ENOEXEC, |elf| elf.machine = 0xb7),
        ("for 32 bits", ENOEXEC, |elf| elf.class = 1),
        ("an object file", ENOEXEC, |elf| elf.kind = 1),
        ("no segments", ENOEXEC, |elf| elf.segments.clear()),
        ("small entries in the table", ENOEXEC, |elf| {
            elf.entry_len = 8
        }),
        ("a table after the end", ENOEXEC, |elf| elf.table = 1 << 40),
        ("a table at the end of all numbers", ENOEXEC, |elf| {
            elf.table = u64::MAX - 10;
        }),
        ("more in the file than in memory", ENOEXEC, |elf| {
            elf.segments[0][4] = 0x900;
        }),
        ("a length that wraps", ENOEXEC, |elf| {
            elf.segments[0][4] = u64::MAX - 0x100;
        }),
        ("more memory than there is", ENOEXEC, |elf| {
            elf.segments[0][4] = 1 << 48;
        }),
        ("in the kernel", ENOEXEC, |elf| {
            elf.segments[0][2] = KERNEL as u64;
        }),
        ("at address 0", ENOEXEC, |elf| elf.segments[0][2] = 0),
        ("over the code of the kernel", ENOEXEC, |elf| {
            elf.segments[0][2] = 0x4000_0000;
        }),
        ("over the stack", ENOEXEC, |elf| {
            elf.segments
                .push([READ | WRITE, 0, 0x7fff_ffff_0000, 0, 0x1000]);
        }),
        ("two segments in one place", ENOEXEC, |elf| {
            elf.segments.push([READ | EXECUTE, 0, CODE, 0x1000, 0x1000]);
        }),
        ("writable code", ENOEXEC, |elf| {
            elf.segments[0][0] = READ | WRITE | EXECUTE;
        }),
        ("an address that does not fit the file", ENOEXEC, |elf| {
            elf.segments[0][1] = 0x10;
        }),
        ("a start outside", ENOEXEC, |elf| elf.entry = 0x6000_0000),
        ("a start in the kernel", ENOEXEC, |elf| {
            elf.entry = KERNEL as u64
        }),
        ("a start in data", ENOEXEC, |elf| {
            elf.segments.push([READ, 0, CODE + 0x1000, 0x1000, 0x1000]);
            elf.entry = CODE + 0x1800;
        }),
        ("a file that is too short", ENOEXEC, |elf| {
            elf.segments[0] = [READ | EXECUTE, 0x5000, CODE, 0x1000, 0x1000];
        }),
        ("zeros after the data", 0, |elf| {
            elf.segments
                .push([READ | WRITE, 0xf00, CODE + 0x1f00, 0x100, 0x1100]);
            elf.entry = CODE + 0x900;
        }),
        ("zeros in the same page as the data", 0, |elf| {
            elf.segments
                .push([READ | WRITE, 0, CODE + 0x2000, 0x0, 0x1000]);
            elf.entry = CODE + 0x900;
        }),
        ("many pages of zeros", FINE, |elf| {
            elf.segments
                .push([READ | WRITE, 0, CODE + 0x10000, 0, 1 << 30]);
        }),
    ];
    for (name, expected, change) in changes {
        let mut elf = Elf::new();
        change(&mut elf);
        try_bytes(name, &elf.to_bytes(), expected);
    }

    linux_programs(checks);

    checks.is("a directory", result_of("/tmp", &["tmp"]), EACCES);
    checks.is(
        "a missing file",
        result_of("/tmp/sys_check/none", &["none"]),
        ENOENT,
    );
    checks.is("below a file", result_of("/bin/sh/x", &["x"]), ENOTDIR);
    checks.is("a device", result_of("/dev/null", &["null"]), EACCES);
    write_file(&path, &good, 0o644);
    checks.is("without the right", result_of(&path, &["program"]), EACCES);

    // After an error, the old program goes on as if nothing had happened.
    let status = status_of(|| {
        let memory = map(PAGE, 3) as *mut u8;
        // SAFETY: this memory is new.
        unsafe { memory.write(77) };
        write_file(
            &path,
            &Elf {
                entry: 1,
                ..Elf::new()
            }
            .to_bytes(),
            0o755,
        );
        for _ in 0..100 {
            if run(&path, &["program"]) != ENOEXEC {
                return 1;
            }
        }
        // SAFETY: as above.
        unsafe { memory.read().into() }
    });
    checks.is("the old program goes on", status as isize, 77 << 8);
}

fn scripts(checks: &mut Checks) {
    let path = format!("{PLACE}/script");
    let output = format!("{PLACE}/output");
    // Runs a script, and returns what the program that it names got.
    let result = |line: &str, args: &[&str]| -> (isize, String) {
        write_file(&path, line.as_bytes(), 0o755);
        write_file(&output, b"", 0o644);
        let status = status_of(|| {
            let fd = open(&output, 1);
            let _ = sys::dup2(fd, 1);
            -(run(&path, args) as i32)
        });
        let text = String::from_utf8_lossy(&read_file(&output)).into_owned();
        (status as isize, text)
    };
    let expect = |checks: &mut Checks, name: &str, line: &str, expected: &str| {
        let (status, text) = result(line, &["script", "a", "b c"]);
        let is_right = status == 0 && text == expected;
        checks.that(&format!("{name} ({status}, {text:?})"), is_right);
    };
    let own = format!("{path} a b c\n");
    expect(checks, "a script", "#!/bin/echo\nrest", &own);
    expect(checks, "without a second line", "#!/bin/echo", &own);
    expect(checks, "spaces", "#!  /bin/echo  \n", &own);
    expect(
        checks,
        "one argument",
        "#!/bin/echo x y\n",
        &format!("x y {own}"),
    );

    let mut fails = |name: &str, line: &str, expected: isize| {
        let (status, _) = result(line, &["script"]);
        checks.is(name, status, -expected << 8);
    };
    fails("nobody to run it", "#!\n", ENOEXEC);
    fails("a missing program", "#!/bin/nothing\n", ENOENT);
    fails("a program without the right", "#!/etc/passwd\n", EACCES);
    fails("a script that runs itself", &format!("#!{path}\n"), -40);
}

fn arguments(checks: &mut Checks) {
    let run_quietly = |args: &[&str], environment: &[&str]| {
        status_of(|| {
            let fd = open("/dev/null", 1);
            let _ = sys::dup2(fd, 1);
            -(run_with("/bin/echo", args, environment) as i32)
        }) as isize
    };
    let long = "x".repeat(100_000);
    checks.is("long arguments", run_quietly(&["echo", &long], &[&long]), 0);
    let mut many = vec!["y"; 5000];
    many[0] = "echo";
    checks.is("many arguments", run_quietly(&many, &many), 0);
    let too_long = "x".repeat(16 << 20);
    checks.is(
        "too long",
        run_quietly(&["echo", &too_long], &[]),
        -E2BIG << 8,
    );
    let too_many = vec!["x"; 1 << 20];
    checks.is("too many", run_quietly(&too_many, &[]), -E2BIG << 8);

    let output = format!("{PLACE}/environment");
    let status = status_of(|| {
        let fd = open(&output, 1 | CREATE);
        let _ = sys::dup2(fd, 1);
        run_with("/bin/env", &["env"], &["ONE=1", "TWO=2 3", "EMPTY="]) as i32
    });
    let text = read_file(&output);
    let is_right = status == 0 && text == b"ONE=1\nTWO=2 3\nEMPTY=\n";
    checks.that("the environment", is_right);

    // A list may end at the last address of a page.
    let edge = map(2 * PAGE, 3);
    let _ = sys::munmap(edge + PAGE, PAGE);
    let list = (edge + PAGE - 16) as *mut *const u8;
    // SAFETY: there is room for two pointers.
    unsafe {
        list.write(c"true".as_ptr().cast());
        list.add(1).write(ptr::null());
    }
    let status = status_of(|| {
        sys::execve(c"/bin/true".as_ptr().cast(), list, ptr::null());
        1
    });
    checks.is("a list at the end of memory", status as isize, 0);
}

fn about_the_system(checks: &mut Checks) {
    const LEN: usize = 65;
    let names = || {
        let mut data = [0u8; 6 * LEN];
        let _ = call_with(63, &[data.as_mut_ptr() as usize]);
        let text = |index: usize| {
            let field = &data[index * LEN..][..LEN];
            let len = field.iter().position(|byte| *byte == 0).unwrap_or(LEN);
            String::from_utf8_lossy(&field[..len]).into_owned()
        };
        [0, 1, 2, 3, 4].map(text)
    };
    let [system, name, release, version, machine] = names();
    checks.that("the name of the system", system == "Linux");
    checks.that("the machine", machine == "x86_64");
    checks.that("the release", release.contains('.') && !version.is_empty());

    let set_name = |name: &str| sys::sethostname(name.as_ptr(), name.len());
    checks.is("sethostname", set_name("another-name"), 0);
    checks.that("the new name", names()[1] == "another-name");
    checks.is("a name that is too long", set_name(&"n".repeat(65)), EINVAL);
    let longest = "n".repeat(64);
    checks.is("the longest one", set_name(&longest), 0);
    checks.that("is complete", names()[1] == longest);
    let _ = set_name(&name);
    let setting = open("/proc/sys/kernel/hostname", 1);
    let put = |text: &str| sys::write(setting, text.as_bytes());
    checks.is("the name as a file", put("by-file\n"), 8);
    checks.that("the name that it got", names()[1] == "by-file");
    checks.is(
        "a name in a file that is too long",
        put(&longest.repeat(2)),
        EINVAL,
    );
    let _ = sys::close(setting);
    let _ = set_name(&name);
    let status = status_of(|| {
        let _ = sys::setuid(NOBODY);
        i32::from(open("/proc/sys/kernel/hostname", 1) != EACCES as i32)
    });
    checks.is("others cannot write there", status as isize, 0);
    let status = status_of(|| {
        let _ = sys::setuid(NOBODY);
        i32::from(set_name("mine") != EPERM)
    });
    checks.is("only root may do this", status as isize, 0);
    checks.that("the old name", names()[1] == name);

    // Uptime, three loads, then memory: all, free, shared, buffers, swap, free swap.
    let mut info = [0u64; 14];
    let _ = call_with(99, &[info.as_mut_ptr() as usize]);
    let unit = info[13] as u32 as u64;
    let total = info[4] * unit / 1024;
    let known = checks::memory_info("MemTotal:") as u64;
    checks.is("all memory", total as isize, known as isize);
    checks.that("free memory", info[5] > 0 && info[5] < info[4]);
    checks.that("processes", info[10] as u16 > 2);
    let mut now = sys::Timespec::default();
    let _ = sys::clock_gettime(7, &mut now);
    checks.that("uptime", now.tv_sec.abs_diff(info[0] as i64) <= 1);
    let text = String::from_utf8_lossy(&read_file("/proc/loadavg")).into_owned();
    let loads: Vec<Option<f64>> = text.split(' ').take(3).map(|n| n.parse().ok()).collect();
    let is_same = |(text, number): (&Option<f64>, &u64)| {
        text.is_some_and(|load| (load * 65536.0 - *number as f64).abs() < 6554.0)
    };
    // They change from time to time, but not by much.
    let are_same = loads.len() == 3 && loads.iter().zip(&info[1..4]).all(is_same);
    checks.that("loads", are_same);
    let tasks = text.split(' ').nth(3).and_then(|part| part.split_once('/'));
    let tasks = tasks.map(|(running, all)| (running.parse::<u32>(), all.parse::<u32>()));
    let is_right = matches!(tasks, Some((Ok(running), Ok(all))) if 0 < running && running < all);
    checks.that("threads that run", is_right);

    let mut disk = [0u64; 15];
    let mut memory = [0u64; 15];
    let place = |data: &mut [u64; 15]| data.as_mut_ptr() as usize;
    let _ = call_with(137, &[c"/".as_ptr() as usize, place(&mut disk)]);
    let _ = call_with(137, &[c"/tmp".as_ptr() as usize, place(&mut memory)]);
    checks.that("a filesystem", disk[1] >= 1024 && disk[2] > 0);
    checks.that("its free blocks", disk[4] <= disk[3] && disk[3] <= disk[2]);
    checks.that("its files", disk[6] <= disk[5]);
    checks.that("the longest name", disk[8] == 255);
    let mut same = [0u64; 15];
    let root = open("/", 0) as usize;
    let _ = call_with(138, &[root, place(&mut same)]);
    checks.that("the same with a descriptor", same[..3] == disk[..3]);
    let _ = sys::close(root as i32);
}

fn times(checks: &mut Checks) {
    let get = |clock: i32| {
        let mut time = sys::Timespec::default();
        let error = sys::clock_gettime(clock, &mut time);
        (error, time.tv_sec * 1_000_000_000 + time.tv_nsec)
    };
    let mut pair = [0i64; 2];
    let _ = call_with(96, &[pair.as_mut_ptr() as usize, 0]);
    let of_day = (pair[0] * 1_000_000 + pair[1]) * 1000;
    let (_, real) = get(0);
    checks.that("gettimeofday", (real - of_day).abs() < 1_000_000_000);
    let mut seconds = 0i64;
    let result = call_with(201, &[&raw mut seconds as usize]);
    checks.that(
        "time",
        result as i64 == seconds && (real / 1_000_000_000 - seconds).abs() <= 1,
    );
    checks.that("after 2024", seconds > 1_704_067_200);

    for clock in [0, 1, 2, 3, 4, 5, 6, 7] {
        let mut last = get(clock).1;
        let goes_on = (0..10_000).all(|_| {
            let (error, now) = get(clock);
            let is_later = now >= last;
            last = now;
            error == 0 && is_later
        });
        checks.that(&format!("clock {clock} never goes back"), goes_on);
        let mut time = sys::Timespec::default();
        let _ = sys::clock_getres(clock, &mut time);
        let is_fine = time.tv_sec == 0 && (1..=10_000_000).contains(&time.tv_nsec);
        checks.that(&format!("the steps of clock {clock}"), is_fine);
    }
    checks.is("no such clock", get(99).0, EINVAL);

    // Busy for a while, then asleep. Only the first part counts.
    let used = || {
        let mut usage = [0i64; 18];
        let _ = call_with(98, &[0, usage.as_mut_ptr() as usize]);
        (usage[0] + usage[2]) * 1000 + (usage[1] + usage[3]) / 1000
    };
    let (used_before, clock_before) = (used(), get(2).1);
    let start = millis();
    while used() - used_before < 60 && millis() - start < 5000 {
        core::hint::spin_loop();
    }
    let busy = used() - used_before;
    checks.that(
        &format!("work uses the CPU ({busy} ms)"),
        (60..100).contains(&busy),
    );
    let _ = sleep(100);
    let after_sleep = used() - used_before;
    checks.that(
        &format!("sleep does not ({after_sleep} ms)"),
        after_sleep - busy < 40,
    );
    let by_clock = (get(2).1 - clock_before) / 1_000_000;
    let is_same = by_clock.abs_diff(after_sleep) < 40;
    checks.that(
        &format!("the clock of the process ({by_clock} ms)"),
        is_same,
    );

    // A parent gets the times of its children when it has waited for them.
    let mut ticks = [0i64; 4];
    let _ = status_of(|| {
        let start = get(2).1;
        while get(2).1 - start < 80_000_000 {}
        0
    });
    let _ = call_with(100, &[ticks.as_mut_ptr() as usize]);
    checks.that("times of children", ticks[2] + ticks[3] >= 6);
}

const CPU_TIME: usize = 0;
const FILE_SIZE: usize = 1;
const DATA: usize = 2;
const STACK: usize = 3;
const THREADS: usize = 6;
const FILES: usize = 7;
const ADDRESS_SPACE: usize = 9;
const NICE: usize = 13;
const PRIORITY: usize = 14;
const REAL_TIME: usize = 15;
const UNLIMITED: u64 = u64::MAX;

/// A limit, and up to which it can be raised.
fn limit(what: usize) -> [u64; 2] {
    let mut limit = [0; 2];
    let _ = call_with(97, &[what, limit.as_mut_ptr() as usize]);
    limit
}

/// The library that the kernel puts into each program, with which it reads the clock by itself.
fn reading_the_clock(checks: &mut Checks) {
    const PAGE: usize = 4096;
    type Read = extern "C" fn(i32, *mut sys::Timespec) -> i32;
    let maps = String::from_utf8_lossy(&read_file("/proc/self/maps")).into_owned();
    let start_of = |name: &str| {
        let line = maps.lines().find(|line| line.ends_with(name))?;
        usize::from_str_radix(line.split('-').next()?, 16).ok()
    };
    let (Some(state), Some(library)) = (start_of("[vvar]"), start_of("[vdso]")) else {
        checks.that("the pages for the clock", false);
        return;
    };
    checks.is(
        "they follow each other",
        library as isize,
        (state + PAGE) as isize,
    );
    // SAFETY: the kernel has put the header of a library there.
    let entry = unsafe {
        checks.that("a library", *(library as *const [u8; 4]) == *b"\x7fELF");
        library + *((library + 24) as *const usize)
    };
    // SAFETY: its entry point is this function.
    let read: Read = unsafe { core::mem::transmute(entry) };
    let nanos = |time: sys::Timespec| time.tv_sec * 1_000_000_000 + time.tv_nsec;
    let own = move |clock: i32| {
        let mut time = sys::Timespec::default();
        let error = read(clock, &mut time);
        (error as isize, nanos(time))
    };
    let asked = |clock: i32| {
        let mut time = sys::Timespec::default();
        let error = sys::clock_gettime(clock, &mut time);
        (error, nanos(time))
    };
    let agrees = |clock: i32| {
        (0..2000).all(|_| {
            let (before, (error, now), after) = (asked(clock).1, own(clock), asked(clock).1);
            error == 0 && before <= now && now <= after
        })
    };
    for clock in 0..8 {
        checks.that(&format!("clock {clock} without the kernel"), agrees(clock));
    }
    checks.is("no such clock without the kernel", own(99).0, EINVAL);
    checks.is("a clock before the first one", own(-1).0, asked(-1).0);

    // While the clock is moved slowly, in both directions, and after that.
    for by in [300_000i64, -300_000, 0] {
        let mut data = [0i64; 26];
        // ADJ_OFFSET_SINGLESHOT, in microseconds.
        data[0] = 0x8001;
        data[1] = by;
        let result = call_with(159, &[data.as_mut_ptr() as usize]);
        checks.that("moving the clock slowly", result >= 0);
        checks.that(
            &format!("it agrees while it moves by {by}"),
            agrees(0) && agrees(1),
        );
    }

    // Who changes the pages gets a copy, and nobody else sees that.
    let refused = status_of(|| {
        // SAFETY: this ends the program.
        unsafe { (state as *mut u64).write_volatile(1) };
        0
    });
    checks.is("the state cannot be written", refused as isize & 0x7f, 11);
    let spoil = |page: usize| {
        status_of(|| {
            if sys::mprotect(page, PAGE, 3) != 0 {
                return 1;
            }
            // SAFETY: the program has this page, and does not need it any more.
            unsafe { (page as *mut u8).write_bytes(0, PAGE) };
            0
        })
    };
    checks.is("a program can change its copy", spoil(state) as isize, 0);
    checks.is("and that of the functions", spoil(library) as isize, 0);
    checks.that("others do not see that", agrees(0) && agrees(1));
    let without = status_of(|| {
        let is_changed = sys::mprotect(state, PAGE, 3) == 0;
        // SAFETY: as above. Without a factor, the functions ask the kernel.
        unsafe { (state as *mut u8).write_bytes(0, PAGE) };
        i32::from(!is_changed || !agrees(0) || !agrees(1))
    });
    checks.is("without a state, the kernel answers", without as isize, 0);
}

/// Sets the clock forward and back, with programs that wait for a time of day.
fn setting_the_clock(checks: &mut Checks) {
    const HOUR: i64 = 3600;
    let now = || {
        let mut time = sys::Timespec::default();
        let _ = sys::clock_gettime(0, &mut time);
        time
    };
    let later = |time: sys::Timespec, seconds: i64| sys::Timespec {
        tv_sec: time.tv_sec + seconds,
        ..time
    };
    let start = millis();
    let before = now();
    let in_an_hour = later(before, HOUR);
    // These wait for a time that comes early, and one that does not change.
    let sleeper = spawn(|| i32::from(sys::clock_nanosleep(0, 1, &in_an_hour) != 0));
    let timer = sys::timerfd_create(0, 0) as i32;
    let off = duration(0);
    let _ = sys::timerfd_settime(timer, 1, &[off, in_an_hour]);
    let other = sys::timerfd_create(0, 0o4000) as i32;
    let _ = sys::timerfd_settime(other, 0, &[off, duration(HOUR as u64 * 1000)]);
    let minding = sys::timerfd_create(0, 0o4000) as i32;
    let tomorrow = later(before, 24 * HOUR);
    let result = sys::timerfd_settime(minding, 3, &[off, tomorrow]);
    checks.is("a timer that minds changes", result, 0);
    checks.is("before them", sys::read(minding, &mut [0; 8]), -11);
    let _ = sleep(30);
    checks.is(
        "set the clock",
        sys::clock_settime(0, &later(before, HOUR + 5)),
        0,
    );
    let ahead = now().tv_sec - before.tv_sec - HOUR;
    let has_moved = (5..8).contains(&ahead);
    checks.that(&format!("it is later ({ahead} s)"), has_moved);
    if !has_moved {
        // They would wait for an hour.
        let _ = sys::kill(sleeper, 9);
        let _ = sys::timerfd_settime(timer, 0, &[off, duration(1)]);
    }
    checks.is("who waits for the time", wait(sleeper, 0).1 as isize, 0);
    checks.is("a timer for the time", sys::read(timer, &mut [0; 8]), 8);
    checks.is("a timer for a while", sys::read(other, &mut [0; 8]), -11);
    let mut poll = sys::PollFd {
        fd: minding,
        events: 1,
        revents: 0,
    };
    checks.is("one that minds is ready", sys::poll(&mut poll, 1, 0), 1);
    checks.is("and says why", sys::read(minding, &mut [0; 8]), -125);
    checks.is("only once", sys::read(minding, &mut [0; 8]), -11);
    let _ = sys::close(minding);
    checks.that("in no time", millis() - start < 2000);
    let _ = (sys::close(timer), sys::close(other));

    let passed = (millis() - start) as i64 / 1000;
    let back = sys::Timeval {
        tv_sec: before.tv_sec + passed,
        tv_usec: before.tv_nsec / 1000,
    };
    checks.is("settimeofday", sys::settimeofday(&back), 0);
    let error = now().tv_sec - before.tv_sec - passed;
    checks.that(
        &format!("the old time ({error} s)"),
        (0..3).contains(&error),
    );
    let wrong = sys::Timespec {
        tv_nsec: 1_000_000_000,
        ..before
    };
    checks.is("a wrong time", sys::clock_settime(0, &wrong), EINVAL);
    checks.is(
        "before 1970",
        sys::clock_settime(0, &later(off, -5)),
        EINVAL,
    );
    checks.is("the other clock", sys::clock_settime(1, &before), EINVAL);
    let user = spawn(|| {
        let _ = sys::setuid(1000);
        i32::from(sys::clock_settime(0, &before) != -1 || sys::settimeofday(&back) != -1)
    });
    checks.is("a user", wait(user, 0).1 as isize, 0);
    move_slowly(checks);
}

/// `adjtimex` and the time zone of the hardware.
fn move_slowly(checks: &mut Checks) {
    const ADJTIMEX: usize = 159;
    const SETTIMEOFDAY: usize = 164;
    const CLOCK_ADJTIME: usize = 305;
    const SLOWLY: u32 = 0x8001;
    /// The status with "nobody compares it", and what the call returns then.
    const NOT_COMPARED: i64 = 0x40;
    const ERROR: isize = 5;
    /// Where the values are, as numbers of eight bytes.
    const OFFSET: usize = 1;
    const LARGEST_ERROR: usize = 3;
    const STATUS: usize = 5;
    const SECONDS: usize = 9;
    let adjust = |modes: u32, values: &[(usize, i64)]| {
        let mut data = [0i64; 26];
        data[0] = i64::from(modes);
        for (index, value) in values {
            data[*index] = *value;
        }
        let result = call_with(ADJTIMEX, &[data.as_mut_ptr() as usize]);
        (result, data)
    };
    let now = || {
        let mut time = sys::Timespec::default();
        let _ = sys::clock_gettime(0, &mut time);
        time.tv_sec * 1000 + time.tv_nsec / 1_000_000
    };

    let (first, data) = adjust(0, &[]);
    let was_compared = first == 0;
    checks.that("adjtimex", (data[SECONDS] - now() / 1000).abs() <= 1);
    let (result, _) = adjust(0x10, &[(STATUS, NOT_COMPARED)]);
    checks.is("nobody compares it", result, ERROR);
    let (result, data) = adjust(0x14, &[(STATUS, 0), (LARGEST_ERROR, 1234)]);
    checks.is("somebody does", result, 0);
    checks.that("the error", data[LARGEST_ERROR] == 1234);
    let mut data = [0i64; 26];
    let result = call_with(CLOCK_ADJTIME, &[0, data.as_mut_ptr() as usize]);
    checks.that("clock_adjtime", result == 0 && data[LARGEST_ERROR] == 1234);
    checks.is(
        "another clock",
        call_with(CLOCK_ADJTIME, &[1, data.as_mut_ptr() as usize]),
        EINVAL,
    );

    // A tenth of a second takes 200.
    let _ = adjust(SLOWLY, &[(OFFSET, 100_000)]);
    let _ = sleep(100);
    let (_, data) = adjust(0xa001, &[]);
    let left = data[OFFSET];
    checks.that(
        &format!("moves slowly ({left} us left)"),
        (98_000..99_970).contains(&left),
    );
    let (_, data) = adjust(SLOWLY, &[]);
    checks.that("ends that", (98_000..=left).contains(&data[OFFSET]));
    let (_, data) = adjust(0, &[]);
    checks.that("nothing is left", data[OFFSET] == 0);

    let before = now();
    let _ = adjust(0x100, &[(SECONDS, 100)]);
    let far = now() - before;
    checks.that(
        &format!("adds a time ({far} ms)"),
        (100_000..101_000).contains(&far),
    );
    let _ = adjust(0x2100, &[(SECONDS, -101), (SECONDS + 1, 999_999_999)]);
    let far = now() - before;
    checks.that(
        &format!("takes it away ({far} ms)"),
        (-1..1000).contains(&far),
    );

    for (what, modes, values) in [
        ("the frequency", 2, &[][..]),
        (
            "too many microseconds",
            0x100,
            &[(SECONDS + 1, 1_000_000)][..],
        ),
        ("before 1970", 0x100, &[(SECONDS, i64::MIN / 2)][..]),
        ("too far", SLOWLY, &[(OFFSET, i64::MAX)][..]),
    ] {
        checks.is(what, adjust(modes, values).0, EINVAL);
    }
    let set_zone = |time: usize, west: i32| {
        let zone = [west, 0];
        call_with(SETTIMEOFDAY, &[time, zone.as_ptr() as usize])
    };
    let user = spawn(|| {
        let _ = sys::setuid(1000);
        let may = adjust(0, &[]).0 >= 0;
        let may_not = adjust(SLOWLY, &[]).0 == EPERM && set_zone(0, 0) == EPERM;
        i32::from(!may || !may_not)
    });
    checks.is("a user may only look", wait(user, 0).1 as isize, 0);
    checks.is("a zone that is nowhere", set_zone(0, 5000), EINVAL);

    // With a time, the zone only counts for the hardware.
    let before = now();
    let time = [before / 1000, before % 1000 * 1000];
    checks.is(
        "a zone with a time",
        set_zone(time.as_ptr() as usize, -60),
        0,
    );
    let far = now() - before;
    checks.that(
        &format!("the time is that ({far} ms)"),
        (0..1000).contains(&far),
    );
    let time = [now() / 1000, now() % 1000 * 1000];
    checks.is("without a zone", set_zone(time.as_ptr() as usize, 0), 0);
    if !was_compared {
        let _ = adjust(0x10, &[(STATUS, NOT_COMPARED)]);
    }
}

/// Files have no extended attributes, and data moves only through programs.
fn no_attributes(checks: &mut Checks, file: &[u8], link: &[u8]) {
    let address = |text: &[u8]| text.as_ptr() as usize;
    let name = address(b"user.name\0");
    let nothing = address(b"/tmp/sys_check/nothing\0");
    let descriptor = sys::open(file.as_ptr(), READ_WRITE, 0) as usize;
    // To set, get, and remove one: of a file, of a link itself, and of an open file.
    for number in [188, 191, 197] {
        for (number, target) in [(number, address(file)), (number + 1, address(link))] {
            let what = format!("attribute call {number}");
            checks.is(&what, call_with(number, &[target, name]), EOPNOTSUPP);
            checks.is(&what, call_with(number, &[nothing, name]), ENOENT);
        }
        let what = format!("attribute call {}", number + 2);
        checks.is(
            &what,
            call_with(number + 2, &[descriptor, name]),
            EOPNOTSUPP,
        );
        checks.is(&what, call_with(number + 2, &[9999, name]), EBADF);
    }
    checks.is("listxattr", call_with(194, &[address(file)]), 0);
    checks.is("listxattr of nothing", call_with(194, &[nothing]), ENOENT);
    checks.is("llistxattr", call_with(195, &[address(link)]), 0);
    checks.is("llistxattr of nothing", call_with(195, &[nothing]), ENOENT);
    checks.is("flistxattr", call_with(196, &[descriptor]), 0);
    checks.is("flistxattr of nothing", call_with(196, &[9999]), EBADF);
    for (number, arguments) in [
        (275, [descriptor, 0, descriptor, 0, 1]),
        (276, [descriptor, descriptor, 1, 0, 0]),
    ] {
        let what = format!("call {number} for data without programs");
        checks.is(&what, call_with(number, &arguments), EINVAL);
    }
    let _ = sys::close(descriptor as i32);
}

/// A signal for when the parent ends.
fn parent_death(checks: &mut Checks) {
    const TERM: usize = 15;
    let asked = || {
        let mut signal = -1i32;
        let result = call_with(157, &[2, &raw mut signal as usize]);
        // SAFETY: the kernel has written to it.
        (result, unsafe { (&raw const signal).read_volatile() })
    };
    checks.that("none at first", asked() == (0, 0));
    checks.is("no such signal", call_with(157, &[1, 200]), EINVAL);
    checks.is("something else", call_with(157, &[9999, 0]), EINVAL);
    checks.is("a bad place", call_with(157, &[2, 1]), EFAULT);
    let ends = checks::pipe();
    let parent = spawn(|| {
        let _ = spawn(|| {
            let is_set = call_with(157, &[1, TERM]) == 0 && asked() == (0, TERM as i32);
            // A child does not have it.
            let is_new = status_of(|| i32::from(asked() != (0, 0))) == 0;
            let _ = sys::write(ends[1], if is_set && is_new { b"y" } else { b"n" });
            sleep(20_000);
            let _ = sys::write(ends[1], b"alive");
            0
        });
        let mut answer = [0];
        let _ = sys::read(ends[0], &mut answer);
        i32::from(answer != *b"y")
    });
    let _ = sys::close(ends[1]);
    checks.is("set, and not inherited", wait(parent, 0).1 as isize, 0);
    let start = millis();
    checks.is("the child ends too", sys::read(ends[0], &mut [0; 9]), 0);
    checks.that("at once", millis() - start < 5000);
    let _ = sys::close(ends[0]);
}

/// What a program may do besides what its user may, and the name spaces that nobody gets.
fn rights(checks: &mut Checks) {
    const NEWEST: u32 = 0x2008_0522;
    let get = |version: u32, pid: i32| {
        let header = [version, pid as u32];
        let mut sets = [7u32; 6];
        let addr = sets.as_mut_ptr() as usize;
        let result = call_with(125, &[header.as_ptr() as usize, addr]);
        // SAFETY: the kernel has written to it.
        (result, unsafe { (&raw const sets).read_volatile() })
    };
    let set = |sets: &[u32; 6]| {
        let header = [NEWEST, 0];
        let args = [header.as_ptr() as usize, sets.as_ptr() as usize];
        call_with(126, &args)
    };
    let all = [u32::MAX, u32::MAX, 0, 0x1ff, 0x1ff, 0];
    checks.that("the rights of root", get(NEWEST, 0) == (0, all));
    checks.that("those of the first process", get(NEWEST, 1) == (0, all));
    let old = [u32::MAX, u32::MAX, 0, 7, 7, 7];
    checks.that("the first version", get(0x1998_0330, 0) == (0, old));
    checks.is("rights of nobody", get(NEWEST, 0x7fff_fff0).0, ESRCH);
    checks.is("rights of a negative one", get(NEWEST, -1).0, EINVAL);
    checks.is("an unknown version", get(1, 0).0, EINVAL);
    let mut asks = [0u32; 2];
    let result = call_with(125, &[asks.as_mut_ptr() as usize, 0]);
    // SAFETY: the kernel has written to it.
    let answer = unsafe { (&raw const asks).read_volatile() };
    checks.that("the newest version", result == 0 && answer[0] == NEWEST);
    checks.is("rights from nowhere", call_with(125, &[1, 0]), EFAULT);
    checks.is("set the same rights", set(&all), 0);
    checks.is("take some away", set(&[1, 1, 0, 0, 0, 0]), EPERM);
    checks.is("a right in the list", call_with(157, &[23, 40]), 1);
    checks.is("none that exists", call_with(157, &[23, 41]), EINVAL);

    let is_set = || call_with(157, &[39, 0]);
    checks.is("new rights are possible", is_set(), 0);
    checks.is("only on", call_with(157, &[38, 0]), EINVAL);
    checks.is("nothing else", call_with(157, &[38, 1, 1]), EINVAL);
    checks.is("no new rights", call_with(157, &[38, 1]), 0);
    checks.is("they are off", is_set(), 1);
    let child = status_of(|| i32::from(is_set() != 1));
    checks.is("a child has none either", child as isize, 0);

    checks.is("nothing to take apart", call_with(272, &[0]), 0);
    checks.is("files of one's own", call_with(272, &[0x400]), EINVAL);
    for flag in [17, 25, 26, 27, 28, 29, 30].map(|bit| 1usize << bit) {
        checks.is("a name space", call_with(272, &[flag]), EPERM);
        checks.is("a child in one", call_with(56, &[flag | 17]), EPERM);
    }
    checks.is("become a user", sys::setuid(1000), 0);
    checks.that("a user has no rights", get(NEWEST, 0) == (0, [0; 6]));
    checks.is("and gets none", set(&all), EPERM);
    checks.is("what is true", set(&[0; 6]), 0);
}

/// Threads that make sure of what the others see.
fn barriers(checks: &mut Checks) {
    const NOW: usize = 1 << 3;
    let offered = call_with(324, &[0, 0]);
    checks.that("barriers", offered > 0 && offered as usize & NOW != 0);
    checks.is("ask for them", call_with(324, &[1 << 4, 0]), 0);
    checks.is("use one", call_with(324, &[NOW, 0]), 0);
    checks.is("an unknown one", call_with(324, &[1 << 30, 0]), EINVAL);
    checks.is("a flag for one", call_with(324, &[NOW, 1]), EINVAL);
}

/// Hints, and the question which pages are there.
fn pages(checks: &mut Checks) {
    const PAGE: usize = 4096;
    let place = call_with(9, &[0, 4 * PAGE, 3, 0x22, usize::MAX, 0]) as usize;
    // SAFETY: this is new memory.
    unsafe { ((place + 2 * PAGE) as *mut u8).write_volatile(1) };
    let mut there = [9u8; 5];
    let ask = |addr: usize, len: usize, output: usize| call_with(27, &[addr, len, output]);
    let output = there.as_mut_ptr() as usize;
    checks.is("which pages are there", ask(place, 4 * PAGE - 5, output), 0);
    // SAFETY: the kernel has written to it.
    let there = unsafe { (&raw const there).read_volatile() };
    checks.that("the one in use", there == [0, 0, 1, 0, 9]);
    checks.is("from the middle", ask(place + 1, PAGE, output), EINVAL);
    checks.is("a bad place", ask(place, PAGE, 1), EFAULT);
    let _ = call_with(11, &[place + PAGE, PAGE]);
    checks.is("a hole", ask(place, 4 * PAGE, output), -12);
    let _ = call_with(11, &[place, 4 * PAGE]);

    let file = open("/bin/sys_check", 0) as usize;
    checks.is("read ahead", call_with(187, &[file, 0, 4096]), 0);
    let _ = sys::close(file as i32);
    checks.is("from nothing", call_with(187, &[file, 0, 4096]), EBADF);
}

fn set_limit(what: usize, now: u64, highest: u64) -> isize {
    let limit = [now, highest];
    call_with(160, &[what, limit.as_ptr() as usize])
}

fn limits(checks: &mut Checks) {
    let parts: [(&str, fn(&mut Checks)); 8] = [
        ("the rules for limits", limit_rules),
        ("limits of others", limits_of_others),
        ("limit for files", limit_for_files),
        ("limits for memory", limits_for_memory),
        ("limit for the stack", limit_for_the_stack),
        ("limit for threads", limit_for_threads),
        ("limit for the size of files", limit_for_file_size),
        ("limits for priorities", limits_for_priorities),
    ];
    for (name, part) in parts {
        in_child(checks, name, part);
    }
    in_child(checks, "a signal when the parent ends", parent_death);
    in_child(checks, "rights", rights);
    barriers(checks);
    pages(checks);
    limit_for_cpu_time(checks);
    huge_times(checks);
}

/// For checks that change what the process may do.
fn in_child(checks: &mut Checks, name: &str, part: fn(&mut Checks)) {
    let status = status_of(|| {
        let mut checks = Checks::new("sys_check", false);
        part(&mut checks);
        checks.finish_part()
    });
    checks.is(name, status as isize, 0);
}

/// Who a process is, in all the ways to ask and to change it.
fn identities(checks: &mut Checks) {
    let ask = |number: usize| call_with(number, &[]);
    let ask_three = |number: usize| {
        let mut ids = [0u32; 3];
        let place = ids.as_mut_ptr() as usize;
        let _ = call_with(number, &[place, place + 4, place + 8]);
        ids
    };
    let (getuid, getgid, geteuid, getegid) = (102, 104, 107, 108);
    let (getresuid, getresgid) = (118, 120);
    let same = usize::MAX;

    let groups = [5u32, 6, 7];
    checks.is(
        "setgroups",
        call_with(116, &[3, groups.as_ptr() as usize]),
        0,
    );
    let mut found = [0u32; 8];
    let place = found.as_mut_ptr() as usize;
    checks.is("how many groups", call_with(115, &[0, 0]), 3);
    checks.is("getgroups", call_with(115, &[8, place]), 3);
    checks.that("the groups", found[..4] == [5, 6, 7, 0]);
    checks.is("too little room", call_with(115, &[2, place]), EINVAL);

    checks.is("setresgid", call_with(119, &[10, 20, 30]), 0);
    checks.that("the groups of it", ask_three(getresgid) == [10, 20, 30]);
    checks.is("getgid", ask(getgid), 10);
    checks.is("getegid", ask(getegid), 20);
    checks.is("only one of them", call_with(119, &[same, 25, same]), 0);
    checks.that("the others stay", ask_three(getresgid) == [10, 25, 30]);
    checks.is("setregid", call_with(114, &[11, 12]), 0);
    checks.that("also the saved one", ask_three(getresgid) == [11, 12, 12]);
    checks.is("setgid", sys::setgid(40), 0);
    checks.that("all three", ask_three(getresgid) == [40; 3]);

    checks.is("setreuid", call_with(113, &[same, 0]), 0);
    checks.is("setresuid", call_with(117, &[50, 60, 70]), 0);
    checks.that("the users", ask_three(getresuid) == [50, 60, 70]);
    checks.is("getuid", ask(getuid), 50);
    checks.is("geteuid", ask(geteuid), 60);
    checks.is("a foreign user", call_with(117, &[same, 80, same]), EPERM);
    checks.is("a foreign group", call_with(119, &[same, 80, same]), EPERM);
    checks.is("no groups any more", call_with(116, &[0, 0]), EPERM);
    checks.is("change places", call_with(113, &[60, 50]), 0);
    checks.that("the last ones", ask_three(getresuid)[..2] == [60, 50]);
}

/// Calls with a name that starts at an open directory.
fn names_in_directories(checks: &mut Checks) {
    const REMOVE_DIRECTORY: usize = 0x200;
    let _ = sys::mkdir(cstr(format!("{PLACE}/at").as_bytes()).as_ptr(), 0o755);
    let directory = open(&format!("{PLACE}/at"), 0) as usize;
    let _ = sys::chdir(c"/".as_ptr().cast());
    let name = |text: &'static core::ffi::CStr| text.as_ptr() as usize;
    let (one, two, three) = (name(c"one"), name(c"two"), name(c"three"));

    let file = call_with(257, &[directory, one, 0o102, 0o640]);
    checks.that("openat", file > 2);
    let _ = sys::write(file as i32, b"hello");
    checks.that(
        "in that directory",
        read_file(&format!("{PLACE}/at/one")) == b"hello",
    );
    checks.is(
        "linkat",
        call_with(265, &[directory, one, directory, two, 0]),
        0,
    );
    let mut stat = [0u8; 256];
    let output = stat.as_mut_ptr() as usize;
    let number = |stat: &[u8; 256], at: usize| {
        u32::from_le_bytes([stat[at], stat[at + 1], stat[at + 2], stat[at + 3]])
    };
    checks.is("fchownat", call_with(260, &[directory, one, 7, 8, 0]), 0);
    checks.is(
        "statx",
        call_with(332, &[directory, two, 0, 0x7ff, output]),
        0,
    );
    let found = [16, 20, 24, 40].map(|at| number(&stat, at));
    checks.that("names, owner, group, and size", found == [2, 7, 8, 5]);
    checks.is("fchown", call_with(93, &[file as usize, 9, 10]), 0);
    checks.is(
        "newfstatat",
        call_with(262, &[directory, one, output, 0]),
        0,
    );
    let found = [16, 28, 32, 48].map(|at| number(&stat, at));
    checks.that("the same with other owners", found == [2, 9, 10, 5]);
    checks.is("fchmodat", call_with(268, &[directory, one, 0o600]), 0);
    let _ = call_with(262, &[directory, one, output, 0]);
    checks.is("the new mode", number(&stat, 24) as isize, 0o100600);

    let link = call_with(266, &[two, directory, three]);
    checks.is("symlinkat", link, 0);
    const NO_FOLLOW: usize = 0x100;
    let changed = call_with(452, &[directory, one, 0o640, NO_FOLLOW]);
    checks.is("fchmodat2", changed, 0);
    let _ = call_with(262, &[directory, one, output, 0]);
    checks.is("its mode", number(&stat, 24) as isize, 0o100640);
    let on_link = call_with(452, &[directory, three, 0o600, NO_FOLLOW]);
    checks.is("not on a link", on_link, -95);
    let wrong = call_with(452, &[directory, one, 0o600, 1]);
    checks.is("a flag that is unknown", wrong, EINVAL);
    let mut text = [0u8; 16];
    let place = text.as_mut_ptr() as usize;
    let len = call_with(267, &[directory, three, place, 16]);
    checks.that("readlinkat", len == 3 && text.starts_with(b"two\0"));
    let access = |what| call_with(269, &[directory, what, 4]);
    checks.is("faccessat", access(three), 0);
    let access2 = |what, flags| call_with(439, &[directory, what, 4, flags]);
    checks.is("faccessat2", access2(three, 0x100), 0);
    checks.is("faccessat2 with other flags", access2(three, 1), EINVAL);
    checks.is(
        "renameat",
        call_with(264, &[directory, two, directory, name(c"four")]),
        0,
    );
    checks.is("the link leads nowhere", access(three), ENOENT);
    checks.is("the link itself", access2(three, 0x100), 0);
    let rename = |flags| call_with(316, &[directory, name(c"four"), directory, one, flags]);
    checks.is("do not replace", rename(1), -17);
    let new = call_with(316, &[directory, name(c"four"), directory, two, 1]);
    checks.is("renameat2", new, 0);
    checks.is("the link is right again", access(three), 0);
    let unlink = |what, flags| call_with(263, &[directory, what, flags]);
    checks.is("unlinkat", unlink(two, 0), 0);
    checks.is("is gone", unlink(two, 0), ENOENT);

    const PIPE: usize = 0o010644;
    checks.is("mknodat", call_with(259, &[directory, two, PIPE, 0]), 0);
    let _ = call_with(262, &[directory, two, output, 0]);
    checks.is("a pipe", (number(&stat, 24) >> 12) as isize, 1);
    checks.is(
        "mkdirat",
        call_with(258, &[directory, name(c"five"), 0o700]),
        0,
    );
    checks.is("a directory", unlink(name(c"five"), 0), -21);
    checks.is(
        "the option for it",
        unlink(name(c"five"), REMOVE_DIRECTORY),
        0,
    );
    checks.is(
        "no directory",
        call_with(257, &[file as usize, one, 0]),
        ENOTDIR,
    );
    checks.that(
        "a complete path",
        call_with(257, &[directory, name(c"/etc/passwd"), 0]) > 0,
    );
}

/// What is left: signals that wait, counters, copies of descriptors, and hints.
fn other_calls(checks: &mut Checks) {
    const SIGUSR1: usize = 10;
    const BIT: u64 = 1 << (SIGUSR1 - 1);
    let _ = sys::rt_sigprocmask(0, &BIT, ptr::null_mut(), 8);
    let mut pending = 0u64;
    let place = &raw mut pending as usize;
    let tid = call_with(186, &[]);
    checks.is("tkill", call_with(200, &[tid as usize, SIGUSR1]), 0);
    checks.is("rt_sigpending", call_with(127, &[place, 8]), 0);
    // SAFETY: the kernel has written to it.
    let pending = unsafe { (&raw const pending).read_volatile() };
    checks.is("a signal that waits", pending as isize, BIT as isize);
    checks.is("no such thread", call_with(200, &[4_000_000, SIGUSR1]), -3);
    checks.is("set_tid_address", call_with(218, &[0]), tid);

    let counter = call_with(284, &[5]);
    let mut value = [0u8; 8];
    checks.is("eventfd", sys::read(counter as i32, &mut value), 8);
    checks.is("its number", u64::from_le_bytes(value) as isize, 5);
    let _ = sys::write(counter as i32, &7u64.to_le_bytes());
    let epoll = call_with(213, &[1]);
    let mut event = [0x1u32, 77, 0];
    let place = event.as_mut_ptr() as usize;
    let added = call_with(233, &[epoll as usize, 1, counter as usize, place]);
    checks.is("epoll_create", added, 0);
    let mut events = [0u32; 6];
    let place = events.as_mut_ptr() as usize;
    let found = call_with(281, &[epoll as usize, place, 2, 1000, 0, 8]);
    checks.is("epoll_pwait", found, 1);
    checks.that("the event", events[..2] == [1, 77]);

    let notices = call_with(253, &[]);
    let directory = c"/tmp".as_ptr() as usize;
    let watch = call_with(254, &[notices as usize, directory, 0x100]);
    checks.is("inotify_init", watch, 1);
    let signals = 1u64 << (SIGUSR1 - 1);
    let place = &raw const signals as usize;
    let signals = call_with(282, &[usize::MAX, place, 8]);
    let changed = call_with(289, &[signals as usize, place, 8, 0]);
    checks.that("signalfd", signals > 2 && changed == signals);
    let _ = sys::close(notices as i32);
    let _ = sys::close(signals as i32);

    let copy = call_with(292, &[counter as usize, 60, 0o2000000]);
    checks.is("dup3", copy, 60);
    checks.is("closed for new programs", sys::fcntl(60, 1, 0), 1);
    checks.is("the same number", call_with(292, &[60, 60, 0]), EINVAL);
    let own = sys::getpid() as usize;
    let compare = |pid: usize, kind: usize, first: usize, second: usize| {
        call_with(312, &[pid, own, kind, first, second])
    };
    let counter_number = counter as usize;
    checks.is("the same open file", compare(own, 0, counter_number, 60), 0);
    checks.is("another one", compare(own, 0, counter_number, 0), 3);
    checks.is("nothing open", compare(own, 0, counter_number, 500), EBADF);
    checks.is("nobody", compare(999_999, 0, 0, 0), ESRCH);
    checks.is("other things", compare(own, 1, 0, 0), EOPNOTSUPP);
    checks.is("unknown things", compare(own, 8, 0, 0), EINVAL);
    let _ = sys::read(60, &mut value);
    checks.is("the same counter", u64::from_le_bytes(value) as isize, 7);

    let file = open("/bin/sys_check", 0) as usize;
    checks.is("fadvise64", call_with(221, &[file, 0, 0, 3]), 0);
    checks.is("no such advice", call_with(221, &[file, 0, 0, 99]), EINVAL);
    let list = [0u64; 3];
    let list = list.as_ptr() as usize;
    checks.is("set_robust_list", call_with(273, &[list, 24]), 0);
    checks.is("another size", call_with(273, &[list, 23]), EINVAL);
    let mut head = [0u64; 2];
    let place = head.as_mut_ptr() as usize;
    let _ = call_with(274, &[0, place, place + 8]);
    checks.is("get_robust_list", head[1] as isize, 24);

    let [first, last] = [147, 146].map(|number| [0, 1].map(|policy| call_with(number, &[policy])));
    checks.that("the lowest priorities", first == [0, 1]);
    checks.that("the highest priorities", last == [0, 99]);
    let mut time = [0u64; 2];
    let place = time.as_mut_ptr() as usize;
    let _ = call_with(148, &[0, place]);
    checks.that("the time of a turn", time[0] == 0 && time[1] > 100_000);
    let mut priority = 3i32;
    let place = &raw mut priority as usize;
    checks.is(
        "a priority without real time",
        call_with(142, &[0, place]),
        EINVAL,
    );
    let _ = call_with(144, &[0, 1, place]);
    checks.is("sched_getscheduler", call_with(145, &[0]), 1);
    priority = 4;
    let place = &raw mut priority as usize;
    checks.is("sched_setparam", call_with(142, &[0, place]), 0);
    priority = 0;
    let place = &raw mut priority as usize;
    let _ = call_with(143, &[0, place]);
    // SAFETY: the kernel has written to it.
    let priority = unsafe { (&raw const priority).read_volatile() };
    checks.is("sched_getparam", priority as isize, 4);

    let start = millis();
    let time = checks::duration(30);
    let _ = call_with(230, &[1, 0, &raw const time as usize, 0]);
    checks.takes("clock_nanosleep", millis() - start, 30);
    let child = spawn(|| 9);
    let mut info = [0u32; 32];
    let place = info.as_mut_ptr() as usize;
    checks.is(
        "waitid",
        call_with(247, &[1, child as usize, place, 4, 0]),
        0,
    );
    let found = [info[0], info[2], info[4], info[6]];
    checks.that("its end", found == [17, 1, child as u32, 9]);
}

fn limit_rules(checks: &mut Checks) {
    for what in 0..16 {
        let old = limit(what);
        checks.that(&format!("limit {what}"), old[0] <= old[1]);
        checks.is("as it is", set_limit(what, old[0], old[1]), 0);
        let expected = if what == REAL_TIME { EINVAL } else { 0 };
        checks.is("lower", set_limit(what, 3, 1024), expected);
        let expected = if what == REAL_TIME { old } else { [3, 1024] };
        checks.that("the new one", limit(what) == expected);
        checks.is("root may raise it", set_limit(what, old[0], old[1]), 0);
    }
    let place = [0u64; 2].as_mut_ptr() as usize;
    for what in [16, 99, usize::MAX] {
        checks.is("no such limit", call_with(97, &[what, place]), EINVAL);
    }
    let _ = sys::setuid(NOBODY);
    checks.is("a new limit", set_limit(FILE_SIZE, 50, 100), 0);
    checks.is(
        "more than the highest",
        set_limit(FILE_SIZE, 101, 100),
        EINVAL,
    );
    checks.is("raise it again", set_limit(FILE_SIZE, 100, 100), 0);
    checks.is("raise the highest", set_limit(FILE_SIZE, 50, 101), EPERM);
    checks.is("give up the right", set_limit(FILE_SIZE, 20, 20), 0);
    checks.is("which is final", set_limit(FILE_SIZE, 21, 21), EPERM);
    checks.that("nothing changed", limit(FILE_SIZE) == [20, 20]);
    let is_inherited = status_of(|| i32::from(limit(FILE_SIZE) != [20, 20]));
    checks.is("children inherit it", is_inherited as isize, 0);
}

fn limits_of_others(checks: &mut Checks) {
    let change = |pid: isize, new: Option<[u64; 2]>| {
        let mut old = [0u64; 2];
        let new = new.as_ref().map_or(0, |new| new.as_ptr() as usize);
        let place = old.as_mut_ptr() as usize;
        (call_with(302, &[pid as usize, FILE_SIZE, new, place]), old)
    };
    let child = |uid: u32| {
        spawn(move || {
            let _ = sys::setgid(uid);
            let _ = sys::setuid(uid);
            sleep(20_000);
            0
        })
    };
    let (root, own) = (child(0), child(NOBODY));
    sleep(50);
    let all = [UNLIMITED; 2];
    checks.that("the old one", change(own, Some([50, 100])) == (0, all));
    checks.that("the new one", change(own, None) == (0, [50, 100]));
    checks.that("not of this one", limit(FILE_SIZE) == all);
    checks.is("no process", change(4_000_000, None).0, ESRCH);
    checks.is("a wrong number", change(-5, None).0, ESRCH);
    let _ = sys::setgid(NOBODY);
    let status = status_of(|| {
        let _ = sys::setuid(NOBODY);
        let is_right = change(root, None).0 == EPERM
            && change(root, Some([1, 1])).0 == EPERM
            && change(own, Some([60, 100])) == (0, [50, 100])
            && change(own, Some([60, 101])).0 == EPERM;
        i32::from(!is_right)
    });
    checks.is("as another user", status as isize, 0);
    for pid in [root, own] {
        let _ = sys::kill(pid, 9);
        let _ = wait(pid, 0);
    }
}

fn limit_for_files(checks: &mut Checks) {
    const EMFILE: isize = -24;
    let [now, highest] = limit(FILES);
    checks.that("the usual limit", now >= 256);
    checks.is("too many", set_limit(FILES, 1, 1 << 30), EPERM);
    // What earlier checks have left open.
    for file in 3..500 {
        let _ = sys::close(file);
    }
    checks.is("lower it", set_limit(FILES, 20, highest), 0);
    while sys::dup(0) >= 0 {}
    checks.is("no more files", sys::dup(0), EMFILE);
    checks.is("raise it again", set_limit(FILES, 21, highest), 0);
    checks.is("one more", sys::dup(0), 20);
}

fn limits_for_memory(checks: &mut Checks) {
    const ENOMEM: isize = -12;
    const MIB: usize = 1 << 20;
    const RW: i32 = 3;
    let map = |mib: usize, protection: i32| sys::mmap(0, mib * MIB, protection, 0x22, -1, 0);
    let heap = sys::brk(0) as usize;
    let grow = |mib: usize| sys::brk(heap + mib * MIB) as usize == heap + mib * MIB;

    let _ = set_limit(DATA, 32 * MIB as u64, UNLIMITED);
    checks.is("too much data", map(40, RW), ENOMEM);
    checks.that("too large a heap", !grow(40));
    let constant = map(40, 1);
    checks.that("what cannot change is no data", constant > 0);
    let result = sys::mprotect(constant as usize, 40 * MIB, RW);
    checks.is("until it can", result, ENOMEM);
    checks.that("enough data", map(20, RW) > 0);
    checks.is("but only once", map(20, RW), ENOMEM);
    let _ = set_limit(DATA, UNLIMITED, UNLIMITED);

    let _ = set_limit(ADDRESS_SPACE, 128 * MIB as u64, UNLIMITED);
    checks.is("too much memory", map(100, 0), ENOMEM);
    checks.that("a small part", map(10, 0) > 0);
    checks.that("a small heap", grow(5));
    checks.that("too large a heap", !grow(100));
    let status = status_of(|| i32::from(map(100, 0) != ENOMEM));
    checks.is("a child", status as isize, 0);
    let status = status_of(|| run("/bin/true", &["true"]) as i32);
    checks.is("a small program", status as isize, 0);
    let _ = set_limit(ADDRESS_SPACE, 4096, UNLIMITED);
    let result = result_of("/bin/true", &["true"]);
    checks.is("too small for a program", result, ENOMEM);
    let _ = set_limit(ADDRESS_SPACE, UNLIMITED, UNLIMITED);
    checks.that("without a limit", map(100, RW) > 0);
}

/// Uses so much of the stack, for `limit_for_the_stack`.
fn use_stack(mib: u64) -> i32 {
    #[inline(never)]
    fn go_down(depth: u64) -> u64 {
        let data = core::hint::black_box([depth as u8; 65536]);
        match depth {
            0 => u64::from(data[7]),
            _ => go_down(depth - 1) + u64::from(data[9]),
        }
    }
    core::hint::black_box(go_down(mib * 16));
    0
}

fn limit_for_the_stack(checks: &mut Checks) {
    const SIGSEGV: isize = 11;
    let uses = |mib: &str| result_of("/bin/sys_check", &["sys_check", "stack", mib]);
    checks.is("the usual stack", uses("14"), 0);
    checks.is("is not larger", uses("17"), SIGSEGV);
    let _ = set_limit(STACK, 64 << 20, UNLIMITED);
    checks.is("a large stack", uses("60"), 0);
    checks.is("has an end", uses("65"), SIGSEGV);
    let _ = set_limit(STACK, 1 << 20, UNLIMITED);
    checks.is("a small stack", uses("2"), SIGSEGV);
    let long = "x".repeat(300 << 10);
    let result = result_of("/bin/true", &["true", &long]);
    checks.is("has less room for arguments", result, E2BIG);
    let _ = set_limit(STACK, 0, UNLIMITED);
    let result = result_of("/bin/true", &["true"]);
    checks.is("the smallest one is enough", result, 0);
    let _ = set_limit(STACK, UNLIMITED, UNLIMITED);
    checks.is("without a limit", uses("100"), 0);
}

fn limit_for_threads(checks: &mut Checks) {
    const EAGAIN: isize = -11;
    let [now, highest] = limit(THREADS);
    checks.that("the usual limit", now > 100 && highest < 1 << 20);
    let _ = set_limit(THREADS, 5, highest);
    let children = |count: usize| -> Vec<isize> {
        let sleeper = || {
            sleep(20_000);
            0
        };
        (0..count).map(|_| spawn(sleeper)).collect()
    };
    let end = |pids: &[isize]| {
        for pid in pids.iter().filter(|pid| **pid > 0) {
            let _ = sys::kill(*pid, 9);
            let _ = wait(*pid, 0);
        }
    };
    let found = children(8);
    checks.that("not for root", found.iter().all(|pid| *pid > 0));
    end(&found);
    let _ = sys::setuid(NOBODY);
    let found = children(6);
    let is_right = found[..4].iter().all(|pid| *pid > 0) && found[4..] == [EAGAIN; 2];
    checks.that("processes", is_right);
    // It never starts, so it does not matter that it has no stack.
    let code = limit_for_threads as fn(&mut Checks) as usize;
    let result = call_with(sys::NR_RISTUX_THREAD_CREATE, &[code, 0, 0, 0, 0]);
    checks.is("a thread", result, EAGAIN);
    end(&found[..1]);
    let next = children(2);
    checks.that("one after another", next[0] > 0 && next[1] == EAGAIN);
    end(&next);
    end(&found[1..]);
}

fn limit_for_file_size(checks: &mut Checks) {
    const EFBIG: isize = -27;
    const SIGXFSZ: usize = 25;
    let path = format!("{PLACE}/limited");
    let data = vec![7; 20_000];
    let file = open(&path, READ_WRITE | CREATE | TRUNCATE);
    let _ = sys::write(file, &data);
    let _ = set_limit(FILE_SIZE, 10_000, UNLIMITED);
    let status = status_of(|| sys::write(file, &data) as i32);
    checks.is("the signal", status as isize, SIGXFSZ as isize);
    let _ = sys::rt_sigaction(SIGXFSZ, 1);
    checks.is("after the limit", sys::write(file, &data), EFBIG);
    checks.is("nothing", sys::write(file, &[]), 0);
    checks.is("smaller, but over it", sys::ftruncate(file, 15_000), 0);
    checks.is("larger", sys::ftruncate(file, 15_001), EFBIG);
    checks.is("reserve", sys::fallocate(file, 0, 0, 30_000), EFBIG);
    checks.is("empty", sys::ftruncate(file, 0), 0);
    let _ = sys::lseek(file, 0, 0);
    checks.is("up to the limit", sys::write(file, &data), 10_000);
    checks.is("not further", sys::write(file, &data), EFBIG);
    let _ = sys::lseek(file, 0, 0);
    checks.is("again", sys::write(file, &data), 10_000);
    let _ = sys::close(file);
    checks.that("all of it", read_file(&path) == data[..10_000]);
    let null = open("/dev/null", READ_WRITE);
    checks.is("a device", sys::write(null, &data), 20_000);
    let _ = sys::close(null);
}

fn limits_for_priorities(checks: &mut Checks) {
    const FIFO: usize = 1;
    let _ = set_limit(NICE, 25, 25);
    let _ = set_limit(PRIORITY, 10, 10);
    let _ = sys::setuid(NOBODY);
    checks.is("nicer", sys::setpriority(0, 0, 10), 0);
    checks.is("too much", sys::setpriority(0, 0, -6), EACCES);
    checks.is("as allowed", sys::setpriority(0, 0, -5), 0);
    let real_time = |priority: i32| {
        let place = &raw const priority as usize;
        call_with(144, &[0, FIFO, place])
    };
    checks.is("too high", real_time(11), EPERM);
    checks.is("real time", real_time(10), 0);
    let _ = set_limit(PRIORITY, 0, 0);
    checks.is("lower", real_time(5), 0);
    checks.is("not back again", real_time(6), EPERM);
}

/// Times so far away that adding them to the current one is too much for a number.
fn huge_times(checks: &mut Checks) {
    // Whether the kernel gets some rest. This process itself runs while it asks.
    let is_quiet = || {
        (0..40).any(|_| {
            sleep(25);
            let text = String::from_utf8_lossy(&read_file("/proc/loadavg")).into_owned();
            text.split(' ')
                .nth(3)
                .is_some_and(|tasks| tasks.starts_with("1/"))
        })
    };
    checks.that("nothing to do", is_quiet());
    for seconds in [18_446_744_073, u64::MAX - 1] {
        let pid = spawn(move || {
            let _ = set_limit(CPU_TIME, seconds, seconds);
            sleep(60_000);
            0
        });
        sleep(50);
        checks.that("a huge limit costs nothing", is_quiet());
        let _ = sys::kill(pid, 9);
        checks.is("it goes on until then", wait(pid, 0).1 as isize, 9);
    }
    // SIGALRM would end it. It gets the first one, and no other one.
    let pid = spawn(|| {
        let _ = sys::rt_sigaction(14, 1);
        let times = [i64::MAX as u64, 0, 0, 1000];
        let _ = call_with(38, &[0, times.as_ptr() as usize, 0]);
        sleep(100);
        let _ = sys::rt_sigaction(14, 0);
        sleep(60_000);
        0
    });
    sleep(200);
    checks.that("a huge interval costs nothing", is_quiet());
    let _ = sys::kill(pid, 9);
    checks.is("only the first alarm came", wait(pid, 0).1 as isize, 9);
}

fn limit_for_cpu_time(checks: &mut Checks) {
    const SIGKILL: i32 = 9;
    const SIGXCPU: i32 = 24;
    let start = millis();
    let busy = |now: u64, highest: u64, is_ignored: bool| {
        spawn(move || {
            if is_ignored {
                let _ = sys::rt_sigaction(SIGXCPU as usize, 1);
            }
            let _ = set_limit(CPU_TIME, now, highest);
            // The child has a time of its own.
            let _ = status_of(|| 0);
            loop {
                core::hint::spin_loop();
            }
        })
    };
    let all = [
        ("time on the CPU", busy(1, 9, false), SIGXCPU, 1),
        ("the end of it", busy(1, 2, true), SIGKILL, 2),
        ("only the end", busy(1, 1, false), SIGKILL, 1),
    ];
    let asleep = spawn(|| {
        let _ = set_limit(CPU_TIME, 1, 1);
        sleep(1500);
        0
    });
    for (name, pid, signal, seconds) in all {
        checks.is(name, wait(pid, 0).1 as isize, signal as isize);
        let passed = millis() - start;
        // They may have to share one CPU.
        let is_right = (seconds * 1000 - 20..seconds * 1000 + 6000).contains(&passed);
        checks.that(&format!("not after {passed} ms"), is_right);
    }
    checks.is("sleeping is free", wait(asleep, 0).1 as isize, 0);
}

fn devices(checks: &mut Checks) {
    let read = |path: &str| {
        let fd = open(path, READ_WRITE);
        let mut data = [1; 64];
        let len = sys::read(fd, &mut data);
        let written = sys::write(fd, &[0; 10]);
        let _ = sys::close(fd);
        (len, data, written)
    };
    let (len, _, written) = read("/dev/null");
    checks.that("/dev/null", len == 0 && written == 10);
    let (len, data, written) = read("/dev/zero");
    checks.that("/dev/zero", len == 64 && data == [0; 64] && written == 10);
    let (len, data, written) = read("/dev/full");
    checks.that(
        "/dev/full",
        len == 64 && data == [0; 64] && written == ENOSPC,
    );
    let zeros = sys::open(c"/dev/zero".as_ptr().cast(), 0, 0) as i32;
    let mut much = vec![1u8; 1 << 20];
    let count = sys::read(zeros, &mut much);
    checks.is("read a lot at once", count, 1 << 20);
    checks.that("all of it", much.iter().all(|byte| *byte == 0));
    let _ = sys::close(zeros);
    for path in ["/dev/random", "/dev/urandom"] {
        let (first, second) = (read(path), read(path));
        let is_right = first.0 == 64 && second.0 == 64 && first.1 != second.1;
        checks.that(path, is_right && first.1 != [1; 64] && first.1 != [0; 64]);
    }
    let mut numbers = [[0u8; 256]; 2];
    for part in &mut numbers {
        let _ = sys::getrandom(part, 0);
    }
    checks.that("getrandom", numbers[0] != numbers[1]);
    let place = numbers.as_mut_ptr() as usize;
    checks.is("hurried ones", call_with(318, &[place, 8, 4]), 8);
    checks.is(
        "both good and hurried",
        call_with(318, &[place, 8, 6]),
        EINVAL,
    );
    let mut counts = [0u32; 256];
    let mut data = vec![0; 1 << 20];
    for part in data.chunks_mut(4096) {
        let _ = sys::getrandom(part, 0);
    }
    for byte in &data {
        counts[usize::from(*byte)] += 1;
    }
    // Each byte is expected 4096 times, give or take 64.
    let is_even = counts.iter().all(|count| (3600..4600).contains(count));
    checks.that("all bytes are equally likely", is_even);
    checks.is(
        "a wrong flag",
        sys::getrandom(&mut numbers[0], 0x80),
        EINVAL,
    );
}

/// The messages of the kernel, as `dmesg` reads them.
fn messages(checks: &mut Checks) {
    const ALL: usize = 3;
    const ALL_AND_CLEAR: usize = 4;
    const EPIPE: isize = -32;
    const O_NONBLOCK: i32 = 0o4000;

    let syslog = |action: usize, data: &mut [u8]| {
        call_with(103, &[action, data.as_mut_ptr() as usize, data.len()])
    };
    let has = |data: &[u8], text: &str| data.windows(text.len()).any(|it| it == text.as_bytes());
    let fd = open("/dev/kmsg", READ_WRITE | O_NONBLOCK);
    let mut line = [0; 2048];
    let len = sys::read(fd, &mut line);
    checks.that("the first message", len > 0 && has(&line[..32], ",-;"));
    checks.is("too little room", sys::read(fd, &mut [0; 4]), EINVAL);
    checks.is("behind the last one", sys::lseek(fd, 0, 2), 0);
    checks.is("nothing is new", sys::read(fd, &mut line), EAGAIN);
    checks.is("add one", sys::write(fd, b"<3>sys_check\\ was here\n"), 23);
    let len = sys::read(fd, &mut line).max(0) as usize;
    let is_right = line.starts_with(b"11,") && has(&line[..len], ";sys_check\\x5c was here\n");
    checks.that("read it", is_right);
    checks.is(
        "one that is too long",
        sys::write(fd, &[b'a'; 1000]),
        EINVAL,
    );
    checks.is("another place", sys::lseek(fd, 5, 0), ESPIPE);

    let mut all = vec![0; 1 << 17];
    let len = syslog(ALL, &mut all).max(0) as usize;
    checks.that("syslog", has(&all[..len], "] sys_check\\ was here\n"));
    let len = syslog(ALL, &mut all[..200]).max(0) as usize;
    let is_end = len <= 200 && has(&all[..len], "was here\n") && all[0] == b'<';
    checks.that("only the end", is_end);
    checks.is("its size", syslog(10, &mut []), 1 << 17);
    checks.is("an unknown action", syslog(11, &mut []), EINVAL);
    checks.that("read and clear", syslog(ALL_AND_CLEAR, &mut all) > 0);
    checks.that("fewer are left", syslog(9, &mut []) < 1000);
    checks.is("those since then", sys::lseek(fd, 0, 3), 0);
    checks.is("all of them", sys::lseek(fd, 0, 0), 0);
    checks.that("they are still there", sys::read(fd, &mut line) > 0);
    // The oldest ones go when there is no space for new ones.
    for _ in 0..200 {
        let _ = sys::write(fd, &[b'x'; 900]);
    }
    checks.is("some are lost", sys::read(fd, &mut line), EPIPE);
    checks.that("the next one is there", sys::read(fd, &mut line) > 0);
    let _ = sys::close(fd);
    let pid = sys::fork();
    if pid == 0 {
        let _ = sys::setuid(1000);
        let is_open = open("/dev/kmsg", 0) >= 0;
        sys::exit(i32::from(is_open || syslog(ALL, &mut line) != EPERM));
    }
    checks.is("not for users", wait(pid, 0).1 as isize, 0);
}

/// Programs as they are made for Linux: anywhere, at low addresses, or with a loader.
fn linux_programs(checks: &mut Checks) {
    const FINE: isize = 42 << 8;
    let path = format!("{PLACE}/linux");
    let loader = format!("{PLACE}/loader");
    let movable = |entry| Elf {
        kind: 3,
        entry,
        segments: vec![[READ | EXECUTE, 0, 0, 0x1000, 0x1000]],
        ..Elf::new()
    };
    let low = |address| Elf {
        entry: address + 0x800,
        segments: vec![[READ | EXECUTE, 0, address, 0x1000, 0x1000]],
        ..Elf::new()
    };
    write_file(&loader, &movable(0xa00).to_bytes(), 0o755);
    let with = |interpreter: &'static [u8]| Elf {
        interpreter: Some(interpreter),
        ..movable(0x800)
    };
    for (name, elf, expected) in [
        ("a program that can be anywhere", movable(0x800), FINE),
        ("finds its arguments on the stack", movable(0xa00), 3 << 8),
        ("a program at a low address", low(0x40_0000), FINE),
        ("at the lowest address", low(0x1_0000), FINE),
        ("too low", low(0xf000), ENOEXEC),
        ("writes its own code", movable(0xb00), FINE),
        (
            "has a segment for everything",
            Elf {
                segments: vec![[READ | WRITE | EXECUTE, 0, 0, 0x1000, 0x1000]],
                ..movable(0x800)
            },
            FINE,
        ),
        (
            "our own programs cannot do that",
            Elf {
                entry: CODE + 0xb00,
                ..Elf::new()
            },
            (EINVAL & 0xff) << 8,
        ),
        // The loader ends with the number of arguments, and not with 42.
        (
            "a program with a loader",
            with(b"/tmp/sys_check/loader\0"),
            3 << 8,
        ),
        ("a loader that is missing", with(b"/none\0"), ENOENT),
        (
            "a loader that is no program",
            with(b"/etc/passwd\0"),
            EACCES,
        ),
        (
            "a name without an end",
            with(b"/tmp/sys_check/loader"),
            ENOEXEC,
        ),
        (
            "a start before everything",
            movable(0u64.wrapping_sub(0x1000)),
            ENOEXEC,
        ),
    ] {
        let _ = sys::unlink(cstr(path.as_bytes()).as_ptr());
        write_file(&path, &elf.to_bytes(), 0o755);
        checks.is(name, result_of(&path, &["linux", "a", "b"]), expected);
    }
}

/// What the kernel puts behind the environment.
fn start_facts(checks: &mut Checks, argc: usize, argv: *const *const u8) {
    let mut facts = Vec::new();
    // SAFETY: the kernel puts these lists behind each other, and each ends with a zero.
    unsafe {
        let mut place = argv.add(argc + 1);
        while !place.read().is_null() {
            place = place.add(1);
        }
        let mut place = place.add(1).cast::<[usize; 2]>();
        while place.read()[0] != 0 {
            facts.push(place.read());
            place = place.add(1);
        }
    }
    // Programs that change the name under which they are listed count on this.
    // SAFETY: as above, and the texts end with a zero.
    let follow_each_other = unsafe {
        let mut texts = Vec::new();
        for list in [argv, argv.add(argc + 1)] {
            let all = (0..).map(|index| list.add(index).read());
            texts.extend(all.take_while(|text| !text.is_null()));
        }
        let end = |text: *const u8| {
            let text = core::ffi::CStr::from_ptr(text.cast());
            text.as_ptr().add(text.count_bytes() + 1).cast()
        };
        texts.windows(2).all(|pair| end(pair[0]) == pair[1])
    };
    checks.that("the order of the texts", follow_each_other);
    let fact = |number: usize| {
        let mut all = facts.iter();
        all.find(|[known, _]| *known == number)
            .map_or(-1, |[_, value]| *value as isize)
    };
    checks.is("the size of pages", fact(6), PAGE as isize);
    checks.is("ticks of a second", fact(17), 100);
    checks.is("the user", fact(11), 0);
    checks.is("the group", fact(14), 0);
    checks.is("no more rights than the user", fact(23), 0);
    checks.is("the start", fact(9), _start as *const () as isize);
    checks.is("the size of a segment", fact(4), 56);
    // SAFETY: the pointers in these facts lead to memory that stays.
    unsafe {
        // It is 0 if the linker has left the table out of all segments.
        let table = fact(3) as *const u32;
        let has_code = |index| table.byte_offset(index * 56).read() == 1;
        let is_there = table.is_null() || (0..fact(5)).any(has_code);
        checks.that("the table of segments", is_there);
        let random = (fact(25) as *const [u64; 2]).read_unaligned();
        checks.that("random numbers", random[0] != 0 && random[0] != random[1]);
        let platform = core::ffi::CStr::from_ptr((fact(15) as *const u8).cast());
        checks.that("the platform", platform == c"x86_64");
        let path = core::ffi::CStr::from_ptr((fact(31) as *const u8).cast());
        checks.that("its own path", path.to_bytes().ends_with(b"sys_check"));
    }
}

/// Starts a thread as C libraries do. `work` gets a pointer.
fn clone_thread(
    flags: usize,
    stack: &mut [usize],
    numbers: [&AtomicU32; 2],
    work: extern "C" fn(*const AtomicU32),
    argument: &AtomicU32,
) -> isize {
    let [.., function, pointer] = stack else {
        return EINVAL;
    };
    *function = work as usize;
    *pointer = core::ptr::from_ref(argument) as usize;
    let top = core::ptr::from_ref(function) as usize;
    let result: isize;
    // SAFETY: the new thread only uses the stack that it gets, and never leaves this code.
    unsafe {
        core::arch::asm!(
            "syscall",
            "test rax, rax",
            "jnz 2f",
            "pop rax",
            "pop rdi",
            "and rsp, -16",
            "call rax",
            "xor edi, edi",
            "mov eax, 60",
            "syscall",
            "2:",
            inlateout("rax") 56usize => result,
            in("rdi") flags,
            in("rsi") top,
            in("rdx") numbers[0].as_ptr(),
            in("r10") numbers[1].as_ptr(),
            in("r8") 0usize,
            lateout("rcx") _,
            lateout("r11") _,
        );
    }
    result
}

const FUTEX: usize = 202;
/// What the C libraries of Linux ask for, apart from the data of the thread.
const LINUX_THREAD: usize = 0x5_0f00;
const TELL_PARENT: usize = 0x10_0000;
const CLEAR_NUMBER: usize = 0x20_0000;

/// Waits until a number has another value, and gives up after a second.
fn wait_while(word: &AtomicU32, value: u32) -> bool {
    for _ in 0..100 {
        if word.load(Ordering::SeqCst) != value {
            return true;
        }
        let time = [0i64, 10_000_000];
        let _ = call_with(
            FUTEX,
            &[
                word.as_ptr() as usize,
                0,
                value as usize,
                time.as_ptr() as usize,
            ],
        );
    }
    false
}

extern "C" fn add_one(word: *const AtomicU32) {
    // SAFETY: the word is there until the thread has ended.
    unsafe { &*word }.fetch_add(1, Ordering::SeqCst);
}

fn threads_of_clone(checks: &mut Checks) {
    let word = AtomicU32::new(5);
    let [first, second] = [const { AtomicU32::new(0) }; 2];
    let mut stack = vec![0usize; 4096];
    let flags = LINUX_THREAD | TELL_PARENT | 0x100_0000 | CLEAR_NUMBER;
    let tid = clone_thread(flags, &mut stack, [&first, &second], add_one, &word);
    checks.that("a thread of clone", tid > 0);
    checks.is(
        "tells its number",
        first.load(Ordering::SeqCst) as isize,
        tid,
    );
    checks.that("clears it at the end", wait_while(&second, tid as u32));
    checks.is("has worked", word.load(Ordering::SeqCst) as isize, 6);
    checks.is("and is no child", wait(-1, 1).0, -10);
    let none = clone_thread(0x100 | 17, &mut stack, [&first, &second], add_one, &word);
    checks.is("half a thread", none, EINVAL);
}

/// Sleeps on a futex that has 0, and then adds one to the number after it.
extern "C" fn sleep_once(words: *const AtomicU32) {
    // SAFETY: there are two words, until the thread has ended.
    let (word, count) = unsafe { (&*words, &*words.add(1)) };
    let all = u32::MAX as usize;
    let _ = call_with(FUTEX, &[word.as_ptr() as usize, 0x89, 0, 0, 0, all]);
    count.fetch_add(1, Ordering::SeqCst);
}

fn nanos() -> i64 {
    let mut time = [0i64; 2];
    let _ = call_with(228, &[1, time.as_mut_ptr() as usize]);
    time[0] * 1_000_000_000 + time[1]
}

/// What other than waiting and waking a futex can do.
fn futexes(checks: &mut Checks) {
    const EAGAIN: isize = -11;
    const ETIMEDOUT: isize = -110;
    const WAIT_BITS: usize = 0x89;
    const REALTIME: usize = 0x100;
    let words = [const { AtomicU32::new(0) }; 2];
    let place = words[0].as_ptr() as usize;
    let all = u32::MAX as usize;
    let wait_until = |clock: i32, option: usize, more: i64| {
        let mut end = [0i64; 2];
        let _ = call_with(228, &[clock as usize, end.as_mut_ptr() as usize]);
        end[1] += more;
        if end[1] >= 1_000_000_000 {
            end = [end[0] + 1, end[1] - 1_000_000_000];
        }
        let start = nanos();
        let result = call_with(
            FUTEX,
            &[place, WAIT_BITS | option, 0, end.as_ptr() as usize, 0, all],
        );
        (result, nanos() - start)
    };
    for (name, clock, option) in [("a time", 1, 0), ("a time of day", 0, REALTIME)] {
        let (result, nanos) = wait_until(clock, option, 20_000_000);
        checks.is(name, result, ETIMEDOUT);
        checks.that("is an end", (10_000_000..1_000_000_000).contains(&nanos));
    }
    let past = [1i64, 0];
    let past = past.as_ptr() as usize;
    for (name, op, value, time, extra, expected) in [
        ("a time that is over", WAIT_BITS, 0, past, all, ETIMEDOUT),
        ("another value", WAIT_BITS, 1, 0, all, EAGAIN),
        ("no bits to wait for", WAIT_BITS, 0, 0, 0, EINVAL),
        ("no bits to wake", 0x8a, 1, 0, 0, EINVAL),
        ("waking nobody", 0x8a, 1, 0, all, 0),
        ("moving nobody", 0x83, 1, 1, 0, 0),
        ("moving after a change", 0x84, 1, 1, 7, EAGAIN),
        ("an unknown operation", 0x8c, 0, 0, 0, ENOSYS),
        ("a clock for waking", 0x181, 1, 0, 0, ENOSYS),
    ] {
        let result = call_with(FUTEX, &[place, op, value, time, place + 4, extra]);
        checks.is(name, result, expected);
    }
    let result = call_with(FUTEX, &[place, 0x83, 1, 1, KERNEL, 0]);
    checks.is("moving to the kernel", result, EFAULT);

    // Whoever wakes up has to look again, so more than asked for is fine, but nobody may be lost.
    for (name, op, value, more, extra) in [
        ("waking all", 0x8a, i32::MAX as usize, 0, all),
        ("waking some bits", 0x8a, 1, 0, 1),
        ("moving threads", 0x83, 1, i32::MAX as usize, 0),
        ("moving with a value", 0x84, 1, i32::MAX as usize, 0),
    ] {
        words[1].store(0, Ordering::SeqCst);
        let ends = [const { AtomicU32::new(1) }; 3];
        let mut stacks = vec![vec![0usize; 2048]; ends.len()];
        for (stack, end) in stacks.iter_mut().zip(&ends) {
            let flags = LINUX_THREAD | 0x100_0000 | CLEAR_NUMBER;
            let _ = clone_thread(flags, stack, [end, end], sleep_once, &words[0]);
        }
        let mut woken = 0;
        for _ in 0..200 {
            let _ = checks::sleep(5);
            woken += call_with(FUTEX, &[place, op, value, more, place + 4, extra]).max(0);
            if words[1].load(Ordering::SeqCst) == 3 {
                break;
            }
        }
        checks.is(name, woken, 3);
        let have_ended = ends.iter().all(|end| {
            let number = end.load(Ordering::SeqCst);
            number == 0 || wait_while(end, number)
        });
        checks.that("they go on", have_ended);
    }
}

/// Futexes that say who has the lock, which PulseAudio and `pthread_mutexattr_setprotocol` need
fn owned_locks(checks: &mut Checks) {
    const EAGAIN: isize = -11;
    const EDEADLK: isize = -35;
    const ETIMEDOUT: isize = -110;
    const WAITERS: u32 = 1 << 31;
    let own = call_with(186, &[]) as u32;
    // The lock, whether somebody is inside, how often it was taken, and how often by two at once
    let words = [const { AtomicU32::new(0) }; 4];
    let place = words[0].as_ptr() as usize;
    let past = [1i64, 0];
    let past = past.as_ptr() as usize;
    for (name, before, op, time, expected, after) in [
        ("a free lock", 0, LOCK, 0, 0, own),
        ("a lock that one has", own, LOCK, 0, EDEADLK, own),
        ("trying that", own, 0x88, 0, EDEADLK, own),
        ("giving it back", own, UNLOCK, 0, 0, 0),
        ("giving it to who waits", own | WAITERS, UNLOCK, 0, 0, 0),
        ("giving back what is free", 0, UNLOCK, 0, EPERM, 0),
        ("giving back that of another", 1, UNLOCK, 0, EPERM, 1),
        ("trying a free lock", 0, 0x88, 0, 0, own),
        ("trying that of another", 1, 0x88, 0, EAGAIN, 1 | WAITERS),
        ("a limit that is over", 1, LOCK, past, ETIMEDOUT, 1 | WAITERS),
        ("the same for the other clock", 1, 0x8d, past, ETIMEDOUT, 1 | WAITERS),
        ("a lock of nobody", 0x3fff_fff0, LOCK, 0, ESRCH, 0x3fff_fff0),
        ("a clock for the first kind", 0, LOCK | 0x100, 0, ENOSYS, 0),
    ] {
        words[0].store(before, Ordering::SeqCst);
        checks.is(name, call_with(FUTEX, &[place, op, 0, time]), expected);
        checks.is("  the lock", words[0].load(Ordering::SeqCst) as isize, after as isize);
    }
    checks.is("a lock in the kernel", call_with(FUTEX, &[KERNEL, LOCK, 0, 0]), EFAULT);
    // Private memory without a name, only for reading
    let fixed = call_with(9, &[0, 4096, 1, 0x22, usize::MAX, 0]);
    checks.that("memory only for reading", fixed > 0);
    let result = call_with(FUTEX, &[fixed as usize, LOCK, 0, 0]);
    checks.is("cannot have a lock", result, EFAULT);
    let _ = call_with(11, &[fixed as usize, 4096]);

    words[0].store(own, Ordering::SeqCst);
    let ends = [const { AtomicU32::new(1) }; 4];
    let mut stacks = vec![vec![0usize; 2048]; ends.len()];
    for (stack, end) in stacks.iter_mut().zip(&ends) {
        let flags = LINUX_THREAD | 0x100_0000 | CLEAR_NUMBER;
        let _ = clone_thread(flags, stack, [end, end], take_often, &words[0]);
    }
    let _ = checks::sleep(20);
    let waits = words[0].load(Ordering::SeqCst) == own | WAITERS;
    let is_untouched = words[2].load(Ordering::SeqCst) == 0;
    checks.that("others wait for the lock", waits && is_untouched);
    checks.is("they get it", call_with(FUTEX, &[place, UNLOCK]), 0);
    let have_ended = ends.iter().all(|end| {
        let number = end.load(Ordering::SeqCst);
        number == 0 || wait_while(end, number)
    });
    checks.that("nobody is forgotten", have_ended);
    let [count, both] = [&words[2], &words[3]].map(|word| word.load(Ordering::SeqCst));
    checks.is("everybody had it", count as isize, 4 * ROUNDS as isize);
    checks.is("nobody had it together with others", both as isize, 0);
    checks.is("it is free", (words[0].load(Ordering::SeqCst) & !WAITERS) as isize, 0);
}

const LOCK: usize = 0x86;
const UNLOCK: usize = 0x87;
const ROUNDS: u32 = 500;

/// Takes the lock of `owned_locks` as C libraries do, with the kernel only if somebody else has it.
extern "C" fn take_often(words: *const AtomicU32) {
    // SAFETY: there are four words, until the thread has ended.
    let words = unsafe { core::slice::from_raw_parts(words, 4) };
    let place = words[0].as_ptr() as usize;
    let own = call_with(186, &[]) as u32;
    let change = |old, new| {
        let result = words[0].compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst);
        result.is_ok()
    };
    for _ in 0..ROUNDS {
        if !change(0, own) && call_with(FUTEX, &[place, LOCK, 0, 0]) != 0 {
            return;
        }
        words[3].fetch_add(words[1].swap(1, Ordering::SeqCst), Ordering::SeqCst);
        words[2].fetch_add(1, Ordering::SeqCst);
        words[1].store(0, Ordering::SeqCst);
        if !change(own, 0) {
            let _ = call_with(FUTEX, &[place, UNLOCK]);
        }
    }
}

/// Old calls that newer ones contain, and numbers with 32 bits as C libraries pass them.
fn small_numbers(checks: &mut Checks) {
    const ANY: usize = 0xffff_ffff;
    const GARBAGE: usize = 0x1234_5678 << 32;
    let path = format!("{PLACE}/created");
    let link = format!("{PLACE}/created-link");
    let (file, name) = (cstr(path.as_bytes()), cstr(link.as_bytes()));
    let [file, name] = [&file, &name].map(|path| path.as_ptr() as usize);
    let own = |path: usize, follows: bool| {
        let mut stat = [0u32; 64];
        let flags = if follows { 0 } else { 0x100 };
        let _ = call_with(262, &[0, path, stat.as_mut_ptr() as usize, flags]);
        [stat[7], stat[8]]
    };
    let fd = call_with(85, &[file, 0o600]);
    checks.that("creat", fd >= 0);
    let fd = fd as usize;
    checks.is("only for writing", call_with(0, &[fd, file, 0]), -9);
    checks.is("syncfs", call_with(306, &[fd]), 0);
    checks.is("without a file", call_with(306, &[ANY]), -9);
    let _ = call_with(3, &[fd]);
    let _ = call_with(88, &[file, name]);
    checks.is("lchown", call_with(94, &[name, 5, 6]), 0);
    checks.that("changes the link", own(name, false) == [5, 6]);
    checks.that("and not the file", own(name, true) == [0, 0]);
    let kept = call_with(94, &[name, ANY, GARBAGE | 7]);
    checks.is("-1 with 32 bits", kept, 0);
    checks.that("keeps the owner", own(name, false) == [5, 7]);
    for path in [file, name] {
        let _ = call_with(87, &[path]);
    }

    let mut action = [0usize; 4];
    let action = action.as_mut_ptr() as usize;
    let is_known = |signal: &usize| call_with(13, &[*signal, 0, action, 8]) == 0;
    checks.that(
        "all signals up to 31",
        (1..32).all(|signal| is_known(&signal)),
    );
    let child = spawn(|| call_with(62, &[sys::getpid() as usize, 16]) as i32);
    checks.is("SIGSTKFLT ends a program", wait(child, 0).1 as isize, 16);

    let mut ends = [0i32; 2];
    let _ = call_with(293, &[ends.as_mut_ptr() as usize, 0o4000]);
    let flags = ends.map(|end| call_with(72, &[end as usize, 3]));
    checks.that("the directions of a pipe", flags == [0o4000, 0o4001]);
    for end in ends {
        let _ = sys::close(end);
    }

    checks.is("nobody is -1", call_with(105, &[ANY]), EINVAL);
    checks.is("no group, too", call_with(106, &[ANY]), EINVAL);
    let child = spawn(|| 3);
    let mut status = 0i32;
    let place = &raw mut status as usize;
    checks.is(
        "wait for any child",
        call_with(61, &[ANY, place, 0, 0]),
        child,
    );
    let child = spawn(|| {
        let _ = call_with(109, &[GARBAGE, GARBAGE]);
        loop {
            let _ = call_with(34, &[]);
        }
    });
    let mut is_leader = false;
    for _ in 0..200 {
        is_leader = call_with(121, &[child as usize]) == child;
        if is_leader {
            break;
        }
        let _ = checks::sleep(5);
    }
    checks.that("a group of its own", is_leader);
    let group = (-(child as i32)) as u32 as usize;
    checks.is("a signal for the group", call_with(62, &[group, 9]), 0);
    checks.is("reaches it", call_with(61, &[group, place, 0, 0]), child);
    checks.is("with the signal", status as isize & 0x7f, 9);
}

/// Options of sockets that programs for Linux do not go on without.
fn socket_options(checks: &mut Checks) {
    const ENOPROTOOPT: isize = -92;
    let socket = |kind| call_with(41, &[2, kind, 0]) as usize;
    let [stream, datagram] = [1, 2].map(socket);
    for (name, fd, level, option, value, expected) in [
        ("errors of the network", datagram, 0, 11, 1, 0),
        ("the time before the first probe", stream, 6, 4, 60, 0),
        ("the time between two", stream, 6, 5, 1, 0),
        ("how many", stream, 6, 6, 127, 0),
        ("too many", stream, 6, 6, 128, EINVAL),
        ("no time", stream, 6, 4, 0, EINVAL),
        ("too much time", stream, 6, 5, 32_768, EINVAL),
        ("an option that is unknown", stream, 6, 99, 1, ENOPROTOOPT),
    ] {
        let value = value as i32;
        let place = &raw const value as usize;
        let result = call_with(54, &[fd, level, option, place, 4]);
        checks.is(name, result, expected);
    }
    for (level, option, expected) in [(6, 4, 60), (6, 5, 1), (6, 6, 127)] {
        let (mut value, mut len) = (0i32, 4u32);
        let [place, size] = [&raw mut value as usize, &raw mut len as usize];
        let _ = call_with(55, &[stream, level, option, place, size]);
        checks.is("the last value", value as isize, expected);
    }
    for fd in [stream, datagram] {
        let _ = call_with(3, &[fd]);
    }
}

/// Several messages with one call.
fn many_messages(checks: &mut Checks) {
    const SEND: usize = 307;
    const RECEIVE: usize = 299;
    const EAGAIN: isize = -11;
    const EBADF: isize = -9;
    const ENOTSOCK: isize = -88;
    const DONT_WAIT: usize = 0x40;
    const WAIT_FOR_ONE: usize = 0x1_0000;
    let mut ends = [0i32; 2];
    // Local datagrams.
    let _ = call_with(53, &[1, 2, 0, ends.as_mut_ptr() as usize]);
    let [first, second] = ends.map(|end| end as usize);
    let texts = [b"one".as_slice(), b"three", b"seven77"];
    let mut buffers = [[0u8; 16]; 4];
    let list = |parts: &[[usize; 2]]| -> Vec<[usize; 8]> {
        let entry = |part: &[usize; 2]| [0, 0, part.as_ptr() as usize, 1, 0, 0, 0, 0];
        parts.iter().map(entry).collect()
    };
    let out = texts.map(|text| [text.as_ptr() as usize, text.len()]);
    let mut out = list(&out);
    let into = buffers
        .each_mut()
        .map(|buffer| [buffer.as_mut_ptr() as usize, 16]);
    let mut into = list(&into);
    let send = |out: &mut [[usize; 8]], count| {
        call_with(SEND, &[first, out.as_mut_ptr() as usize, count, 0])
    };
    let receive = |into: &mut [[usize; 8]], count, flags, time: usize| {
        let place = into.as_mut_ptr() as usize;
        call_with(RECEIVE, &[second, place, count, flags, time])
    };
    checks.is("send three messages", send(&mut out, 3), 3);
    let sizes = |list: &[[usize; 8]]| [0, 1, 2].map(|index| list[index][7]);
    checks.that("tells their sizes", sizes(&out) == [3, 5, 7]);
    checks.is("receive two", receive(&mut into, 2, 0, 0), 2);
    checks.is("what is there", receive(&mut into[2..], 2, DONT_WAIT, 0), 1);
    checks.that("and their sizes", sizes(&into) == [3, 5, 7]);
    let is_right = texts
        .iter()
        .zip(&buffers)
        .all(|(text, buffer)| buffer.starts_with(text));
    checks.that("each in its place", is_right);
    checks.is("nothing", receive(&mut into, 2, DONT_WAIT, 0), EAGAIN);
    let _ = send(&mut out, 2);
    checks.is(
        "wait only for the first",
        receive(&mut into, 4, WAIT_FOR_ONE, 0),
        2,
    );

    let _ = send(&mut out, 3);
    let mut time = [0usize; 2];
    let place = time.as_mut_ptr() as usize;
    checks.is(
        "no time for a second one",
        receive(&mut into, 3, 0, place),
        1,
    );
    time[0] = 100;
    checks.is(
        "much time",
        receive(&mut into, 2, 0, time.as_mut_ptr() as usize),
        2,
    );
    checks.that("tells the rest", time[0] == 99);
    time = [0, 1_000_000_000];
    checks.is(
        "a wrong time",
        receive(&mut into, 1, 0, time.as_mut_ptr() as usize),
        EINVAL,
    );

    // One after the last that is right.
    out[1][2] = KERNEL;
    checks.is("an error after the first", send(&mut out, 3), 1);
    checks.is("an error in the first", send(&mut out[1..], 2), EFAULT);
    checks.is("no messages", send(&mut out, 0), 0);
    let place = into.as_mut_ptr() as usize;
    checks.is(
        "no such file",
        call_with(RECEIVE, &[99, place, 1, 0, 0]),
        EBADF,
    );
    checks.is("no socket", call_with(SEND, &[0, place, 1, 0]), ENOTSOCK);
    for end in ends {
        let _ = sys::close(end);
    }
}

/// The options of `clone` that a new process can have.
fn clones(checks: &mut Checks) {
    const SIGCHLD: usize = 17;
    const CLONE: usize = 56;
    const LEND_MEMORY: usize = 0x4100;
    let clone = |flags: usize, tids: [usize; 2]| call_with(CLONE, &[flags, 0, tids[0], tids[1], 0]);

    let mut shared = 1;
    let place = &raw mut shared;
    let pid = clone(SIGCHLD, [0, 0]);
    if pid == 0 {
        // SAFETY: it points to a variable that lives until the end of this function.
        unsafe { place.write_volatile(2) };
        sys::exit_group(7);
    }
    checks.is("clone", wait(pid, 0).1 as isize, exited(7) as isize);
    // SAFETY: as above.
    checks.that("has its own memory", unsafe { place.read_volatile() } == 1);

    // What is not supported must fail, and not do something else.
    let mut tid = 0u32;
    let place = &raw mut tid as usize;
    for (name, flags) in [
        ("without a signal", 0),
        ("another signal", 10),
        ("memory without waiting", 0x100 | SIGCHLD),
        ("shared files", 0x400 | SIGCHLD),
        ("a thread", 0x3d0f00),
        ("an unknown option", 1 << 40 | SIGCHLD),
    ] {
        checks.is(name, clone(flags, [0, 0]), EINVAL);
    }
    let read = || {
        // SAFETY: the variable lives until the end of this function.
        unsafe { (place as *const u32).read_volatile() as isize }
    };
    // Programs leave anything in the arguments that they do not use.
    for (name, options, is_told) in [
        ("numbers", 0x10_0000, [true, false]),
        ("a number for the child", 0x100_0000, [false, true]),
        ("numbers without the option", 0, [false, false]),
    ] {
        // SAFETY: as above.
        unsafe { (place as *mut u32).write_volatile(0) };
        let pid = clone(options | SIGCHLD, [place, place]);
        if pid == 0 {
            sys::exit_group(i32::from(read() == sys::getpid() as isize));
        }
        let child = wait(pid, 0).1 as isize == exited(1) as isize;
        checks.that(name, (read() == pid) == is_told[0]);
        checks.that("in the child", child == is_told[1]);
    }
    let kernel = call_with(CLONE, &[0x80000 | SIGCHLD, 0, 0, 0, KERNEL]);
    checks.is("data of the kernel", kernel, EINVAL);
    let stack = call_with(CLONE, &[LEND_MEMORY | SIGCHLD, KERNEL, 0, 0, 0]);
    checks.is("a stack in the kernel", stack, EINVAL);
    checks.is("no children are left", wait(-1, 1).0, -10);
}

/// A call that fails must take back what it did until then.
fn failed_calls_leave_nothing(checks: &mut Checks) {
    const EMFILE: isize = -24;
    let free = || {
        let file = sys::dup(0);
        let _ = sys::close(file as i32);
        file
    };
    let next = free();
    let null = open("/dev/null", READ_WRITE);
    let read_only = sys::mmap(0, PAGE, 1, 0x22, -1, 0) as usize;
    for (name, number, args) in [
        ("pipe", 22, [read_only, 0, 0, 0]),
        ("pipe2", 293, [KERNEL, 0, 0, 0]),
        ("socketpair", 53, [1, 1, 0, read_only]),
    ] {
        checks.is(name, call_with(number, &args), EFAULT);
        let _ = sys::close(null);
        checks.is("closes its files", free(), next);
        let _ = open("/dev/null", READ_WRITE);
    }
    let _ = sys::close(null);
    let status = status_of(|| {
        // Room for one more, but these need two.
        let last = free();
        (last as i32 + 1..500).for_each(|file| {
            let _ = sys::close(file);
        });
        let _ = set_limit(FILES, last as u64 + 1, 4096);
        let mut ends = [0; 2];
        let place = ends.as_mut_ptr() as usize;
        let is_right = sys::pipe(ends.as_mut_ptr()) == EMFILE
            && free() == last
            && call_with(53, &[1, 1, 0, place]) == EMFILE
            && free() == last;
        i32::from(!is_right)
    });
    checks.is("one file too many", status as isize, 0);

    let part = [read_only, 0];
    let parts = vec![part; 1025];
    for (name, number) in [("readv", 19), ("writev", 20)] {
        let call =
            |file: i32, count| call_with(number, &[file as usize, parts.as_ptr() as usize, count]);
        let null = open("/dev/null", READ_WRITE);
        checks.is(name, call(null, 1024), 0);
        checks.is("too many parts", call(null, 1025), EINVAL);
        checks.is("no parts", call(null, 0), 0);
        let _ = sys::close(null);
        checks.is("no parts and no file", call(null, 0), EBADF);
    }
    let _ = sys::munmap(read_only, PAGE);
}

/// What `/proc` says about processes.
fn process_files(checks: &mut Checks) {
    let text = |path: &str| String::from_utf8_lossy(&read_file(path)).into_owned();
    let field = |path: &str, name: &str| {
        let text = text(path);
        let line = text.lines().find_map(|line| line.strip_prefix(name));
        line.map(|value| String::from(value.trim()))
    };
    let own = sys::getpid();
    let number = |path: &str, name: &str| field(path, name).and_then(|text| text.parse().ok());
    checks.that("self", number("/proc/self/status", "Pid:") == Some(own));
    let status = format!("/proc/{own}/status");
    checks.that(
        "the parent",
        number(&status, "PPid:") == Some(sys::getppid()),
    );
    checks.that("one thread", number(&status, "Threads:") == Some(1));
    let name = text("/proc/self/cmdline");
    checks.that(
        "the command",
        name.ends_with("sys_check\0") || name.contains("sys_check\0"),
    );
    checks.that("its name", text("/proc/self/comm") == "sys_check\n");
    let _ = call_with(157, &[15, c"another name, which is long".as_ptr() as usize]);
    checks.that(
        "another name",
        text("/proc/self/comm") == "another name, w\n",
    );
    let mut name = [0u8; 16];
    let _ = call_with(157, &[16, name.as_mut_ptr() as usize]);
    checks.that("asked for it", &name == b"another name, w\0");
    let _ = call_with(157, &[15, c"sys_check".as_ptr() as usize]);
    let link = |path: &str| {
        let mut target = [0u8; 256];
        let len = sys::readlink(cstr(path.as_bytes()).as_ptr(), &mut target).max(0) as usize;
        String::from_utf8_lossy(&target[..len]).into_owned()
    };
    checks.that("the program", {
        let program = link("/proc/self/exe");
        program.starts_with("/system/") && program.ends_with("/bin/sys_check")
    });
    checks.that("the root", link("/proc/self/root") == "/");
    let _ = sys::mkdir(c"/tmp/of proc".as_ptr().cast(), 0o755);
    let _ = sys::chdir(c"/tmp/of proc".as_ptr().cast());
    checks.that("the directory", link("/proc/self/cwd") == "/tmp/of proc");
    let _ = sys::close(open("here", READ_WRITE | CREATE));
    checks.that(
        "a file below it",
        open(&format!("/proc/{own}/cwd/here"), 0) > 2,
    );
    checks.that(
        "over the root",
        open("/proc/self/root/bin/sys_check", 0) > 2,
    );
    let _ = sys::unlink(c"here".as_ptr().cast());
    let _ = sys::chdir(c"/".as_ptr().cast());
    let _ = sys::rmdir(c"/tmp/of proc".as_ptr().cast());
    let stat = text("/proc/self/stat");
    let fields: Vec<&str> = stat.split(' ').collect();
    checks.is("the fields of stat", fields.len() as isize, 52);
    checks.that(
        "the first ones",
        stat.starts_with(&format!("{own} (sys_check) R {} ", sys::getppid())),
    );
    let numbers = fields[3..]
        .iter()
        .all(|field| field.trim().parse::<i128>().is_ok());
    checks.that("they are numbers", numbers);
    let resident = fields[23].parse::<usize>().unwrap_or(0);
    checks.that("its memory", (10..100_000).contains(&resident));
    let maps = text("/proc/self/maps");
    checks.that(
        "its code",
        maps.lines()
            .any(|line| line.contains(" r-xp ") && line.ends_with("/bin/sys_check")),
    );
    checks.that(
        "its stack",
        maps.lines().any(|line| line.ends_with("[stack]")),
    );
    let is_other = status_of(|| {
        let _ = sys::setgid(1);
        let _ = sys::setuid(1);
        let is_hidden = ["cwd", "exe"]
            .iter()
            .all(|name| link(&format!("/proc/1/{name}")).is_empty())
            && read_file("/proc/1/environ").is_empty()
            && read_file("/proc/1/maps").is_empty();
        i32::from(!is_hidden || read_file("/proc/1/stat").is_empty())
    });
    checks.is("the ones of others", is_other as isize, 0);

    let child = spawn(|| 3);
    sleep(100);
    let status = format!("/proc/{child}/status");
    let state = field(&status, "State:").unwrap_or_default();
    checks.that("a child that ended", state.contains("zombie"));
    let _ = wait(child, 0);
    checks.is("is gone", open(&status, 0) as isize, ENOENT);

    for name in [
        "mounts",
        "cmdline",
        "meminfo",
        "netinfo",
        "stat",
        "uptime",
        "version",
        "loadavg",
        "cpuinfo",
        "filesystems",
        "partitions",
        "swaps",
        "net/arp",
        "net/dev",
        "net/route",
        "net/snmp",
        "net/snmp6",
        "net/tcp",
        "net/udp",
        "sys/kernel/hostname",
        "sys/kernel/osrelease",
        "sys/kernel/random/uuid",
        "sys/fs/inotify/max_user_watches",
        "net/pnp",
        "net/sockets",
    ] {
        checks.that(name, !read_file(&format!("/proc/{name}")).is_empty());
    }
    let uuids = [(); 2].map(|()| text("/proc/sys/kernel/random/uuid"));
    checks.that(
        "random numbers",
        uuids[0] != uuids[1] && uuids[0].len() == 37,
    );
    let boots = [(); 2].map(|()| text("/proc/sys/kernel/random/boot_id"));
    checks.that(
        "the same number",
        boots[0] == boots[1] && boots[0].len() == 37,
    );
    let names = text("/proc/cpuinfo");
    checks.that(
        "a processor",
        names.contains("model name\t: ") && names.contains(" sse2 "),
    );
    checks.that("its flaws", names.contains("\nbugs\t\t:"));
    checks.that("mounts", text("/proc/mounts").contains(" /proc proc "));
    let file = open("/proc/uptime", READ_WRITE);
    checks.that("cannot be changed", sys::write(file, b"1") < 0);
    let _ = sys::close(file);
    checks.that(
        "nothing can be made",
        open("/proc/new", READ_WRITE | CREATE) < 0,
    );

    // Time on the CPU, of this process and of its children.
    let times = |who: i32| {
        let mut usage = [0i64; 18];
        let _ = call_with(98, &[who as usize, usage.as_mut_ptr() as usize]);
        (usage[0] + usage[2]) * 1000 + (usage[1] + usage[3]) / 1000
    };
    let (own, children) = (times(0), times(-1));
    let start = millis();
    while times(0) < own + 200 && millis() < start + 5000 {}
    let used = times(0) - own;
    checks.that(&format!("{used} ms"), (200..230).contains(&used));
    let _ = status_of(|| {
        while times(0) < 200 && millis() < start + 10_000 {}
        0
    });
    let used = times(-1) - children;
    checks.that(&format!("{used} ms of a child"), (200..230).contains(&used));
    // The kernel's part of it, here for zeros again and again.
    let zero = open("/dev/zero", 0) as i32;
    let mut zeros = vec![0_u8; 1 << 20];
    let system = || {
        let mut usage = [0i64; 18];
        let _ = call_with(98, &[0, usage.as_mut_ptr() as usize]);
        usage[2] * 1000 + usage[3] / 1000
    };
    let (before, start) = (system(), times(0));
    while times(0) < start + 300 {
        let _ = sys::read(zero, &mut zeros);
    }
    let used = system() - before;
    checks.that(
        &format!("{used} ms in the kernel"),
        (60..=310).contains(&used),
    );
    let (before, start) = (system(), times(0));
    let mut number = 1_u64;
    while times(0) < start + 200 {
        for _ in 0..1_000_000 {
            number = core::hint::black_box(number.wrapping_mul(3));
        }
    }
    let used = system() - before;
    checks.that(&format!("{used} ms for numbers"), used < 60);
    let _ = sys::close(zero);
    let shown = text("/proc/interrupts");
    let count = |name: &str| {
        let line = shown
            .lines()
            .find(|line| line.trim_start().starts_with(name));
        let numbers = line.unwrap_or("").split_whitespace();
        numbers
            .filter_map(|word| word.parse::<u64>().ok())
            .sum::<u64>()
    };
    checks.that("interrupts of timers", count("LOC:") > 0);
    checks.that("and of devices", shown.contains("PCI-MSI  0000:"));
    let place = [0u64; 18].as_mut_ptr() as usize;
    checks.is("nobody", call_with(98, &[7, place]), EINVAL);
}

/// Numbers that look random, but are the same for the same seed.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, end: usize) -> usize {
        (self.next() >> 32) as usize % end
    }

    fn choose<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len())]
    }
}

/// Makes calls without any sense until the time is over, as a user without rights. The
/// kernel must survive, and must not lose memory.
fn random_calls(checks: &mut Checks, duration: u64, seed: u64) {
    /// After this time, a process counts as asleep, in milliseconds.
    const PATIENCE: u64 = 30;
    print(&format!("sys_check: random calls with seed {seed}\n"));
    let calls: Vec<_> = checks::documented_calls()
        .filter(|(_, name)| !NOT_ALONE.contains(name))
        .collect();
    let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let place = format!("{PLACE}/random");
    let new_place = || {
        let _ = status_of(|| run("/bin/rm", &["rm", "-rf", &place]) as i32);
        let _ = sys::mkdir(cstr(place.as_bytes()).as_ptr(), 0o777);
        let _ = sys::chmod(cstr(place.as_bytes()).as_ptr(), 0o777);
    };
    new_place();
    // The first ones fill the memory that the kernel keeps for later.
    let mut free_before = None;
    let start = millis();
    let mut rounds = 0;
    while millis() - start < duration {
        if rounds == 50 {
            new_place();
            free_before = Some(checks::free_memory());
        }
        let seed = random.next();
        let pid = spawn(|| {
            make_random_calls(&place, &calls, Random(seed | 1));
            0
        });
        let end = millis() + PATIENCE;
        while wait(pid, 1).0 == 0 {
            if millis() > end {
                let _ = sys::kill(pid, 9);
                let _ = wait(pid, 0);
                break;
            }
            let _ = sys::sched_yield();
        }
        rounds += 1;
        if rounds % 200 == 0 {
            checks.that("the kernel is still there", true);
        }
    }
    new_place();
    let lost = free_before.map_or(0, |before| before.saturating_sub(checks::free_memory()));
    let name = format!("no memory is lost ({lost} KiB in {rounds} rounds)");
    checks.that(&name, lost < 4096);
    let status = status_of(|| run("/bin/true", &["true"]) as i32);
    checks.is("programs still run", status as isize, 0);
}

fn make_random_calls(place: &str, calls: &[(usize, &str)], mut random: Random) {
    let null = open("/dev/null", READ_WRITE);
    for fd in 0..3 {
        let _ = sys::dup2(null, fd);
    }
    // Close what belongs to the checks.
    for fd in 3..1024 {
        let _ = sys::close(fd);
    }
    let _ = sys::setgroups(&[]);
    let _ = sys::setgid(NOBODY);
    let _ = sys::setuid(NOBODY);
    let _ = sys::chdir(cstr(place.as_bytes()).as_ptr());
    let _ = open("file", READ_WRITE | CREATE);
    let _ = open(".", 0);
    let _ = checks::pipe();
    let mut ends = [0; 2];
    let _ = sys::socketpair(1, &mut ends);
    let _ = sys::socket(2, 1, 0);
    let _ = sys::socket(2, 2, 0);
    let _ = sys::epoll_create(0);
    let _ = sys::eventfd(0, 0);
    let _ = sys::timerfd_create(1, 0);
    let _ = sys::inotify_init(0);
    let _ = sys::signalfd(-1, 1 << 9, 0);
    let _ = sys::memfd_create(c"file".as_ptr().cast(), 2);
    let _ = open("/dev/ptmx", READ_WRITE);

    let memory = map(64 * PAGE, 3);
    let texts = [
        "file",
        ".",
        "other",
        "/",
        "/dev/zero",
        "",
        "a/b/../c",
        "/proc/self/status",
    ];
    for (index, text) in texts.iter().enumerate() {
        let at = (memory + 512 * index) as *mut u8;
        // SAFETY: there is room for them.
        unsafe { ptr::copy_nonoverlapping(text.as_ptr(), at, text.len()) };
    }
    let edges = [
        0,
        1,
        2,
        3,
        4,
        8,
        16,
        24,
        128,
        1000,
        4095,
        4096,
        65_536,
        1 << 20,
        0x7fff_ffff,
        1 << 31,
        1 << 32,
        1 << 47,
        1 << 63,
        usize::MAX,
        usize::MAX - 1,
        AT_CWD,
        KERNEL,
        0x4000_0000,
        0x7fff_ffff_f000,
    ];
    for _ in 0..100 {
        let args = [(); 6].map(|()| match random.below(8) {
            0 | 1 => random.below(20),
            2 | 3 => random.choose(&edges),
            4 => memory + 512 * random.below(texts.len()),
            5 => memory + 8 * random.below(64 * PAGE / 8),
            6 => 1 << random.below(64),
            _ => random.next() as usize,
        });
        let (number, _) = random.choose(calls);
        let _ = call(number, args);
    }
}
