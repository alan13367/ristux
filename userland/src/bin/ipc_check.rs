//! Checks what programs use to talk to each other against what Linux does: sockets,
//! counters, timers, and lists of watched files.
//!
//! `ipc_check` runs all checks, and `ipc_check verbose` also shows those that pass.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String, vec, vec::Vec};
use core::ptr;
use ristux_userland::{
    checks::{Checks, close, duration, exited, millis, pipe, sleep, spawn, status_of, wait},
    installer_support::cstr,
    sys::{self, EpollEvent, SockAddrIn},
};

const EPERM: isize = -1;
const ENOENT: isize = -2;
const EINTR: isize = -4;
const ENXIO: isize = -6;
const EBADF: isize = -9;
const EAGAIN: isize = -11;
const EACCES: isize = -13;
const EFAULT: isize = -14;
const EBUSY: isize = -16;
const EEXIST: isize = -17;
const ENOTDIR: isize = -20;
const EINVAL: isize = -22;
const EMFILE: isize = -24;
const ESPIPE: isize = -29;
const EPIPE: isize = -32;
const EDEADLK: isize = -35;
const ENOTSOCK: isize = -88;
const EDESTADDRREQ: isize = -89;
const EMSGSIZE: isize = -90;
const EPROTOTYPE: isize = -91;
const EPROTONOSUPPORT: isize = -93;
const EOPNOTSUPP: isize = -95;
const EAFNOSUPPORT: isize = -97;
const EADDRINUSE: isize = -98;
const ECONNRESET: isize = -104;
const EISCONN: isize = -106;
const ENOTCONN: isize = -107;
const ETOOMANYREFS: isize = -109;
const ECONNREFUSED: isize = -111;

const AF_UNIX: i32 = 1;
const AF_INET: i32 = 2;
const STREAM: i32 = 1;
const DATAGRAM: i32 = 2;
const PACKETS: i32 = 5;
const NONBLOCK: i32 = 0o4000;
const SET_FLAGS: i32 = 4;
const CLOEXEC: i32 = 0o2000000;

const PEEK: i32 = 2;
const TRUNCATED: i32 = 0x20;
const CONTROL_TRUNCATED: i32 = 8;
const DONTWAIT: i32 = 0x40;
const WAITALL: i32 = 0x100;
const NOSIGNAL: i32 = 0x4000;

const IN: i16 = 1;
const OUT: i16 = 4;
const HUP: i16 = 0x10;

const SIGKILL: u8 = 9;
const SIGPIPE: i32 = 13;

fn socket(domain: i32, kind: i32) -> i32 {
    sys::socket(domain, kind, 0) as i32
}

fn pair(kind: i32) -> [i32; 2] {
    let mut ends = [-1; 2];
    let _ = sys::socketpair(kind, &mut ends);
    ends
}

fn write(fd: i32, data: &[u8]) -> isize {
    sys::write(fd, data)
}

/// Reads up to 64 bytes, and says whether they are as expected.
fn gets(fd: i32, expected: &[u8]) -> bool {
    let mut data = [0; 64];
    let len = sys::read(fd, &mut data);
    len == expected.len() as isize && data.starts_with(expected)
}

fn read(fd: i32) -> isize {
    sys::read(fd, &mut [0; 64])
}

fn receive(fd: i32, flags: i32) -> isize {
    sys::recvfrom(fd, &mut [0; 64], flags)
}

/// What `poll` finds without waiting.
fn ready(fd: i32) -> i16 {
    ready_after(fd, 0)
}

fn ready_after(fd: i32, timeout: i32) -> i16 {
    let mut poll = sys::PollFd {
        fd,
        events: IN | OUT,
        revents: 0,
    };
    let _ = sys::poll(&mut poll, 1, timeout);
    poll.revents
}

fn unlink(name: &str) -> isize {
    sys::unlink(cstr(name.as_bytes()).as_ptr())
}

fn status_flags(fd: i32) -> isize {
    sys::fcntl(fd, 3, 0)
}

fn descriptor_flags(fd: i32) -> isize {
    sys::fcntl(fd, 1, 0)
}

/// An address on this computer.
fn local(port: u16) -> SockAddrIn {
    SockAddrIn {
        family: AF_INET as u16,
        port: port.to_be(),
        addr: [127, 0, 0, 1],
        zero: [0; 8],
    }
}

fn check_descriptors(checks: &mut Checks) {
    // All kinds of files take the lowest free number.
    let first = sys::dup(1) as i32;
    let _ = sys::close(first);
    let fds = [
        socket(AF_INET, STREAM),
        socket(AF_INET, DATAGRAM),
        socket(AF_UNIX, STREAM),
        sys::eventfd(0, 0) as i32,
        sys::timerfd_create(1, 0) as i32,
        sys::epoll_create(0) as i32,
    ];
    checks.that(
        "numbers in a row",
        fds.iter()
            .zip(first..)
            .all(|(fd, expected)| *fd == expected),
    );
    let _ = sys::close(fds[1]);
    checks.is("the lowest free number", sys::dup(fds[0]), fds[1] as isize);
    checks.is(
        "dup2 onto a socket",
        sys::dup2(fds[3], fds[0]),
        fds[0] as isize,
    );
    checks.is(
        "the copy is a counter",
        write(fds[0], &5u64.to_le_bytes()),
        8,
    );
    checks.that("shared with the first", gets(fds[3], &5u64.to_le_bytes()));
    for fd in fds {
        let _ = sys::close(fd);
    }
    checks.is("closed", read(fds[2]), EBADF);

    let fd = sys::socket(AF_UNIX, STREAM | NONBLOCK | CLOEXEC, 0) as i32;
    checks.is("flag of the descriptor", descriptor_flags(fd), 1);
    checks.is(
        "flags of the socket",
        status_flags(fd),
        (NONBLOCK | 2) as isize,
    );
    let copy = sys::fcntl(fd, 0, 20) as i32;
    checks.is("a copy from 20 on", copy as isize, 20);
    checks.is("has no flag", descriptor_flags(copy), 0);
    let _ = sys::fcntl(copy, 4, 0);
    checks.is("but shares the others", status_flags(fd), 2);
    let _ = sys::close(copy);
    checks.is("lseek", sys::lseek(fd, 0, 0), ESPIPE);
    let mut stat = [0u8; 144];
    let _ = sys::fstat(fd, stat.as_mut_ptr());
    let mode = u32::from_le_bytes([stat[24], stat[25], stat[26], stat[27]]);
    checks.that(
        "fstat says that it is a socket",
        mode & 0o170000 == 0o140000,
    );
    let _ = sys::close(fd);
    let ends = pipe();
    checks.is("a pipe is no socket", receive(ends[0], 0), ENOTSOCK);
    close(ends);

    // More than fit in the old table
    let status = status_of(|| {
        let mut count = 0;
        let last = loop {
            match sys::eventfd(0, 0) {
                fd if fd < 0 => break fd,
                _ => count += 1,
            }
        };
        i32::from(!(last == EMFILE && count > 1000))
    });
    checks.is("a limit for open files", status as isize, 0);
}

fn check_pipe_sizes(checks: &mut Checks) {
    const SET_SIZE: i32 = 1031;
    const GET_SIZE: i32 = 1032;
    let ends = pipe();
    let size = |fd| sys::fcntl(fd, GET_SIZE, 0);
    checks.is("the size of a pipe", size(ends[0]), 65_536);
    checks.is("a smaller one", sys::fcntl(ends[1], SET_SIZE, 1), 4096);
    checks.is("both ends know it", size(ends[0]), 4096);
    let _ = sys::fcntl(ends[1], SET_FLAGS, (1 | NONBLOCK) as isize);
    checks.is("it is full earlier", write(ends[1], &[1; 5000]), 4096);
    checks.is("and takes no more", write(ends[1], &[1]), EAGAIN);
    let larger = sys::fcntl(ends[0], SET_SIZE, 10_000);
    checks.is("a larger one is a power of two", larger, 16_384);
    checks.is("it takes more", write(ends[1], &[1; 5000]), 5000);
    let smaller = sys::fcntl(ends[0], SET_SIZE, 4096);
    checks.is("not smaller than what it holds", smaller, EBUSY);
    checks.is(
        "not too large",
        sys::fcntl(ends[0], SET_SIZE, 1 << 30),
        EPERM,
    );
    checks.is("nor negative", sys::fcntl(ends[0], SET_SIZE, -1), EINVAL);
    let other = socket(AF_UNIX, STREAM);
    checks.is("only pipes have one", size(other), EBADF);
    let _ = sys::close(other);
    close(ends);
}

/// `splice`, `tee`, and `vmsplice`.
fn check_moving(checks: &mut Checks) {
    let file = sys::memfd_create(c"moving".as_ptr().cast(), 0) as i32;
    let _ = write(file, b"0123456789");
    let ends = pipe();
    let other = pipe();
    let sockets = pair(STREAM);
    let to_pipe =
        |offset: &mut u64, len| sys::splice((file, Some(offset)), (ends[1], None), len, 0);

    let mut offset = 2;
    checks.is("from a file to a pipe", to_pipe(&mut offset, 4), 4);
    checks.is("the offset moves", offset as isize, 6);
    checks.is("tee", sys::tee(ends[0], other[1], 100, 0), 4);
    checks.that("copies", gets(other[0], b"2345"));
    let moved = sys::splice((ends[0], None), (sockets[0], None), 3, 0);
    checks.is("from a pipe to a socket", moved, 3);
    checks.that("the socket gets it", gets(sockets[1], b"234"));
    checks.that("the rest is still there", gets(ends[0], b"5"));

    let _ = write(sockets[1], b"abc");
    let moved = sys::splice((sockets[0], None), (ends[1], None), 100, 0);
    checks.is("from a socket to a pipe", moved, 3);
    let moved = sys::splice((ends[0], None), (other[1], None), 100, 0);
    checks.is("between pipes", moved, 3);
    let mut offset = 1;
    let moved = sys::splice((other[0], None), (file, Some(&mut offset)), 100, 0);
    checks.is("from a pipe to a file", moved, 3);
    checks.is("its offset moves, too", offset as isize, 4);
    let mut text = [0; 6];
    let _ = sys::lseek(file, 0, 0);
    let _ = sys::read(file, &mut text);
    let _ = sys::lseek(file, 0, 2);
    checks.that("the file has it", text == *b"0abc45");
    checks.is("at the end of the file", to_pipe(&mut 10, 5), 0);

    let mut memory = *b"memory";
    checks.is("from memory", sys::vmsplice(ends[1], &mut memory, 0), 6);
    let mut found = [0; 9];
    checks.is("into memory", sys::vmsplice(ends[0], &mut found, 0), 6);
    checks.that("the same bytes", found[..6] == memory);

    const IMPATIENT: u32 = 2;
    let empty = sys::splice((ends[0], None), (file, None), 5, IMPATIENT);
    checks.is("does not wait", empty, EAGAIN);
    checks.is(
        "nor does tee",
        sys::tee(ends[0], other[1], 5, IMPATIENT),
        EAGAIN,
    );
    // What does not fit goes back.
    let _ = sys::fcntl(sockets[0], SET_FLAGS, (2 | NONBLOCK) as isize);
    while write(sockets[0], &[0; 4096]) > 0 {}
    let _ = write(ends[1], b"stays");
    let moved = sys::splice((ends[0], None), (sockets[0], None), 100, 0);
    checks.is("into a full socket", moved, EAGAIN);
    checks.that("loses nothing", gets(ends[0], b"stays"));

    let no_pipe = sys::splice((file, None), (sockets[1], None), 5, 0);
    checks.is("without a pipe", no_pipe, EINVAL);
    let with_offset = sys::splice((ends[0], Some(&mut 0)), (file, None), 5, 0);
    checks.is("an offset in a pipe", with_offset, ESPIPE);
    let wrong_end = sys::splice((file, None), (ends[0], None), 5, 0);
    checks.is("into the wrong end", wrong_end, EBADF);
    let flags = sys::splice((file, None), (ends[1], None), 5, 1 << 10);
    checks.is("unknown flags", flags, EINVAL);
    checks.is("tee without a pipe", sys::tee(file, ends[1], 5, 0), EINVAL);
    checks.is(
        "vmsplice without one",
        sys::vmsplice(file, &mut memory, 0),
        EBADF,
    );
    close(ends);
    close(other);
    close(sockets);
    let _ = sys::close(file);
}

fn check_counters(checks: &mut Checks) {
    let number = |value: u64| value.to_le_bytes();
    let fd = sys::eventfd(3, NONBLOCK) as i32;
    checks.is("a counter is ready", ready(fd).into(), (IN | OUT).into());
    checks.is("add", write(fd, &number(4)), 8);
    checks.that("read all", gets(fd, &number(7)));
    checks.is("nothing left", read(fd), EAGAIN);
    checks.is("poll", ready(fd).into(), OUT.into());
    checks.is("add the most", write(fd, &number(u64::MAX - 1)), 8);
    checks.is("a full counter", write(fd, &number(1)), EAGAIN);
    checks.is("poll a full one", ready(fd).into(), IN.into());
    checks.is("too much", write(fd, &number(u64::MAX)), EINVAL);
    checks.is("too little room", sys::read(fd, &mut [0; 4]), EINVAL);
    let _ = sys::close(fd);

    let fd = sys::eventfd(2, 1 | NONBLOCK) as i32;
    checks.that("a semaphore gives 1", gets(fd, &number(1)));
    checks.that("and 1", gets(fd, &number(1)));
    checks.is("and nothing", read(fd), EAGAIN);
    let _ = sys::close(fd);

    let fd = sys::eventfd(0, 0) as i32;
    let child = spawn(|| {
        let _ = sleep(30);
        let _ = write(fd, &number(9));
        0
    });
    let start = millis();
    checks.that("wait for another program", gets(fd, &number(9)));
    checks.takes("until it writes", millis() - start, 30);
    let _ = wait(child, 0);
    let _ = sys::close(fd);
}

fn check_timers(checks: &mut Checks) {
    let count = |value: u64| value.to_le_bytes();
    let off = duration(0);
    let fd = sys::timerfd_create(1, 0) as i32;
    let start = millis();
    checks.is("set", sys::timerfd_settime(fd, 0, &[off, duration(30)]), 0);
    checks.is("not yet", ready(fd).into(), 0);
    checks.is("poll wakes up", ready_after(fd, 1000).into(), IN.into());
    checks.takes("in time", millis() - start, 30);
    checks.that("it ran out once", gets(fd, &count(1)));
    checks.is("and is off", ready(fd).into(), 0);

    let start = millis();
    let _ = sys::timerfd_settime(fd, 0, &[duration(20), duration(20)]);
    let _ = sleep(50);
    // The sleep can take longer.
    let mut times = [0; 8];
    let _ = sys::read(fd, &mut times);
    let times = u64::from_le_bytes(times);
    checks.that(
        &format!("two times are over ({times})"),
        (2..=(millis() - start) / 20).contains(&times),
    );
    checks.that("the third", gets(fd, &count(1)));
    checks.takes("comes later", millis() - start, 60);
    let mut left = [off; 2];
    let _ = sys::timerfd_gettime(fd, &mut left);
    checks.that(
        "timerfd_gettime",
        left[0].tv_nsec == 20_000_000 && (1..=20_000_000).contains(&left[1].tv_nsec),
    );
    let _ = sys::timerfd_settime(fd, 0, &[off; 2]);
    checks.is("off", ready_after(fd, 40).into(), 0);

    let start = millis();
    let _ = sys::timerfd_settime(fd, 1, &[off, duration(start + 30)]);
    checks.that("at a certain time", gets(fd, &count(1)));
    checks.takes("at a certain time", millis() - start, 30);
    // Another program sets it while this one waits.
    let _ = sys::timerfd_settime(fd, 0, &[off, duration(5000)]);
    let child = spawn(|| {
        let _ = sleep(20);
        let _ = sys::timerfd_settime(fd, 0, &[off, duration(20)]);
        0
    });
    let start = millis();
    checks.that("an earlier time", gets(fd, &count(1)));
    checks.takes("an earlier time", millis() - start, 40);
    let _ = wait(child, 0);
    checks.is("write", write(fd, &count(1)), EINVAL);
    checks.is("another clock", sys::timerfd_create(77, 0), EINVAL);
    let _ = sys::close(fd);
}

/// What `inotify` said, one word for each notice: the watch, what happened, and the name.
/// Notices of a move end with a letter that is the same in both.
fn notices(fd: i32) -> String {
    const NAMES: [(u32, &str); 16] = [
        (0x1, "access"),
        (0x2, "modify"),
        (0x4, "attrib"),
        (0x8, "close-write"),
        (0x10, "close"),
        (0x20, "open"),
        (0x40, "from"),
        (0x80, "to"),
        (0x100, "create"),
        (0x200, "delete"),
        (0x400, "delete-self"),
        (0x800, "move-self"),
        (0x2000, "unmount"),
        (0x4000, "overflow"),
        (0x8000, "ignored"),
        (0x4000_0000, "dir"),
    ];
    let mut text = String::new();
    let mut cookies = Vec::new();
    let mut data = [0; 4096];
    loop {
        let len = sys::read(fd, &mut data);
        let mut rest = &data[..len.max(0) as usize];
        if rest.is_empty() {
            return text;
        }
        while let Some((header, after)) = rest.split_at_checked(16) {
            let word = |index: usize| {
                let bytes = header[index * 4..][..4].try_into().unwrap_or_default();
                u32::from_le_bytes(bytes)
            };
            let (name, after) = after.split_at(word(3) as usize);
            rest = after;
            let what = NAMES.iter().filter(|(bit, _)| word(1) & bit != 0);
            let what: Vec<&str> = what.map(|(_, name)| *name).collect();
            let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
            if !text.is_empty() {
                text.push(' ');
            }
            text += &format!("{}:{}", word(0) as i32, what.join("+"));
            if !name.is_empty() {
                text += &format!("={}", String::from_utf8_lossy(name));
            }
            if word(2) != 0 {
                if !cookies.contains(&word(2)) {
                    cookies.push(word(2));
                }
                let place = cookies.iter().position(|cookie| *cookie == word(2));
                text.push('#');
                text.push((b'a' + place.unwrap_or(0) as u8) as char);
            }
        }
    }
}

/// The names of what programs do in `check_notices`, and what others are told.
fn tells(checks: &mut Checks, fd: i32, name: &str, expected: &str) {
    let found = notices(fd);
    checks.that(&format!("{name}: `{found}`"), found == expected);
}

fn watch(fd: i32, path: &str, wanted: u32) -> isize {
    sys::inotify_add_watch(fd, cstr(path.as_bytes()).as_ptr(), wanted)
}

fn check_notices(checks: &mut Checks) {
    const ALL: u32 = 0xfff;
    const WITHOUT_READING: u32 = ALL & !0x31;
    const RDWR: i32 = 2;
    const CREATE: i32 = 0o100;
    const TRUNCATE: i32 = 0o1000;
    let path = |name: &str| cstr(format!("/tmp/notices/{name}").as_bytes());
    let open = |name: &str, flags: i32| sys::open(path(name).as_ptr(), flags, 0o644) as i32;
    let make = |name: &str| sys::mkdir(path(name).as_ptr(), 0o755);
    let rename = |from: &str, to: &str| sys::rename(path(from).as_ptr(), path(to).as_ptr());
    let remove = |name: &str| sys::unlink(path(name).as_ptr());
    let _ = make("");
    let _ = make("sub");

    let fd = sys::inotify_init(NONBLOCK | CLOEXEC) as i32;
    checks.is("nothing yet", read(fd), EAGAIN);
    checks.is("watch a directory", watch(fd, "/tmp/notices", ALL), 1);
    let file = open("file", RDWR | CREATE);
    tells(checks, fd, "a new file", "1:create=file 1:open=file");
    checks.is("poll", ready(fd).into(), 0);
    let _ = write(file, b"some text");
    checks.is("poll a change", ready(fd).into(), IN.into());
    let _ = write(file, b"more");
    tells(checks, fd, "write twice", "1:modify=file");
    let _ = sys::lseek(file, 0, 0);
    let _ = read(file);
    let _ = sys::ftruncate(file, 3);
    tells(checks, fd, "read, shorten", "1:access=file 1:modify=file");
    let _ = sys::fchmod(file, 0o600);
    tells(checks, fd, "fchmod", "1:attrib=file");
    let _ = sys::close(file);
    tells(checks, fd, "close", "1:close-write=file");
    let _ = sys::close(open("file", 0));
    let _ = sys::close(open("file", RDWR | TRUNCATE));
    tells(
        checks,
        fd,
        "open again",
        "1:open=file 1:close=file 1:open=file 1:modify=file 1:close-write=file",
    );
    let _ = make("new");
    let _ = sys::link(path("file").as_ptr(), path("same").as_ptr());
    let _ = sys::symlink(path("file").as_ptr(), path("link").as_ptr());
    tells(
        checks,
        fd,
        "other names",
        "1:create+dir=new 1:create=same 1:create=link",
    );
    let _ = sys::rmdir(path("new").as_ptr());
    let _ = remove("same");
    let _ = remove("link");
    tells(
        checks,
        fd,
        "remove them",
        "1:delete+dir=new 1:delete=same 1:delete=link",
    );

    checks.is("watch another", watch(fd, "/tmp/notices/sub", ALL), 2);
    checks.is("and the file", watch(fd, "/tmp/notices/file", ALL), 3);
    let file = open("file", 0);
    let _ = notices(fd);
    let _ = rename("file", "sub/moved");
    tells(checks, fd, "move", "1:from=file#a 2:to=moved#a 3:move-self");
    let _ = read(file);
    tells(checks, fd, "an open file has moved", "");
    let _ = sys::fchmod(file, 0o644);
    tells(checks, fd, "with its new name", "2:attrib=moved 3:attrib");
    let _ = sys::close(open("other", RDWR | CREATE));
    let _ = notices(fd);
    let _ = rename("other", "sub/moved");
    tells(
        checks,
        fd,
        "replace",
        "1:from=other#a 2:to=moved#a 3:attrib",
    );
    let _ = sys::close(file);
    tells(
        checks,
        fd,
        "the old one is gone",
        "2:close=moved 3:close 3:delete-self 3:ignored",
    );
    let _ = rename("sub", "below");
    tells(
        checks,
        fd,
        "move a directory",
        "1:from+dir=sub#a 1:to+dir=below#a 2:move-self",
    );
    let _ = remove("below/moved");
    let _ = sys::rmdir(path("below").as_ptr());
    tells(
        checks,
        fd,
        "a watched directory goes",
        "2:delete=moved 2:delete-self 2:ignored 1:delete+dir=below",
    );
    checks.is("its watch is over", sys::inotify_rm_watch(fd, 2), EINVAL);
    checks.is("end a watch", sys::inotify_rm_watch(fd, 1), 0);
    tells(checks, fd, "ended", "1:ignored");
    let _ = sys::close(open("file", RDWR | CREATE));
    tells(checks, fd, "nobody listens", "");

    // What to watch
    let only = |wanted: u32| watch(fd, "/tmp/notices", wanted);
    checks.is("numbers are not used again", only(0x100), 4);
    checks.is("the same directory", only(0x200), 4);
    let _ = remove("file");
    let _ = sys::close(open("file", RDWR | CREATE));
    tells(checks, fd, "instead", "4:delete=file");
    checks.is("add to it", only(0x100 | 0x2000_0000), 4);
    let _ = remove("file");
    let _ = sys::close(open("file", RDWR | CREATE));
    tells(checks, fd, "both", "4:delete=file 4:create=file");
    checks.is("only new ones", only(0x100 | 0x1000_0000), EEXIST);
    checks.is("only once", only(0x200 | 0x8000_0000), 4);
    let _ = remove("file");
    tells(checks, fd, "once", "4:delete=file 4:ignored");
    let _ = sys::close(open("file", RDWR | CREATE));
    checks.is(
        "only directories",
        watch(fd, "/tmp/notices/file", ALL | 0x0100_0000),
        ENOTDIR,
    );
    checks.is("nothing to watch", only(0), EINVAL);
    checks.is("no such file", watch(fd, "/tmp/notices/none", ALL), ENOENT);
    checks.is("not such a file", watch(0, "/tmp", ALL), EINVAL);
    checks.is("no such number", watch(99, "/tmp", ALL), EBADF);
    let gone = open("file", 0);
    checks.is("without files that are gone", only(ALL | 0x0400_0000), 5);
    let _ = remove("file");
    let _ = notices(fd);
    let _ = read(gone);
    let _ = sys::close(gone);
    tells(checks, fd, "silence", "");

    // Reading and waiting
    let _ = sys::close(open("a-long-name-for-a-file", RDWR | CREATE));
    checks.is("too little room", sys::read(fd, &mut [0; 32]), EINVAL);
    checks.is("room for one", sys::read(fd, &mut [0; 60]), 48);
    let mut count = [0; 4];
    let _ = sys::ioctl(fd, 0x541b, count.as_mut_ptr() as usize);
    checks.is("FIONREAD", i32::from_le_bytes(count) as isize, 2 * 48);
    let _ = notices(fd);
    let _ = remove("a-long-name-for-a-file");
    let _ = notices(fd);
    let _ = sys::fcntl(fd, 4, 0);
    let child = spawn(|| {
        let _ = sleep(30);
        let _ = make("later");
        0
    });
    let start = millis();
    checks.is("wait for a change", read(fd), 32);
    checks.takes("until it comes", millis() - start, 30);
    let _ = wait(child, 0);
    let _ = sys::rmdir(path("later").as_ptr());
    let _ = read(fd);
    checks.is(
        "a user watches a secret",
        status_of(|| {
            let _ = sys::setuid(1000);
            (watch(fd, "/root", ALL) == EACCES).into()
        }) as isize,
        exited(1) as isize,
    );
    let _ = sys::close(fd);

    // Too much for a reader that does not come
    let fd = sys::inotify_init(NONBLOCK) as i32;
    let _ = watch(fd, "/tmp/notices", WITHOUT_READING);
    for _ in 0..10_000 {
        let _ = make("again");
        let _ = sys::rmdir(path("again").as_ptr());
    }
    let text = notices(fd);
    checks.is("many notices", text.split(' ').count() as isize, 16385);
    checks.that("and one about the others", text.ends_with(" -1:overflow"));
    let _ = sys::close(fd);
    let _ = sys::rmdir(path("").as_ptr());
}

/// Files that report signals. The record has the number, and later what caused it.
fn check_signal_files(checks: &mut Checks) {
    const BLOCK: i32 = 0;
    const UNBLOCK: i32 = 1;
    const SIGUSR1: u8 = 10;
    const SIGUSR2: u8 = 12;
    const SIGCHLD: u8 = 17;
    let bit = |signal: u8| 1u64 << (signal - 1);
    let all = bit(SIGUSR1) | bit(SIGUSR2) | bit(SIGCHLD);
    let own = sys::getpid();
    let _ = sys::rt_sigprocmask(BLOCK, &all, ptr::null_mut(), 8);
    let fd = sys::signalfd(-1, bit(SIGUSR1), NONBLOCK | CLOEXEC) as i32;
    let word = |record: &[u8], at: usize| {
        i32::from_le_bytes(record[at..at + 4].try_into().unwrap_or_default()) as isize
    };
    checks.is("no signal", sys::read(fd, &mut [0; 128]), EAGAIN);
    checks.is("not ready", ready(fd).into(), 0);
    let _ = sys::kill(own, SIGUSR1);
    let _ = sys::kill(own, SIGUSR2);
    checks.is("ready", ready(fd).into(), IN.into());
    checks.is("too little room", sys::read(fd, &mut [0; 127]), EINVAL);
    let mut data = [1; 300];
    checks.is("one signal", sys::read(fd, &mut data), 128);
    checks.is("its number", word(&data, 0), SIGUSR1.into());
    checks.is("from a program", word(&data, 8), 0);
    checks.is("from this one", word(&data, 12), own);
    checks.that("the rest is empty", data[84..128] == [0; 44]);
    checks.is("change it", sys::signalfd(fd, all, 0), fd as isize);
    checks.is("the other one", sys::read(fd, &mut data), 128);
    checks.is("the other number", word(&data, 0), SIGUSR2.into());

    let _ = sys::fcntl(fd, 4, 0);
    let start = millis();
    let child = spawn(|| {
        let _ = sleep(30);
        9
    });
    checks.is("wait for a child", sys::read(fd, &mut data), 128);
    checks.takes("until it ends", millis() - start, 30);
    checks.is("SIGCHLD", word(&data, 0), SIGCHLD.into());
    checks.is("it has ended", word(&data, 8), 1);
    checks.is("which one", word(&data, 12), child);
    checks.is("its status", word(&data, 40), 9);
    let _ = wait(child, 0);

    // Another program that has the file gets its own signals.
    let child = spawn(|| {
        let _ = sys::kill(sys::getpid(), SIGUSR1);
        i32::from(ready(fd) == IN)
    });
    checks.is(
        "signals of a child",
        wait(child, 0).1 as isize,
        exited(1) as isize,
    );
    let _ = sys::read(fd, &mut data);
    checks.is("are not ours", ready(fd).into(), 0);

    let epoll = sys::epoll_create(0) as i32;
    let _ = sys::epoll_ctl(epoll, ADD, fd, IN as u32, 5);
    let child = spawn(|| {
        let _ = sleep(30);
        let _ = sys::kill(own, SIGUSR2);
        0
    });
    checks.that("epoll", reports(epoll, 1000) == [(IN as u32, 5)]);
    let _ = wait(child, 0);
    let _ = sys::read(fd, &mut data);
    checks.is("not a signal file", sys::signalfd(0, all, 0), EINVAL);
    checks.is("no file", sys::signalfd(99, all, 0), EBADF);
    checks.is("other flags", sys::signalfd(-1, all, 1), EINVAL);
    close([fd, epoll]);
    let _ = sys::rt_sigprocmask(UNBLOCK, &all, ptr::null_mut(), 8);
}

/// Reading and writing several buffers at a position.
fn check_positions(checks: &mut Checks) {
    let name = cstr(b"/tmp/positions");
    let fd = sys::open(name.as_ptr(), 2 | 0o1100, 0o600) as i32;
    let parts = |parts: &mut [&mut [u8]]| -> Vec<sys::Iovec> {
        let parts = parts.iter_mut();
        parts
            .map(|part| sys::Iovec {
                base: part.as_mut_ptr(),
                len: part.len(),
            })
            .collect()
    };
    let _ = write(fd, b"0123456789");
    let (mut first, mut second) = (*b"ab", *b"cde");
    let mut both = parts(&mut [&mut first, &mut second]);
    let call = |number: usize, both: &mut [sys::Iovec], at: i64, flags: i32| {
        sys::vector_at(number, fd, both, at, flags)
    };
    checks.is("pwritev", call(sys::NR_PWRITEV, &mut both, 3, 0), 5);
    checks.is("the position stays", sys::lseek(fd, 0, 1), 10);
    checks.is("pwritev2", call(sys::NR_PWRITEV2, &mut both[..1], -1, 0), 2);
    checks.is("it moves", sys::lseek(fd, 0, 1), 12);
    let _ = sys::lseek(fd, 0, 0);
    checks.that("what is there", gets(fd, b"012abcde89ab"));
    checks.is("preadv", call(sys::NR_PREADV, &mut both, 8, 0), 4);
    checks.that("in both", &first == b"89" && &second == b"abe");
    let _ = sys::lseek(fd, 1, 0);
    let mut both = parts(&mut [&mut first, &mut second]);
    checks.is("preadv2", call(sys::NR_PREADV2, &mut both, -1, 0), 5);
    checks.that("from the position", &first == b"12" && &second == b"abc");
    let mut both = parts(&mut [&mut first, &mut second]);
    checks.is(
        "before the start",
        call(sys::NR_PREADV, &mut both, -1, 0),
        EINVAL,
    );
    checks.is(
        "unknown flags",
        call(sys::NR_PREADV2, &mut both, 0, 1 << 20),
        EOPNOTSUPP,
    );
    let _ = (sys::close(fd), unlink("/tmp/positions"));
    let ends = pipe();
    checks.is(
        "a pipe",
        sys::vector_at(sys::NR_PWRITEV, ends[1], &mut both, 0, 0),
        ESPIPE,
    );
    close(ends);
}

fn check_ranges(checks: &mut Checks) {
    const CLOSE_LATER: u32 = 4;
    let open = |number: i32| descriptor_flags(number) >= 0;
    let status = status_of(|| {
        for number in 50..60 {
            let _ = sys::dup2(1, number);
        }
        let mut wrong = 0;
        wrong |= i32::from(sys::close_range(52, 54, 0) != 0);
        let expected = [
            true, true, false, false, false, true, true, true, true, true,
        ];
        wrong |= i32::from((50..60).map(open).ne(expected)) << 1;
        wrong |= i32::from(sys::close_range(57, 58, CLOSE_LATER) != 0) << 2;
        wrong |= i32::from((56..60).map(descriptor_flags).ne([0, 1, 1, 0])) << 3;
        wrong |= i32::from(sys::close_range(50, u32::MAX, 0) != 0) << 4;
        wrong |= i32::from((50..60).any(open) || !open(1)) << 5;
        wrong
    });
    checks.is("close many", status as isize, 0);
    checks.is("backwards", sys::close_range(60, 50, 0), EINVAL);
    checks.is("other flags", sys::close_range(50, 60, 1), EINVAL);
}

/// Files in memory without a name, and what a program can forbid for them.
fn check_memory_files(checks: &mut Checks) {
    const ADD_SEALS: i32 = 1033;
    const GET_SEALS: i32 = 1034;
    const PAGE: usize = 4096;
    const READ_WRITE: i32 = 3;
    const SHARED: i32 = 1;
    let create = |flags: u32| sys::memfd_create(c"box".as_ptr().cast(), flags) as i32;
    let map = |fd: i32, rights: i32| sys::mmap(0, PAGE, rights, SHARED, fd, 0);
    let fd = create(1);
    checks.is("closed for new programs", descriptor_flags(fd), 1);
    checks.is("write", write(fd, b"hello"), 5);
    let _ = sys::lseek(fd, 0, 0);
    checks.that("read", gets(fd, b"hello"));
    let _ = sys::ftruncate(fd, PAGE as i64);
    let area = map(fd, READ_WRITE);
    checks.that("map", area > 0);
    // SAFETY: the page was just mapped.
    let page = unsafe { core::slice::from_raw_parts_mut(area as *mut u8, PAGE) };
    page[1] = b'a';
    let child = spawn(|| {
        page[2] = b'x';
        0
    });
    let _ = wait(child, 0);
    let _ = sys::lseek(fd, 0, 0);
    let mut data = [0; 5];
    let _ = sys::read(fd, &mut data);
    checks.that("all see the same", &data == b"haxlo");
    let mut link = [0; 64];
    let name = cstr(format!("/proc/self/fd/{fd}").as_bytes());
    let len = sys::readlink(name.as_ptr(), &mut link).max(0) as usize;
    checks.that("its name", &link[..len] == b"/memfd:box (deleted)");
    checks.is("no seals", sys::fcntl(fd, GET_SEALS, 0), 1);
    checks.is("no new ones", sys::fcntl(fd, ADD_SEALS, 2), EPERM);
    let _ = sys::munmap(area as usize, PAGE);
    let _ = sys::close(fd);

    let fd = create(2);
    let _ = sys::ftruncate(fd, PAGE as i64);
    let area = map(fd, READ_WRITE);
    checks.is("none at first", sys::fcntl(fd, GET_SEALS, 0), 0);
    checks.is("still mapped", sys::fcntl(fd, ADD_SEALS, 8), EBUSY);
    let _ = sys::munmap(area as usize, PAGE);
    checks.is("not smaller", sys::fcntl(fd, ADD_SEALS, 2), 0);
    checks.is("smaller", sys::ftruncate(fd, 10), EPERM);
    checks.is("larger", sys::ftruncate(fd, 2 * PAGE as i64), 0);
    checks.is("not larger", sys::fcntl(fd, ADD_SEALS, 4), 0);
    checks.is("larger again", sys::ftruncate(fd, 3 * PAGE as i64), EPERM);
    checks.is(
        "write in it",
        sys::pwrite64(fd, b"end", 2 * PAGE as i64 - 3),
        3,
    );
    checks.is(
        "write after it",
        sys::pwrite64(fd, b"x", 2 * PAGE as i64),
        EPERM,
    );
    checks.is("not other", sys::fcntl(fd, ADD_SEALS, 8 | 1), 0);
    checks.is("write", sys::pwrite64(fd, b"x", 0), EPERM);
    checks.is("map to write", map(fd, READ_WRITE), EPERM);
    let area = map(fd, 1);
    checks.that("map to read", area > 0);
    checks.is(
        "change that",
        sys::mprotect(area as usize, PAGE, READ_WRITE),
        EACCES,
    );
    checks.is("the last seal", sys::fcntl(fd, ADD_SEALS, 2), EPERM);
    checks.is("all seals", sys::fcntl(fd, GET_SEALS, 0), 15);
    checks.is("other seals", sys::fcntl(fd, ADD_SEALS, 0x100), EINVAL);
    let _ = sys::munmap(area as usize, PAGE);
    let _ = sys::close(fd);
    checks.is("not for other files", sys::fcntl(0, GET_SEALS, 0), EINVAL);
    checks.is("other flags", create(0x100) as isize, EINVAL);
}

const ADD: i32 = 1;
const DELETE: i32 = 2;
const MODIFY: i32 = 3;
const ONCE: u32 = 1 << 30;
const EDGE: u32 = 1 << 31;

/// Bits and data of what is ready.
fn reports(epoll: i32, timeout: i32) -> Vec<(u32, u64)> {
    let mut events = [EpollEvent::default(); 8];
    let count = sys::epoll_wait(epoll, &mut events, timeout).max(0) as usize;
    events[..count]
        .iter()
        .map(|event| (event.events, event.data))
        .collect()
}

fn check_watching(checks: &mut Checks) {
    let epoll = sys::epoll_create(CLOEXEC) as i32;
    let input = IN as u32;
    let [output, end] = pipe();
    checks.is("add", sys::epoll_ctl(epoll, ADD, output, input, 7), 0);
    checks.is(
        "again",
        sys::epoll_ctl(epoll, ADD, output, input, 7),
        EEXIST,
    );
    checks.that("nothing ready", reports(epoll, 0).is_empty());
    let start = millis();
    checks.that("a time limit", reports(epoll, 30).is_empty());
    checks.takes("a time limit", millis() - start, 30);
    let _ = write(end, b"ab");
    checks.that("ready", reports(epoll, -1) == [(input, 7)]);
    checks.that("still ready", reports(epoll, 0) == [(input, 7)]);
    checks.is("a list can be polled", ready(epoll).into(), IN.into());
    checks.is(
        "change",
        sys::epoll_ctl(epoll, MODIFY, output, input | EDGE, 8),
        0,
    );
    checks.that("new for the change", reports(epoll, 0) == [(input, 8)]);
    checks.that("but not twice", reports(epoll, 0).is_empty());
    let _ = write(end, b"c");
    checks.that("more data is new", reports(epoll, 0) == [(input, 8)]);
    let _ = sys::epoll_ctl(epoll, MODIFY, output, input | ONCE, 9);
    checks.that("once", reports(epoll, 0) == [(input, 9)]);
    let _ = write(end, b"d");
    checks.that("and never again", reports(epoll, 0).is_empty());
    let _ = sys::epoll_ctl(epoll, MODIFY, output, input, 10);
    checks.that("until it is changed", reports(epoll, 0) == [(input, 10)]);
    checks.is("remove", sys::epoll_ctl(epoll, DELETE, output, 0, 0), 0);
    checks.is("again", sys::epoll_ctl(epoll, DELETE, output, 0, 0), ENOENT);
    checks.that("not watched", reports(epoll, 0).is_empty());

    // A closed file leaves the list.
    let _ = sys::epoll_ctl(epoll, ADD, output, input, 11);
    let _ = sys::close(output);
    checks.that("a closed file", reports(epoll, 0).is_empty());
    let _ = sys::close(end);

    // Files that are added while somebody waits
    let ends = pair(STREAM);
    let counter = sys::eventfd(0, 0) as i32;
    let _ = sys::epoll_ctl(epoll, ADD, counter, input, 1);
    let child = spawn(|| {
        let _ = sleep(20);
        let _ = sys::epoll_ctl(epoll, ADD, ends[0], input, 2);
        let _ = sleep(20);
        let _ = write(ends[1], b"x");
        0
    });
    let start = millis();
    checks.that("added while waiting", reports(epoll, 2000) == [(input, 2)]);
    checks.takes("added while waiting", millis() - start, 40);
    let _ = wait(child, 0);
    let _ = write(counter, &1u64.to_le_bytes());
    let mut all = reports(epoll, 0);
    all.sort_unstable();
    checks.that("two at once", all == [(input, 1), (input, 2)]);
    let mut one = [EpollEvent::default()];
    let first = (sys::epoll_wait(epoll, &mut one, 0), one[0].data);
    let second = (sys::epoll_wait(epoll, &mut one, 0), one[0].data);
    checks.that(
        "one after the other",
        first.0 == 1 && second.0 == 1 && first.1 != second.1,
    );
    let _ = sys::close(ends[1]);
    let all = reports(epoll, 0);
    let hangup = all.iter().find(|(_, data)| *data == 2);
    checks.that(
        "the other end is closed",
        hangup.is_some_and(|(bits, _)| bits & 0x10 != 0),
    );
    checks.is("no room", sys::epoll_wait(epoll, &mut [], 0), EINVAL);
    checks.is(
        "a list in itself",
        sys::epoll_ctl(epoll, ADD, epoll, input, 0),
        EINVAL,
    );
    checks.is(
        "a wrong file",
        sys::epoll_ctl(epoll, ADD, 99, input, 0),
        EBADF,
    );
    checks.is(
        "no list",
        sys::epoll_ctl(counter, ADD, ends[0], input, 0),
        EINVAL,
    );
    let file = sys::open(c"/bin/ipc_check".as_ptr().cast(), 0, 0) as i32;
    checks.is(
        "a file on the disk",
        sys::epoll_ctl(epoll, ADD, file, input, 0),
        EPERM,
    );
    for fd in [file, ends[0], counter, epoll] {
        let _ = sys::close(fd);
    }
}

fn open(name: &str, flags: i32) -> isize {
    sys::open(cstr(name.as_bytes()).as_ptr(), flags, 0o600)
}

fn check_named_pipes(checks: &mut Checks) {
    // On the disk, and in memory.
    for name in ["/root/ipc-pipe", "/tmp/ipc-pipe"] {
        check_named_pipe(checks, name);
    }
}

fn check_named_pipe(checks: &mut Checks, name: &str) {
    const READ: i32 = 0;
    const WRITE: i32 = 1;
    const BOTH: i32 = 2;
    const SIGALRM: usize = 14;
    const DEVICE: u32 = 0o020000;
    let path = cstr(name.as_bytes());
    let make = |mode| sys::mknod(path.as_ptr(), mode);
    let _ = unlink(name);

    checks.is("mknod", make(sys::S_IFIFO | 0o600), 0);
    checks.is("the name is taken", make(sys::S_IFIFO | 0o600), EEXIST);
    checks.is("no devices", make(DEVICE | 0o600), EPERM);
    let mut stat = [0u8; 144];
    let _ = sys::stat(path.as_ptr(), stat.as_mut_ptr());
    let mode = u32::from_le_bytes([24, 25, 26, 27].map(|index| stat[index]));
    checks.is("its kind and mode", mode as isize, 0o010600);

    checks.is("no reader yet", open(name, WRITE | NONBLOCK), ENXIO);
    let reader = open(name, READ | NONBLOCK) as i32;
    checks.that("a reader does not have to wait", reader >= 0);
    checks.is("read without a writer", read(reader), 0);
    checks.is("nothing has ended", ready(reader).into(), 0);
    let writer = open(name, WRITE | NONBLOCK) as i32;
    checks.that("a writer", writer >= 0);
    checks.is("read before the data", read(reader), EAGAIN);
    let _ = write(writer, b"hello");
    checks.is("poll", ready(reader).into(), IN.into());
    checks.that("the data", gets(reader, b"hello"));
    let _ = sys::close(writer);
    checks.is(
        "the writer is gone",
        (ready(reader) & HUP).into(),
        HUP.into(),
    );
    checks.is("the end", read(reader), 0);
    let writer = open(name, WRITE) as i32;
    checks.is("another writer", read(reader), EAGAIN);
    let _ = sys::close(reader);
    let status = status_of(|| {
        let _ = write(writer, b"x");
        0
    });
    checks.is("no reader any more", status as isize, SIGPIPE as isize);
    let _ = sys::close(writer);

    // Each end waits for the other one.
    for (own, other) in [(READ, WRITE), (WRITE, READ)] {
        let child = spawn(|| {
            let _ = sleep(30);
            let end = open(name, other) as i32;
            // The other side is awake even if this one is closed at once.
            let _ = sys::close(end);
            0
        });
        let start = millis();
        let end = open(name, own) as i32;
        checks.that("open waits and succeeds", end >= 0);
        checks.takes("open waits", millis() - start, 30);
        let _ = sys::close(end);
        let _ = wait(child, 0);
    }

    // A signal ends the wait, and leaves nothing behind.
    extern "C" fn ignore(_signal: i32) {}
    let status = status_of(|| {
        let _ = sys::rt_sigaction(SIGALRM, ignore as *const () as usize);
        let _ = sys::setitimer(0, 20_000);
        i32::from(open(name, READ) != EINTR)
    });
    checks.is("a signal ends the wait", status as isize, 0);
    checks.is("no reader is left", open(name, WRITE | NONBLOCK), ENXIO);

    let both = open(name, BOTH) as i32;
    let _ = write(both, b"self");
    checks.that("open for both", gets(both, b"self"));

    // The pipe stays when its name is gone, and a new one is another pipe.
    let _ = write(both, b"old");
    checks.is("remove the name", unlink(name), 0);
    let _ = make(sys::S_IFIFO | 0o600);
    checks.is("a new pipe", open(name, WRITE | NONBLOCK), ENXIO);
    checks.that("the old pipe", gets(both, b"old"));
    let _ = sys::close(both);

    // Nobody without permission.
    let status = status_of(|| {
        let _ = sys::setuid(1000);
        i32::from(open(name, READ | NONBLOCK) != EACCES)
    });
    checks.is("permissions", status as isize, 0);

    // Many writers that come and go, faster than the reader looks.
    const ROUNDS: i32 = 200;
    let child = spawn(|| {
        for round in 0..ROUNDS {
            let end = open(name, WRITE) as i32;
            let _ = write(end, &round.to_le_bytes());
            let _ = sys::close(end);
        }
        0
    });
    let mut bytes = 0;
    let end = open(name, READ) as i32;
    while bytes < ROUNDS as isize * 4 {
        match read(end) {
            0 => drop(sys::sched_yield()),
            count if count < 0 => break,
            count => bytes += count,
        }
    }
    let _ = sys::close(end);
    checks.is("all data arrives", bytes, ROUNDS as isize * 4);
    let _ = wait(child, 0);
    let _ = unlink(name);
}

const TRY_LOCK: i32 = 6;
const WAIT_LOCK: i32 = 7;
const TRY_SHARED_LOCK: i32 = 37;
const READ_LOCK: i16 = 0;
const WRITE_LOCK: i16 = 1;
const UNLOCK: i16 = 2;

fn lock(fd: i32, command: i32, kind: i16, start: i64, len: i64) -> isize {
    let mut lock = sys::Flock {
        kind,
        start,
        len,
        ..Default::default()
    };
    sys::fcntl_lock(fd, command, &mut lock)
}

/// What another process finds when it looks for a lock that is in the way of writing.
fn other_finds(fd: i32, start: i64, len: i64) -> (i16, i64, i64, bool) {
    const GET_LOCK: i32 = 5;
    let own = sys::getpid() as i32;
    let ends = pipe();
    let child = spawn(|| {
        let mut lock = sys::Flock {
            kind: WRITE_LOCK,
            start,
            len,
            ..Default::default()
        };
        let _ = sys::fcntl_lock(fd, GET_LOCK, &mut lock);
        for value in [
            i64::from(lock.kind),
            lock.start,
            lock.len,
            i64::from(lock.pid == own),
        ] {
            let _ = write(ends[1], &value.to_le_bytes());
        }
        0
    });
    let values = [(); 4].map(|()| {
        let mut value = [0; 8];
        let _ = sys::read(ends[0], &mut value);
        i64::from_le_bytes(value)
    });
    let _ = wait(child, 0);
    close(ends);
    (values[0] as i16, values[1], values[2], values[3] == 1)
}

fn check_record_locks(checks: &mut Checks) {
    const CREATE_BOTH: i32 = 0o102;
    let name = "/root/ipc-locks";
    let file = open(name, CREATE_BOTH) as i32;
    let _ = write(file, &[0; 100]);
    // The result of a try in another process, as its exit code.
    let other = |command, kind, start, len| {
        let status = status_of(|| -lock(file, command, kind, start, len) as i32);
        -((status >> 8) as isize)
    };

    checks.is("lock", lock(file, TRY_LOCK, WRITE_LOCK, 10, 20), 0);
    checks.is("again", lock(file, TRY_LOCK, WRITE_LOCK, 10, 20), 0);
    checks.is("taken", other(TRY_LOCK, WRITE_LOCK, 0, 100), EAGAIN);
    checks.is("before it", other(TRY_LOCK, WRITE_LOCK, 0, 10), 0);
    checks.is("after it", other(TRY_LOCK, WRITE_LOCK, 30, 0), 0);
    checks.is("its last byte", other(TRY_LOCK, READ_LOCK, 29, 1), EAGAIN);
    checks.that(
        "who has it",
        other_finds(file, 0, 0) == (WRITE_LOCK, 10, 20, true),
    );
    checks.is("a hole in it", lock(file, TRY_LOCK, UNLOCK, 15, 5), 0);
    checks.is("the hole", other(TRY_LOCK, WRITE_LOCK, 15, 5), 0);
    checks.that(
        "the rest",
        other_finds(file, 16, 0) == (WRITE_LOCK, 20, 10, true),
    );
    checks.is("for reading", lock(file, TRY_LOCK, READ_LOCK, 0, 0), 0);
    checks.is("read together", other(TRY_LOCK, READ_LOCK, 0, 0), 0);
    checks.is("not write", other(TRY_LOCK, WRITE_LOCK, 99, 1), EAGAIN);
    checks.that(
        "the whole file",
        other_finds(file, 50, 1) == (READ_LOCK, 0, 0, true),
    );

    // Closing any descriptor of the file gives up all locks in it.
    let second = open(name, 0) as i32;
    let _ = sys::close(second);
    checks.is("closing another one", other(TRY_LOCK, WRITE_LOCK, 0, 0), 0);
    let _ = lock(file, TRY_LOCK, WRITE_LOCK, 0, 0);
    let copy = sys::dup(file) as i32;
    let _ = sys::dup2(0, copy);
    checks.is("replacing one", other(TRY_LOCK, WRITE_LOCK, 0, 0), 0);
    let _ = sys::close(copy);

    // Positions from the end, and errors
    let mut end = sys::Flock {
        kind: WRITE_LOCK,
        whence: 2,
        start: -10,
        len: -5,
        pid: 0,
    };
    checks.is(
        "before the end",
        sys::fcntl_lock(file, TRY_LOCK, &mut end),
        0,
    );
    checks.that(
        "a negative length",
        other_finds(file, 0, 0) == (WRITE_LOCK, 85, 5, true),
    );
    checks.is("before 0", lock(file, TRY_LOCK, READ_LOCK, -1, 1), EINVAL);
    checks.is("a wrong kind", lock(file, TRY_LOCK, 7, 0, 1), EINVAL);
    checks.is("a wrong address", sys::fcntl(file, TRY_LOCK, 8), EFAULT);
    let reader = open(name, 0) as i32;
    checks.is(
        "only to read",
        lock(reader, TRY_LOCK, WRITE_LOCK, 0, 1),
        EBADF,
    );
    let _ = sys::close(reader);

    // Waiting
    let _ = lock(file, TRY_LOCK, WRITE_LOCK, 0, 1);
    let child = spawn(|| {
        let start = millis();
        let result = lock(file, WAIT_LOCK, WRITE_LOCK, 0, 1);
        i32::from(result != 0 || millis() - start < 25)
    });
    let _ = sleep(40);
    let _ = lock(file, TRY_LOCK, UNLOCK, 0, 0);
    checks.is("wait for a lock", wait(child, 0).1 as isize, 0);
    checks.is(
        "freed by the end",
        lock(file, TRY_LOCK, WRITE_LOCK, 0, 1),
        0,
    );

    // Each has what the other one wants.
    let child = spawn(|| {
        let _ = lock(file, WAIT_LOCK, WRITE_LOCK, 1, 1);
        i32::from(lock(file, WAIT_LOCK, WRITE_LOCK, 0, 1) != 0)
    });
    let _ = sleep(30);
    checks.is(
        "waiting for each other",
        lock(file, WAIT_LOCK, WRITE_LOCK, 1, 1),
        EDEADLK,
    );
    let _ = lock(file, TRY_LOCK, UNLOCK, 0, 0);
    checks.is("the other goes on", wait(child, 0).1 as isize, 0);

    // Locks of an open file, which `fork` shares
    let first = open(name, 2) as i32;
    let second = open(name, 2) as i32;
    checks.is("shared", lock(first, TRY_SHARED_LOCK, WRITE_LOCK, 0, 0), 0);
    checks.is(
        "another open file",
        lock(second, TRY_SHARED_LOCK, WRITE_LOCK, 0, 0),
        EAGAIN,
    );
    let status = status_of(|| {
        let result = lock(first, TRY_SHARED_LOCK, WRITE_LOCK, 0, 0);
        let _ = sys::close(first);
        i32::from(result != 0)
    });
    checks.is("the same in a child", status as isize, 0);
    checks.is(
        "it stays",
        lock(second, TRY_SHARED_LOCK, WRITE_LOCK, 0, 0),
        EAGAIN,
    );
    let _ = sys::close(first);
    checks.is(
        "until the last one closes it",
        lock(second, TRY_SHARED_LOCK, WRITE_LOCK, 0, 0),
        0,
    );
    let _ = sys::close(second);

    // Many processes count in one file, each in several places.
    const PROCESSES: usize = 4;
    const ROUNDS: usize = 100;
    let _ = sys::pwrite64(file, &[0; 16], 0);
    let children = [(); PROCESSES].map(|()| {
        spawn(|| {
            for round in 0..ROUNDS {
                let at = (round % 2 * 8) as i64;
                if lock(file, WAIT_LOCK, WRITE_LOCK, at, 8) != 0 {
                    return 1;
                }
                let mut value = [0; 8];
                let _ = sys::pread64(file, &mut value, at);
                let value = u64::from_le_bytes(value) + 1;
                let _ = sys::sched_yield();
                let _ = sys::pwrite64(file, &value.to_le_bytes(), at);
                let _ = lock(file, WAIT_LOCK, UNLOCK, at, 8);
            }
            0
        })
    });
    let is_ok = children.map(|child| wait(child, 0).1) == [0; PROCESSES];
    let mut values = [0; 16];
    let _ = sys::pread64(file, &mut values, 0);
    let half = (PROCESSES * ROUNDS / 2) as u64;
    checks.that(
        "no count is lost",
        is_ok && values[..8] == half.to_le_bytes() && values[8..] == half.to_le_bytes(),
    );
    let _ = sys::close(file);
    let _ = unlink(name);
}

fn check_streams(checks: &mut Checks) {
    let ends = pair(STREAM);
    let [a, b] = ends;
    checks.is("a new socket", ready(a).into(), OUT.into());
    checks.is("write", write(a, b"hello "), 6);
    let _ = write(a, b"world");
    checks.is("poll", ready(b).into(), (IN | OUT).into());
    let mut data = [0; 64];
    checks.is("peek", sys::recvfrom(b, &mut data, PEEK), 11);
    checks.that("a stream has no borders", gets(b, b"hello world"));
    checks.is("nothing left", receive(b, DONTWAIT), EAGAIN);
    let _ = write(b, b"back");
    checks.that("the other direction", gets(a, b"back"));

    let child = spawn(|| {
        for part in [b"ab", b"cd", b"ef"] {
            let _ = sleep(10);
            let _ = write(b, part);
        }
        0
    });
    let mut data = [0; 6];
    checks.is("wait for all", sys::recvfrom(a, &mut data, WAITALL), 6);
    checks.that("wait for all", &data == b"abcdef");
    let _ = wait(child, 0);

    // More than fits, with a reader that is slower.
    const SIZE: usize = 1024 * 1024;
    let child = spawn(|| {
        let _ = sys::close(a);
        let mut buffer = vec![0; 10_007];
        let mut sum = 0usize;
        loop {
            match sys::read(b, &mut buffer) {
                0 => break,
                len if len < 0 => return 1,
                len => {
                    for byte in &buffer[..len as usize] {
                        if *byte != (sum % 251) as u8 {
                            return 2;
                        }
                        sum += 1;
                    }
                }
            }
        }
        i32::from(sum != SIZE) * 3
    });
    let data: Vec<u8> = (0..SIZE).map(|index| (index % 251) as u8).collect();
    checks.is("write a lot", write(a, &data), SIZE as isize);
    let _ = sys::shutdown(a, 1);
    checks.is("everything arrives", wait(child, 0).1 as isize, 0);
    checks.is(
        "write after shutdown",
        sys::sendto(a, b"x", NOSIGNAL),
        EPIPE,
    );
    close(ends);

    let ends = pair(STREAM);
    let [a, b] = ends;
    let _ = sys::fcntl(a, 4, NONBLOCK as isize);
    let mut total = 0;
    let last = loop {
        match write(a, &data[..60_000]) {
            count if count < 0 => break count,
            count => total += count,
        }
    };
    checks.that(
        &format!("a full socket ({total} bytes, then {last})"),
        last == EAGAIN && (100_000..300_000).contains(&total),
    );
    checks.is("is not ready", ready(a).into(), 0);
    let _ = write(b, b"last words");
    let _ = sys::close(b);
    checks.that("hangup", ready(a) & (IN | HUP) == IN | HUP);
    checks.that("the last data", gets(a, b"last words"));
    checks.is("end", read(a), 0);
    checks.is("nobody reads", sys::sendto(a, b"x", NOSIGNAL), EPIPE);
    let status = status_of(|| write(a, b"x") as i32);
    checks.is("a signal", status as isize, SIGPIPE as isize);
    let _ = sys::close(a);

    let ends = pair(PACKETS);
    let [a, b] = ends;
    let _ = write(a, b"one");
    let _ = write(a, b"");
    let _ = write(a, b"three");
    checks.that("packets stay apart", gets(b, b"one"));
    checks.is("an empty one", read(b), 0);
    let mut small = [0; 2];
    checks.is(
        "the full length",
        sys::recvfrom(b, &mut small, TRUNCATED),
        5,
    );
    checks.is("the rest is lost", receive(b, DONTWAIT), EAGAIN);
    checks.is("too long", write(a, &data[..300_000]), EMSGSIZE);
    close(ends);
}

const NAME: &str = "/tmp/ipc-check.socket";

fn connected(kind: i32, name: &[u8]) -> (i32, isize) {
    let fd = socket(AF_UNIX, kind);
    (fd, sys::connect_unix(fd, name))
}

fn check_names(checks: &mut Checks) {
    let name = NAME.as_bytes();
    let _ = unlink(NAME);
    let listener = socket(AF_UNIX, STREAM);
    checks.is("nobody there", sys::connect_unix(listener, name), ENOENT);
    checks.is("listen without a name", sys::listen(listener, 2), EINVAL);
    checks.is("bind", sys::bind_unix(listener, name), 0);
    checks.is(
        "a second name",
        sys::bind_unix(listener, b"\0other"),
        EINVAL,
    );
    let (other, refused) = connected(STREAM, name);
    checks.is("nobody listens", refused, ECONNREFUSED);
    checks.is("the name is taken", sys::bind_unix(other, name), EADDRINUSE);
    let _ = sys::close(other);
    checks.is("accept without listen", sys::accept4(listener, 0), EINVAL);
    checks.is("listen", sys::listen(listener, 2), 0);
    checks.is("not ready", ready(listener).into(), 0);
    checks.is(
        "write to a listener",
        sys::sendto(listener, b"x", NOSIGNAL),
        ENOTCONN,
    );

    let (client, result) = connected(STREAM, name);
    checks.is("connect", result, 0);
    checks.is("again", sys::connect_unix(client, name), EISCONN);
    checks.is("ready", ready(listener).into(), IN.into());
    let _ = write(client, b"early");
    let server = sys::accept4(listener, CLOEXEC | NONBLOCK) as i32;
    checks.is("flags of accept4", descriptor_flags(server), 1);
    checks.is(
        "flags of accept4",
        status_flags(server),
        (NONBLOCK | 2) as isize,
    );
    checks.that("data from before", gets(server, b"early"));
    let mut address = [0; 110];
    let (result, len) = sys::read_address(sys::NR_GETSOCKNAME, server, &mut address);
    checks.that(
        "getsockname",
        result == 0 && address[..len] == sys::unix_address(name)[..],
    );
    let (result, len) = sys::read_address(sys::NR_GETPEERNAME, client, &mut address);
    checks.that("getpeername", result == 0 && len == name.len() + 3);
    let (result, len) = sys::read_address(sys::NR_GETPEERNAME, server, &mut address);
    checks.that("a peer without a name", result == 0 && len == 2);
    checks.is(
        "of nobody",
        sys::read_address(sys::NR_GETPEERNAME, listener, &mut address).0,
        ENOTCONN,
    );
    let mut peer = [0i32; 3];
    let mut len = 12;
    let _ = sys::getsockopt(server, 1, 17, peer.as_mut_ptr().cast(), &mut len);
    checks.that(
        "who connected",
        peer[0] == sys::getpid() as i32 && peer[1] == sys::getuid() as i32,
    );
    let _ = sys::close(server);
    let _ = sys::close(client);

    // Two may wait. The third gets in when there is room.
    let waiting = [connected(STREAM, name), connected(STREAM, name)];
    checks.that(
        "two may wait",
        waiting.iter().all(|(_, result)| *result == 0),
    );
    let third = sys::socket(AF_UNIX, STREAM | NONBLOCK, 0) as i32;
    checks.is("not a third", sys::connect_unix(third, name), EAGAIN);
    let _ = sys::close(third);
    let child = spawn(|| {
        let (fd, result) = connected(STREAM, name);
        i32::from(!(result == 0 && gets(fd, b"hi")))
    });
    let _ = sleep(20);
    for (fd, _) in waiting {
        let server = sys::accept(listener, ptr::null_mut(), ptr::null_mut()) as i32;
        let _ = sys::close(server);
        checks.is("closed at once", read(fd), 0);
        let _ = sys::close(fd);
    }
    let server = sys::accept4(listener, 0) as i32;
    let _ = write(server, b"hi");
    checks.is("the third", wait(child, 0).1 as isize, 0);
    let _ = sys::close(server);

    let (client, _) = connected(STREAM, name);
    let (packets, result) = connected(PACKETS, name);
    checks.is("another type", result, EPROTOTYPE);
    let _ = sys::close(packets);
    let _ = sys::close(listener);
    checks.is("the listener has gone", read(client), 0);
    let _ = sys::close(client);
    let (client, result) = connected(STREAM, name);
    checks.is("only its name is left", result, ECONNREFUSED);
    let _ = sys::close(client);
    checks.is("unlink", unlink(NAME), 0);

    if sys::getuid() == 0 {
        let listener = socket(AF_UNIX, STREAM);
        let _ = sys::bind_unix(listener, name);
        let _ = sys::listen(listener, 1);
        let _ = sys::chmod(cstr(name).as_ptr(), 0o600);
        let status = status_of(|| {
            let _ = sys::setuid(1000);
            i32::from(connected(STREAM, name).1 != EACCES)
        });
        checks.is("a name for root only", status as isize, 0);
        let _ = sys::close(listener);
        let _ = unlink(NAME);
    }

    // Names outside of the tree
    let first = socket(AF_UNIX, STREAM);
    checks.is("an abstract name", sys::bind_unix(first, b"\0ipc-check"), 0);
    let _ = sys::listen(first, 1);
    let second = socket(AF_UNIX, STREAM);
    checks.is("taken", sys::bind_unix(second, b"\0ipc-check"), EADDRINUSE);
    checks.is("connect", sys::connect_unix(second, b"\0ipc-check"), 0);
    let _ = sys::close(first);
    let _ = sys::close(second);
    let (fd, result) = connected(STREAM, b"\0ipc-check");
    checks.is("it goes with the socket", result, ECONNREFUSED);
    let _ = sys::close(fd);
}

fn check_datagrams(checks: &mut Checks) {
    let (server, client) = (socket(AF_UNIX, DATAGRAM), socket(AF_UNIX, DATAGRAM));
    let _ = sys::bind_unix(server, b"\0ipc-server");
    checks.is("without a target", write(client, b"x"), EDESTADDRREQ);
    checks.is("listen", sys::listen(server, 1), EOPNOTSUPP);
    checks.is(
        "sendto",
        sys::send_to_unix(client, b"first", b"\0ipc-server"),
        5,
    );
    let _ = sys::bind_unix(client, b"\0ipc-client");
    checks.is(
        "an empty one",
        sys::send_to_unix(client, b"", b"\0ipc-server"),
        0,
    );
    let (mut data, mut address) = ([0; 64], [0; 110]);
    let (len, from) = sys::receive_from(server, &mut data, 0, &mut address);
    checks.that(
        "without a sender",
        &data[..len as usize] == b"first" && from == 2,
    );
    let (len, from) = sys::receive_from(server, &mut data, 0, &mut address);
    checks.that(
        "from the client",
        len == 0 && &address[2..from] == b"\0ipc-client",
    );
    checks.is("connect", sys::connect_unix(client, b"\0ipc-server"), 0);
    checks.is("write", write(client, b"second"), 6);
    checks.that("read", gets(server, b"second"));
    let third = socket(AF_UNIX, DATAGRAM);
    checks.is(
        "only from the other end",
        sys::send_to_unix(third, b"x", b"\0ipc-client"),
        EPERM,
    );
    let _ = sys::close(third);
    let _ = sys::fcntl(client, 4, NONBLOCK as isize);
    let mut count = 0;
    while write(client, b"") == 0 && count < 10_000 {
        count += 1;
    }
    checks.that(
        &format!("a full queue ({count})"),
        (100..10_000).contains(&count),
    );
    checks.is("is not ready", ready(client).into(), 0);
    let _ = sys::close(server);
    checks.is("nobody reads", write(client, b"x"), ECONNREFUSED);
    let _ = sys::close(client);
}

fn check_passing(checks: &mut Checks) {
    let [a, b] = pair(STREAM);
    let [output, input] = pipe();
    checks.is("send a file", sys::send_files(a, b"take", &[input], 0), 4);
    let _ = sys::close(input);
    checks.is("it stays open on the way", receive(output, 0), ENOTSOCK);
    let mut data = [0; 64];
    let (len, files, flags) = sys::receive_files(b, &mut data, 4, 0x4000_0000);
    checks.that("receive it", len == 4 && files.len() == 1 && flags == 0);
    let received = files.first().copied().unwrap_or(-1);
    checks.is("close on exec", descriptor_flags(received), 1);
    let _ = write(received, b"through");
    checks.that("it is the same pipe", gets(output, b"through"));
    let _ = sys::close(received);
    checks.is("and now closed", read(output), 0);
    let _ = sys::close(output);

    // Data and files in their order
    let _ = write(a, b"before");
    let _ = sys::send_files(a, b"with", &[1, 2], 0);
    let _ = write(a, b"after");
    let (len, files, _) = sys::receive_files(b, &mut data, 4, 0);
    checks.that("data from before", len == 6 && files.is_empty());
    let (len, files, _) = sys::receive_files(b, &mut data, 4, 0);
    checks.that("two files", len == 4 && files.len() == 2);
    for file in files {
        let _ = sys::close(file);
    }
    checks.that("data from after", gets(b, b"after"));
    let _ = sys::send_files(a, b"x", &[1, 2], 0);
    let (_, files, flags) = sys::receive_files(b, &mut data, 1, 0);
    checks.that(
        "too little room",
        files.len() == 1 && flags & CONTROL_TRUNCATED != 0,
    );
    for file in files {
        let _ = sys::close(file);
    }
    checks.is("a wrong file", sys::send_files(a, b"x", &[99], 0), EBADF);

    // Sockets that would keep themselves open
    checks.is(
        "a socket in itself",
        sys::send_files(a, b"x", &[b], 0),
        ETOOMANYREFS,
    );
    let [c, d] = pair(STREAM);
    checks.is("a socket in another", sys::send_files(a, b"x", &[d], 0), 1);
    checks.is("and back", sys::send_files(c, b"x", &[b], 0), ETOOMANYREFS);
    checks.is(
        "the first end is fine",
        sys::send_files(c, b"x", &[a], 0),
        1,
    );
    close([a, b]);
    close([c, d]);

    // Sockets in sockets, all closed at once
    let status = status_of(|| {
        let mut last = pair(STREAM);
        for _ in 0..500 {
            let next = pair(STREAM);
            if sys::send_files(next[0], b"x", &last, 0) != 1 {
                return 1;
            }
            close(last);
            last = next;
        }
        close(last);
        0
    });
    checks.is("a long chain", status as isize, 0);
}

fn set_option(fd: i32, level: i32, name: i32, value: &[u8]) -> isize {
    let value = (value.as_ptr() as usize, value.len());
    // SAFETY: the kernel only reads the value.
    unsafe {
        sys::syscall5(
            54,
            fd as usize,
            level as usize,
            name as usize,
            value.0,
            value.1,
        )
    }
}

fn option(fd: i32, level: i32, name: i32) -> Option<i32> {
    let mut value = [0; 4];
    let mut len = 4u32;
    // SAFETY: both places are as large as the kernel expects.
    let result = unsafe {
        sys::syscall5(
            55,
            fd as usize,
            level as usize,
            name as usize,
            value.as_mut_ptr() as usize,
            &raw mut len as usize,
        )
    };
    (result == 0 && len == 4).then(|| i32::from_le_bytes(value))
}

/// Options of sockets, and what they change.
/// Messages that come with who has sent them.
fn check_senders(checks: &mut Checks) {
    const PASSCRED: i32 = 16;
    const ROOM: usize = 3;
    let own = [sys::getpid() as i32, 0, 0];
    let on = 1i32.to_le_bytes();
    let mut data = [0; 64];
    for kind in [STREAM, DATAGRAM, PACKETS] {
        let [a, b] = pair(kind);
        checks.that("nobody asked", option(b, 1, PASSCRED) == Some(0));
        checks.is("a plain one", write(a, b"plain"), 5);
        let (_, found, flags) = sys::receive_files(b, &mut data, ROOM, 0);
        checks.that("says nothing", found.is_empty() && flags == 0);
        checks.is("SO_PASSCRED", set_option(b, 1, PASSCRED, &on), 0);
        checks.that("is on", option(b, 1, PASSCRED) == Some(1));
        let _ = write(a, b"mine");
        let (len, found, flags) = sys::receive_files(b, &mut data, ROOM, PEEK);
        checks.that("peek at the sender", (len, flags) == (4, 0) && found == own);
        let (_, found, flags) = sys::receive_files(b, &mut data, 1, PEEK);
        checks.that(
            "no room for it",
            found.is_empty() && flags & CONTROL_TRUNCATED != 0,
        );
        // The data of a child does not mix with that before.
        let child = spawn(|| {
            let _ = sys::setgid(7);
            let _ = sys::setuid(1000);
            let own = sys::getpid() as i32;
            let refused = [[1, 1000, 7], [own, 0, 7], [own, 1000, 0]];
            let is_refused = refused
                .iter()
                .all(|who| sys::send_as(a, b"false", *who) == EPERM);
            let is_sent = sys::send_as(a, b"child", [own, 1000, 7]) == 5;
            i32::from(!is_refused || !is_sent)
        });
        checks.is("only what is true", wait(child, 0).1 as isize, 0);
        let (len, found, _) = sys::receive_files(b, &mut data, ROOM, 0);
        checks.that("the first one", len == 4 && found == own);
        let (len, found, _) = sys::receive_files(b, &mut data, ROOM, 0);
        checks.that("the child", len == 5 && found == [child as i32, 1000, 7]);
        checks.is("root may say more", sys::send_as(a, b"x", [1, 5, 6]), 1);
        let (_, found, _) = sys::receive_files(b, &mut data, ROOM, 0);
        checks.that("and is believed", found == [1, 5, 6]);
        // The sender comes before the files.
        let _ = sys::send_files(a, b"file", &[a], 0);
        let (_, found, ..) = sys::receive_control(b, &mut data, 9, 0);
        let is_right = found.len() == 9 && found[..3] == own && found[6..8] == [1, 1];
        checks.that("with a file", is_right);
        close([a, b]);
        let _ = sys::close(found.last().copied().unwrap_or(-1));
    }
    let internet = socket(AF_INET, STREAM);
    let result = set_option(internet, 1, PASSCRED, &on);
    checks.is("not on the internet", result, EOPNOTSUPP);
    let _ = sys::close(internet);
}

/// How much one can read, with `FIONREAD`, and flags that change nothing.
fn check_amounts(checks: &mut Checks) {
    let count = |fd: i32| {
        let mut count = [0u8; 4];
        match sys::ioctl(fd, 0x541b, count.as_mut_ptr() as usize) {
            0 => i32::from_le_bytes(count) as isize,
            err => err,
        }
    };
    for (kind, expected) in [(STREAM, 5), (DATAGRAM, 2), (PACKETS, 2)] {
        let [a, b] = pair(kind);
        checks.is("nothing to read", count(b), 0);
        let _ = write(a, b"ab");
        let _ = write(a, b"cde");
        checks.is("what waits", count(b), expected);
        close([a, b]);
    }
    let [output, input] = pipe();
    let _ = write(input, b"four");
    checks.is("in a pipe", count(output), 4);
    close([output, input]);
    let file = open("/bin/ipc_check", 0) as i32;
    let all = count(file);
    let _ = sys::read(file, &mut [0; 100]);
    checks.that("in a file", all > 100 && count(file) == all - 100);
    let _ = sys::close(file);

    let receiver = socket(AF_INET, DATAGRAM);
    let _ = sys::bind(receiver, &local(18_207));
    let sender = socket(AF_INET, DATAGRAM);
    let _ = sys::connect(sender, &local(18_207));
    let _ = write(sender, b"message");
    checks.is("on the internet", count(receiver), 7);
    close([receiver, sender]);

    let [a, b] = pair(STREAM);
    for flag in [0x4, 0x80, 0x800, 0x8000, 0x4000_0000] {
        checks.is("a hint", sys::send_files(a, b"x", &[], flag), 1);
    }
    checks.is("urgent data", sys::send_files(a, b"x", &[], 1), EOPNOTSUPP);
    checks.is("no errors wait", receive(b, 0x2000), EAGAIN);
    close([a, b]);
}

fn check_options(checks: &mut Checks) {
    const ENOPROTOOPT: isize = -92;
    let port = 18_203;
    let bind = |shares: bool| {
        let fd = socket(AF_INET, STREAM);
        if shares {
            let _ = set_option(fd, 1, 2, &1i32.to_le_bytes());
        }
        (fd, sys::bind(fd, &local(port)))
    };
    let (listener, result) = bind(true);
    checks.is("bind", result, 0);
    let _ = sys::listen(listener, 1);
    let client = socket(AF_INET, STREAM);
    let _ = sys::connect(client, &local(port));
    let server = sys::accept4(listener, 0) as i32;
    // One that does not linger is gone at once, and the other side hears of it.
    let hasty = socket(AF_INET, STREAM);
    let _ = sys::connect(hasty, &local(port));
    let other = sys::accept4(listener, 0) as i32;
    let value = [1i32, 0].map(i32::to_le_bytes);
    let result = set_option(hasty, 1, 13, value.as_flattened());
    checks.is("SO_LINGER", result, 0);
    checks.is("is too short", set_option(hasty, 1, 13, &[1; 4]), EINVAL);
    let _ = sys::close(hasty);
    checks.is("resets the connection", read(other), ECONNRESET);
    let _ = sys::close(other);

    // The side that closes first waits for late packets.
    for fd in [listener, server, client] {
        let _ = sys::close(fd);
    }
    let (alone, result) = bind(false);
    checks.is("in use by an old connection", result, -98);
    let (sharing, result) = bind(true);
    checks.is("unless it may share", result, 0);
    let _ = sys::close(alone);

    checks.that("the kind", option(sharing, 1, 3) == Some(1));
    let time: Vec<u8> = [0u64, 30_000]
        .iter()
        .flat_map(|part| part.to_le_bytes())
        .collect();
    let datagrams = socket(AF_INET, DATAGRAM);
    let _ = sys::bind(datagrams, &local(port));
    checks.is("SO_RCVTIMEO", set_option(datagrams, 1, 20, &time), 0);
    let start = millis();
    checks.is("nothing comes", sys::read(datagrams, &mut [0; 9]), -11);
    checks.takes("after that time", millis() - start, 30);
    checks.is(
        "TCP_NODELAY",
        set_option(sharing, 6, 1, &1i32.to_le_bytes()),
        0,
    );
    checks.is(
        "not for datagrams",
        set_option(datagrams, 6, 1, &1i32.to_le_bytes()),
        -95,
    );
    for (level, name, usual, title) in [
        (1, 9, 0, "SO_KEEPALIVE"),
        (1, 6, 0, "SO_BROADCAST"),
        (6, 4, 7200, "TCP_KEEPIDLE"),
        (6, 5, 75, "TCP_KEEPINTVL"),
        (6, 6, 9, "TCP_KEEPCNT"),
    ] {
        let before = option(sharing, level, name);
        let _ = set_option(sharing, level, name, &1i32.to_le_bytes());
        let after = option(sharing, level, name);
        checks.that(title, (before, after) == (Some(usual), Some(1)));
    }
    let quick = set_option(sharing, 6, 12, &0i32.to_le_bytes());
    checks.is("TCP_QUICKACK", quick, 0);
    checks.that("is remembered", option(sharing, 6, 12) == Some(0));
    checks.is("too short", set_option(sharing, 1, 2, &[1]), EINVAL);
    checks.is(
        "no such option",
        set_option(sharing, 1, 999, &[0; 4]),
        ENOPROTOOPT,
    );
    close([sharing, datagrams]);
}

/// Sockets of one user that share a port, with `SO_REUSEPORT`.
fn check_teams(checks: &mut Checks) {
    let port = 18_204;
    let member = |kind| {
        let fd = socket(AF_INET, kind);
        let _ = set_option(fd, 1, 15, &1i32.to_le_bytes());
        fd
    };
    let team = [member(STREAM), member(STREAM)];
    checks.that("SO_REUSEPORT", option(team[0], 1, 15) == Some(1));
    for fd in team {
        checks.is("a team shares a port", sys::bind(fd, &local(port)), 0);
    }
    for fd in team {
        checks.is("and all listen", sys::listen(fd, 64), 0);
    }
    let alone = socket(AF_INET, STREAM);
    let result = sys::bind(alone, &local(port));
    checks.is("others may not", result, EADDRINUSE);
    let _ = sys::close(alone);
    let stranger = status_of(|| {
        let _ = sys::setresuid(1234, 1234, 1234);
        let fd = member(STREAM);
        (sys::bind(fd, &local(port)) != EADDRINUSE).into()
    });
    checks.is("nor other users", stranger as isize, 0);
    let clients: Vec<i32> = (0..32)
        .map(|_| {
            let client = socket(AF_INET, STREAM);
            let _ = sys::connect(client, &local(port));
            client
        })
        .collect();
    let counts = team.map(|fd| {
        let mut count = 0;
        while ready(fd) != 0 {
            let _ = sys::close(sys::accept4(fd, 0) as i32);
            count += 1;
        }
        count
    });
    checks.that(
        &format!("both get connections ({counts:?})"),
        counts.iter().sum::<i32>() == 32 && counts.iter().all(|count| *count > 0),
    );
    clients.into_iter().chain(team).for_each(|fd| {
        let _ = sys::close(fd);
    });
    let team = [member(DATAGRAM), member(DATAGRAM)];
    for fd in team {
        checks.is("datagrams, too", sys::bind(fd, &local(port)), 0);
    }
    close(team);
}

fn check_internet(checks: &mut Checks) {
    let listeners = [18_201, 18_202].map(|port| {
        let fd = socket(AF_INET, STREAM);
        // Connections of the last run may still wait for late packets.
        checks.is("SO_REUSEADDR", set_option(fd, 1, 2, &1i32.to_le_bytes()), 0);
        checks.that("is on", option(fd, 1, 2) == Some(1));
        checks.is("bind", sys::bind(fd, &local(port)), 0);
        checks.is("listen", sys::listen(fd, 4), 0);
        fd
    });
    let clients = [18_202, 18_201].map(|port| {
        let fd = socket(AF_INET, STREAM);
        checks.is("connect", sys::connect(fd, &local(port)), 0);
        fd
    });
    let servers = listeners.map(|fd| sys::accept4(fd, 0) as i32);
    let _ = write(clients[1], b"first");
    let _ = write(clients[0], b"second");
    checks.that("each listener gets its own", gets(servers[0], b"first"));
    checks.that("each listener gets its own", gets(servers[1], b"second"));
    checks.is("peek", receive(servers[0], PEEK | DONTWAIT), EAGAIN);

    // A socket that a child also has stays open.
    let status = status_of(|| write(clients[1], b"child") as i32);
    checks.is("a child writes", status as isize, exited(5) as isize);
    let copy = sys::dup(clients[1]) as i32;
    let _ = sys::close(clients[1]);
    let _ = write(copy, b"+copy");
    let mut data = [0; 10];
    checks.is(
        "both arrive",
        sys::recvfrom(servers[0], &mut data, WAITALL),
        10,
    );
    checks.that("both arrive", &data == b"child+copy");
    let _ = sys::close(copy);
    checks.is("the last one closes it", read(servers[0]), 0);
    let refused = socket(AF_INET, STREAM);
    checks.is(
        "nobody listens",
        sys::connect(refused, &local(18_203)),
        ECONNREFUSED,
    );
    checks.is(
        "the error is over",
        sys::sendto(refused, b"x", NOSIGNAL),
        EPIPE,
    );
    let fresh = socket(AF_INET, STREAM);
    checks.is("not connected", receive(fresh, 0), ENOTCONN);
    let _ = sys::close(fresh);
    for fd in listeners
        .into_iter()
        .chain(servers)
        .chain([clients[0], refused])
    {
        let _ = sys::close(fd);
    }
    checks.is("another family", sys::socket(77, STREAM, 0), EAFNOSUPPORT);
    checks.is(
        "another type",
        sys::socket(AF_INET, PACKETS, 0),
        EPROTONOSUPPORT,
    );
}

/// Many programs that use sockets at the same time, some of which are killed.
fn check_load(checks: &mut Checks) {
    const ROUNDS: usize = 40;
    let name = b"\0ipc-load";
    let listener = socket(AF_UNIX, STREAM);
    let _ = sys::bind_unix(listener, name);
    let _ = sys::listen(listener, 8);
    let server = spawn(|| {
        loop {
            let fd = sys::accept4(listener, 0) as i32;
            if fd < 0 {
                return 1;
            }
            // Its child answers.
            if sys::fork() == 0 {
                let mut data = [0; 512];
                loop {
                    let len = sys::read(fd, &mut data);
                    if len <= 0 || write(fd, &data[..len as usize]) < 0 {
                        sys::exit_group(0);
                    }
                }
            }
            let _ = sys::close(fd);
            while wait(-1, 1).0 > 0 {}
        }
    });
    let clients: Vec<isize> = (0..6u8)
        .map(|client| {
            spawn(move || {
                for round in 0..ROUNDS {
                    let (fd, result) = connected(STREAM, name);
                    if result != 0 {
                        return 1;
                    }
                    let data = [client.wrapping_add(round as u8); 300];
                    let mut back = [0; 300];
                    let is_right = write(fd, &data) == 300
                        && sys::recvfrom(fd, &mut back, WAITALL) == 300
                        && back == data;
                    if !is_right {
                        return 2;
                    }
                    let _ = sys::close(fd);
                }
                0
            })
        })
        .collect();
    let victim = spawn(|| {
        loop {
            let (fd, _) = connected(STREAM, name);
            let _ = write(fd, &[1; 100]);
        }
    });
    let results: Vec<i32> = clients.into_iter().map(|pid| wait(pid, 0).1).collect();
    checks.that(
        &format!("many programs at once ({results:?})"),
        results.iter().all(|status| *status == 0),
    );
    for pid in [victim, server] {
        let _ = sys::kill(pid, SIGKILL);
        let _ = wait(pid, 0);
    }
    let _ = sys::close(listener);
}

fn main(args: &[&[u8]]) -> i32 {
    let is_verbose = args.get(1) == Some(&b"verbose".as_slice());
    let mut checks = Checks::new("ipc_check", is_verbose);
    for check in [
        check_descriptors,
        check_pipe_sizes,
        check_moving,
        check_counters,
        check_timers,
        check_watching,
        check_notices,
        check_signal_files,
        check_positions,
        check_ranges,
        check_memory_files,
        check_named_pipes,
        check_record_locks,
        check_streams,
        check_names,
        check_datagrams,
        check_passing,
        check_options,
        check_senders,
        check_amounts,
        check_teams,
        check_internet,
        check_load,
    ] {
        check(&mut checks);
    }
    checks.finish()
}

ristux_userland::program_main!(main);
