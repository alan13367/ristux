//! Checks files, directories, pipes, and mounts against what Linux does.
//!
//! `fs_check` runs all checks on the disk and in memory. `fs_check big` measures
//! large files, and `fs_check save` and `fs_check verify` test a power cut.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{
    collections::BTreeSet,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::ptr;
use ristux_userland::{
    checks::memory_info,
    installer_support::{cstr, write_all},
    sys,
};

const EPERM: isize = -1;
const ENOENT: isize = -2;
const EBADF: isize = -9;
const EAGAIN: isize = -11;
const EACCES: isize = -13;
const ENXIO: isize = -6;
const EBUSY: isize = -16;
const EEXIST: isize = -17;
const EXDEV: isize = -18;
const ENOTDIR: isize = -20;
const ENODEV: isize = -19;
const EISDIR: isize = -21;
const EINVAL: isize = -22;
const EFBIG: isize = -27;
const ENOSPC: isize = -28;
const ENOTTY: isize = -25;
const ESPIPE: isize = -29;
const EROFS: isize = -30;
const EPIPE: isize = -32;
const ENAMETOOLONG: isize = -36;
const ENOTEMPTY: isize = -39;
const ELOOP: isize = -40;
const EOPNOTSUPP: isize = -95;

const RDONLY: i32 = 0;
const WRONLY: i32 = 1;
const RDWR: i32 = 2;
const CREATE: i32 = 0o100;
const EXCLUSIVE: i32 = 0o200;
const TRUNCATE: i32 = 0o1000;
const APPEND: i32 = 0o2000;
const NONBLOCK: i32 = 0o4000;
const CLOEXEC: i32 = 0o2000000;
const DIRECTORY: i32 = 0o200000;
const NO_FOLLOW: i32 = 0o400000;
const SYNC: i32 = 0o4010000;
const ONLY_PATH: i32 = 0o10000000;

const SET: usize = 0;
const CURRENT: usize = 1;
const END: usize = 2;

const LOCK_SHARED: i32 = 1;
const LOCK_EXCLUSIVE: i32 = 2;
const LOCK_NOW: i32 = 4;
const UNLOCK: i32 = 8;

const MIB: usize = 1024 * 1024;
const CHUNK: usize = 64 * 1024;

struct Checks {
    /// Where the present checks run.
    place: String,
    passed: usize,
    failed: usize,
    /// How often the present group can still run again.
    tries: usize,
    /// Whether it has to.
    is_disturbed: bool,
}

impl Checks {
    /// Runs a group, and again if others have used the disk meanwhile.
    fn run(&mut self, group: fn(&mut Checks)) {
        for tries in (0..3).rev() {
            self.tries = tries;
            self.is_disturbed = false;
            group(self);
            if !self.is_disturbed {
                break;
            }
        }
    }

    /// Whether as much is free as before. Services use the same disk, so a difference only counts when it comes
    /// each time.
    fn is_free(&mut self, name: &str, before: u64) {
        let now = free_blocks(".");
        if now != before && self.tries > 0 {
            self.is_disturbed = true;
        } else {
            self.is(name, now as isize, before as isize);
        }
    }

    fn that(&mut self, name: &str, ok: bool) {
        if ok {
            self.passed += 1;
        } else {
            self.failed += 1;
            print(&format!("fs_check: FAILED in {}: {name}\n", self.place));
        }
    }

    fn is(&mut self, name: &str, found: isize, expected: isize) {
        self.that(
            &format!("{name} ({found} instead of {expected})"),
            found == expected,
        );
    }
}

fn print(text: &str) {
    let _ = sys::write(1, text.as_bytes());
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

fn open(path: &str, flags: i32) -> i32 {
    sys::open(cstr(path.as_bytes()).as_ptr(), flags, 0o644) as i32
}

/// Opens and closes a file, and returns 0 or the error.
fn try_open(path: &str, flags: i32) -> isize {
    let fd = open(path, flags);
    if fd < 0 { fd as isize } else { sys::close(fd) }
}

fn seek(fd: i32, offset: i64, from: usize) -> isize {
    sys::lseek(fd, offset as usize, from)
}

fn read_all(path: &str) -> Vec<u8> {
    let fd = open(path, RDONLY);
    let mut data = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        match sys::read(fd, &mut buffer) {
            count if count > 0 => data.extend_from_slice(&buffer[..count as usize]),
            _ => break,
        }
    }
    let _ = sys::close(fd);
    data
}

fn create(path: &str, text: &[u8]) -> bool {
    let fd = open(path, WRONLY | CREATE | TRUNCATE);
    let ok = fd >= 0 && write_all(fd, text);
    sys::close(fd) == 0 && ok
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Stat {
    device: u64,
    ino: u64,
    links: u64,
    mode: u32,
    size: u64,
    sectors: u64,
    owner: (u32, u32),
    atime: (u64, u64),
    mtime: (u64, u64),
}

fn parse_stat(result: isize, data: &[u8; 144]) -> Stat {
    if result < 0 {
        return Stat::default();
    }
    let field = |at: usize| {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&data[at..at + 8]);
        u64::from_le_bytes(bytes)
    };
    Stat {
        device: field(0),
        ino: field(8),
        links: field(16),
        mode: field(24) as u32,
        size: field(48),
        sectors: field(64),
        owner: ((field(24) >> 32) as u32, field(32) as u32),
        atime: (field(72), field(80)),
        mtime: (field(88), field(96)),
    }
}

fn stat(path: &str) -> Stat {
    let mut data = [0; 144];
    let result = sys::stat(cstr(path.as_bytes()).as_ptr(), data.as_mut_ptr());
    parse_stat(result, &data)
}

fn lstat(path: &str) -> Stat {
    let mut data = [0; 144];
    let result = sys::lstat(cstr(path.as_bytes()).as_ptr(), data.as_mut_ptr());
    parse_stat(result, &data)
}

fn fstat(fd: i32) -> Stat {
    let mut data = [0; 144];
    parse_stat(sys::fstat(fd, data.as_mut_ptr()), &data)
}

fn free_blocks(path: &str) -> u64 {
    // SAFETY: all fields are numbers.
    let mut stats: sys::StatFs = unsafe { core::mem::zeroed() };
    let _ = sys::statfs(cstr(path.as_bytes()).as_ptr(), &raw mut stats);
    stats.f_bfree
}

/// Names and file numbers in a directory.
fn list(path: &str) -> Vec<(String, u64)> {
    let fd = open(path, RDONLY);
    let mut entries = Vec::new();
    let mut buffer = [0; 1000];
    loop {
        let count = sys::getdents64(fd, &mut buffer);
        if count <= 0 {
            break;
        }
        let mut rest = &buffer[..count as usize];
        while rest.len() > 19 {
            let len = usize::from(rest[16]) | usize::from(rest[17]) << 8;
            let name = rest[19..len].split(|byte| *byte == 0).next();
            let mut ino = [0; 8];
            ino.copy_from_slice(&rest[..8]);
            entries.push((
                String::from_utf8_lossy(name.unwrap_or_default()).into_owned(),
                u64::from_le_bytes(ino),
            ));
            rest = &rest[len..];
        }
    }
    let _ = sys::close(fd);
    entries
}

fn cwd() -> String {
    let mut buffer = [0; 4096];
    if sys::getcwd(buffer.as_mut_ptr(), buffer.len()) < 0 {
        return String::new();
    }
    let name = buffer.split(|byte| *byte == 0).next().unwrap_or_default();
    String::from_utf8_lossy(name).into_owned()
}

fn now() -> (u64, u64) {
    let mut time = sys::Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let _ = sys::clock_gettime(0, &raw mut time);
    (time.tv_sec as u64, time.tv_nsec as u64)
}

fn millis() -> u64 {
    let mut time = sys::Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let _ = sys::clock_gettime(1, &raw mut time);
    time.tv_sec as u64 * 1000 + time.tv_nsec as u64 / 1_000_000
}

/// Runs something in a child process, and returns what it returns.
fn in_child(run: impl FnOnce() -> i32) -> i32 {
    let pid = sys::fork();
    if pid == 0 {
        sys::exit(run());
    }
    wait(pid)
}

fn wait(pid: isize) -> i32 {
    let mut status = 0;
    let _ = sys::wait4(pid, &raw mut status, 0, 0);
    sys::exit_code(status)
}

/// Bytes that show where in the file they belong.
fn fill(buffer: &mut [u8], offset: usize) {
    for (index, bytes) in buffer.chunks_exact_mut(8).enumerate() {
        let word = ((offset / 8 + index) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        bytes.copy_from_slice(&word.to_le_bytes());
    }
}

fn write_pattern(path: &str, size: usize) -> bool {
    let fd = open(path, WRONLY | CREATE | TRUNCATE);
    let mut buffer = vec![0; CHUNK];
    let ok = (0..size).step_by(CHUNK).all(|offset| {
        fill(&mut buffer, offset);
        write_all(fd, &buffer)
    });
    let ok = ok && sys::fsync(fd) == 0;
    sys::close(fd) == 0 && ok
}

fn has_pattern(path: &str, size: usize) -> bool {
    let fd = open(path, RDONLY);
    let mut expected = vec![0; CHUNK];
    let mut buffer = vec![0; CHUNK];
    let ok = (0..size).step_by(CHUNK).all(|offset| {
        fill(&mut expected, offset);
        sys::read(fd, &mut buffer) == CHUNK as isize && buffer == expected
    });
    let ok = ok && sys::read(fd, &mut buffer) == 0;
    let _ = sys::close(fd);
    ok
}

fn contents(checks: &mut Checks) {
    let free = free_blocks(".");
    checks.that("write 8 MiB", write_pattern("big", 8 * MIB));
    checks.that("read 8 MiB", has_pattern("big", 8 * MIB));
    let big = stat("big");
    checks.is("size", big.size as isize, 8 * MIB as isize);
    checks.that("space", big.sectors >= 16384 && big.sectors < 16500);
    checks.that("less free space", free_blocks(".") <= free - 2048);

    let input = open("big", RDONLY);
    let output = open("copy", RDWR | CREATE);
    let mut copied = 0;
    loop {
        match sys::copy_file_range(input, ptr::null_mut(), output, ptr::null_mut(), 8 * MIB, 0) {
            count if count > 0 => copied += count as usize,
            _ => break,
        }
    }
    checks.that("copy", copied == 8 * MIB && has_pattern("copy", 8 * MIB));
    let _ = sys::close(input);
    let _ = sys::close(output);
    checks.is("delete the copy", one(sys::unlink, "copy"), 0);
    checks.is("empty", try_open("big", WRONLY | TRUNCATE), 0);
    checks.that(
        "empty size",
        stat("big").size == 0 && stat("big").sectors == 0,
    );
    checks.is("delete", one(sys::unlink, "big"), 0);
    checks.is_free("free space", free);

    // Holes take no space, and read as zeros.
    let fd = open("sparse", RDWR | CREATE);
    let far = 5 * 1024 * MIB as i64;
    checks.is("write far away", sys::pwrite64(fd, b"end", far), 3);
    checks.is("position stays", seek(fd, 0, CURRENT), 0);
    let sparse = fstat(fd);
    checks.is("sparse size", sparse.size as isize, far as isize + 3);
    checks.that("sparse space", sparse.sectors < 64);
    let mut bytes = [1; 8];
    checks.is("read a hole", sys::pread64(fd, &mut bytes, far - 5), 8);
    checks.that("a hole is zero", &bytes == b"\0\0\0\0\0end");
    checks.is("write a start", sys::write(fd, b"0123456789"), 10);
    checks.is("shrink", sys::ftruncate(fd, 4), 0);
    checks.is("grow", sys::ftruncate(fd, 8), 0);
    checks.is("read after growing", sys::pread64(fd, &mut bytes, 0), 8);
    checks.that("the new part is zero", &bytes == b"0123\0\0\0\0");
    checks.is("read at the end", sys::pread64(fd, &mut bytes, 8), 0);
    // The kernel does not clear what it reads into, so nothing of that may come out.
    let mut large = vec![b'x'; CHUNK];
    let is_rest_same = |large: &[u8]| large[8..].iter().all(|byte| *byte == b'x');
    checks.is("read with much room", sys::pread64(fd, &mut large, 0), 8);
    checks.that("the rest stays", is_rest_same(&large));
    checks.is("read from the position", seek(fd, 0, SET), 0);
    checks.is("the same with read", sys::read(fd, &mut large), 8);
    checks.that("the rest stays again", is_rest_same(&large));
    checks.is(
        "read at the end with much room",
        sys::read(fd, &mut large),
        0,
    );
    checks.that("nothing comes", is_rest_same(&large));
    checks.is("a large hole", sys::ftruncate(fd, CHUNK as i64), 0);
    let count = sys::pread64(fd, &mut large, 0);
    checks.is("read it", count, CHUNK as isize);
    checks.that("it is zero", large[8..].iter().all(|byte| *byte == 0));
    checks.is("shrink again", sys::ftruncate(fd, 8), 0);
    checks.is("negative size", sys::ftruncate(fd, -1), EINVAL);
    checks.is("negative position", seek(fd, -1, SET), EINVAL);
    checks.is("seek from the end", seek(fd, -3, END), 5);
    let _ = sys::close(fd);
    let _ = one(sys::unlink, "sparse");
    checks.is_free("free space again", free);
}

fn descriptors(checks: &mut Checks) {
    // Two programs that append must not overwrite each other.
    let first = open("log", WRONLY | CREATE | APPEND);
    let second = open("log", WRONLY | APPEND);
    for _ in 0..3 {
        let _ = sys::write(first, b"ab");
        let _ = sys::write(second, b"cd");
    }
    checks.that("append", read_all("log") == b"abcdabcdabcd");
    let _ = sys::close(second);

    let fd = open("log", RDWR);
    let copy = sys::dup(fd) as i32;
    let mut two = [0; 2];
    let _ = sys::read(fd, &mut two);
    checks.is("dup shares the position", seek(copy, 0, CURRENT), 2);
    let child = in_child(|| {
        seek(fd, 7, SET);
        0
    });
    checks.is("child", child as isize, 0);
    checks.is("fork shares the position", seek(fd, 0, CURRENT), 7);
    let _ = sys::fcntl(fd, 4, APPEND as isize);
    let flags = sys::fcntl(copy, 3, 0);
    checks.that("dup shares the flags", flags & APPEND as isize != 0);
    checks.is("close the original", sys::close(fd), 0);
    checks.is("the copy stays open", seek(copy, 0, CURRENT), 7);
    checks.is("closed", sys::write(fd, b"x"), EBADF);
    checks.is("dup from 20", sys::fcntl(copy, 0, 20), 20);
    checks.is("dup from 20 again", sys::fcntl(copy, 1030, 20), 21);
    checks.is("close on exec", sys::fcntl(21, 1, 0), 1);
    checks.is("not on exec", sys::fcntl(20, 1, 0), 0);
    let _ = (sys::close(20), sys::close(21), sys::close(copy));

    let fd = open("log", RDONLY | CLOEXEC);
    checks.is("O_CLOEXEC", sys::fcntl(fd, 1, 0), 1);
    checks.is("write without the right", sys::write(fd, b"x"), EBADF);
    checks.is("truncate without the right", sys::ftruncate(fd, 0), EINVAL);
    let _ = sys::close(fd);
    checks.is("read without the right", sys::read(first, &mut two), EBADF);
    checks.is("not a terminal", sys::ioctl(first, 0x5401, 0), ENOTTY);
    let _ = sys::close(first);

    // A deleted file lives until it is closed.
    let free = free_blocks(".");
    let fd = open("gone", RDWR | CREATE);
    let _ = write_all(fd, &vec![7; 100_000]);
    checks.is("delete an open file", one(sys::unlink, "gone"), 0);
    checks.is("it has no name", try_open("gone", RDONLY), ENOENT);
    checks.is("no links", fstat(fd).links as isize, 0);
    let mut bytes = [0; 4];
    let _ = sys::pread64(fd, &mut bytes, 99_990);
    checks.that("it still has data", bytes == [7; 4]);
    checks.that("a new file is another", create("gone", b"new"));
    let _ = sys::pread64(fd, &mut bytes, 0);
    checks.that("the old one did not change", bytes == [7; 4]);
    let _ = sys::close(fd);
    let _ = one(sys::unlink, "gone");
    checks.is_free("its space is free", free);
    let _ = one(sys::unlink, "log");
}

fn directories(checks: &mut Checks) {
    const COUNT: usize = 500;
    let free = free_blocks(".");
    checks.is("mkdir", mkdir("many"), 0);
    let name = |index: usize| format!("many/{index:0100}");
    let made = (0..COUNT).filter(|index| try_open(&name(*index), WRONLY | CREATE) == 0);
    checks.is("create many files", made.count() as isize, COUNT as isize);
    let entries = list("many");
    let names: BTreeSet<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
    checks.is("list", entries.len() as isize, COUNT as isize + 2);
    checks.is("all names differ", names.len() as isize, COUNT as isize + 2);
    checks.that("dot", names.contains(".") && names.contains(".."));
    let same = entries
        .iter()
        .filter(|(name, _)| name != "..")
        .all(|(name, ino)| stat(&format!("many/{name}")).ino == *ino);
    checks.that("file numbers", same);
    checks.is("not empty", one(sys::rmdir, "many"), ENOTEMPTY);
    let deleted = (0..COUNT).filter(|index| one(sys::unlink, &name(*index)) == 0);
    checks.is("delete them", deleted.count() as isize, COUNT as isize);
    checks.is("two entries", list("many").len() as isize, 2);
    checks.is("rmdir", one(sys::rmdir, "many"), 0);
    checks.is_free("free space", free);

    let before = stat(".").links;
    let _ = (mkdir("a"), mkdir("b"), mkdir("a/sub"), mkdir("b/full"));
    let _ = create("a/sub/file", b"text");
    let _ = create("b/full/x", b"");
    checks.is(
        "links to parent",
        stat(".").links as isize,
        before as isize + 2,
    );
    let sub = stat("a/sub").ino;
    checks.is("into itself", two(sys::rename, "a", "a/sub/a"), EINVAL);
    checks.is(
        "onto a full one",
        two(sys::rename, "a/sub", "b/full"),
        ENOTEMPTY,
    );
    checks.is(
        "onto a file",
        two(sys::rename, "a/sub", "b/full/x"),
        ENOTDIR,
    );
    checks.is(
        "file onto it",
        two(sys::rename, "b/full/x", "a/sub"),
        EISDIR,
    );
    checks.is("move", two(sys::rename, "a/sub", "b/moved"), 0);
    checks.that("the same one", stat("b/moved").ino == sub);
    checks.that("its parent", stat("b/moved/..").ino == stat("b").ino);
    checks.that("its file", read_all("b/moved/file") == b"text");
    checks.that("links", stat("a").links == 2 && stat("b").links == 4);
    let _ = mkdir("b/empty");
    checks.is(
        "replace an empty one",
        two(sys::rename, "b/moved", "b/empty"),
        0,
    );
    checks.that("links again", stat("b").links == 4);

    // A program that works in a directory stays there when it is renamed.
    let start = cwd();
    let _ = one(sys::chdir, "b/empty");
    checks.is("rename it", two(sys::rename, "../empty", "../renamed"), 0);
    checks.that("the path follows", cwd() == format!("{start}/b/renamed"));
    checks.that("relative paths", read_all("file") == b"text");
    let _ = one(sys::unlink, "file");
    checks.is("delete it", one(sys::rmdir, "../renamed"), 0);
    checks.that("no path", cwd().is_empty());
    checks.is("no new files", try_open("new", WRONLY | CREATE), ENOENT);
    checks.is("go back", one(sys::chdir, &start), 0);
    let fd = open("b", RDONLY);
    checks.is("fchdir", sys::fchdir(fd), 0);
    checks.that("in b", cwd() == format!("{start}/b"));
    let _ = (sys::close(fd), one(sys::chdir, ".."));
    checks.that("back", cwd() == start);

    checks.is("rmdir of a file", one(sys::rmdir, "b/full/x"), ENOTDIR);
    checks.is("unlink a directory", one(sys::unlink, "b/full"), EISDIR);
    checks.is("rmdir .", one(sys::rmdir, "a/."), EINVAL);
    let _ = one(sys::unlink, "b/full/x");
    for directory in ["b/full", "b", "a"] {
        checks.is("clean up", one(sys::rmdir, directory), 0);
    }
    checks.is("links as before", stat(".").links as isize, before as isize);
}

/// Names in a directory with many blocks, while others come and go.
fn large_directory(checks: &mut Checks) {
    const COUNT: usize = 3000;
    checks.is("mkdir", mkdir("large"), 0);
    let name = |index: usize| format!("large/{index}-{}", "x".repeat(index % 40));
    let make = |index: usize| try_open(&name(index), WRONLY | CREATE | EXCLUSIVE) == 0;
    let count = |found: &dyn Fn(usize) -> bool, step| {
        (0..COUNT)
            .step_by(step)
            .filter(|index| found(*index))
            .count() as isize
    };
    let all = COUNT as isize;
    checks.is("make names", count(&make, 1), all);
    checks.is("none twice", count(&make, 7), 0);
    let numbers: BTreeSet<u64> = (0..COUNT).map(|index| stat(&name(index)).ino).collect();
    checks.is("each is another file", numbers.len() as isize, all);

    let delete = |index: usize| one(sys::unlink, &name(index)) == 0;
    checks.is("delete some", count(&delete, 3), all / 3);
    let is_right = |index: usize| {
        let found = try_open(&name(index), RDONLY);
        found == if index % 3 == 0 { ENOENT } else { 0 }
    };
    checks.is("only those are gone", count(&is_right, 1), all);
    let size = stat("large").size;
    checks.is("make them again", count(&make, 3), all / 3);
    checks.is(
        "in the same room",
        stat("large").size as isize,
        size as isize,
    );

    let rename = |index: usize| two(sys::rename, &name(index), &format!("large/new-{index}")) == 0;
    checks.is("rename some", count(&rename, 5), all / 5);
    let is_moved = |index: usize| {
        let new = try_open(&format!("large/new-{index}"), RDONLY);
        new == 0 && try_open(&name(index), RDONLY) == ENOENT
    };
    checks.is("found under the new names", count(&is_moved, 5), all / 5);
    checks.is("onto another", two(sys::rename, &name(1), &name(2)), 0);
    checks.is("the first is gone", try_open(&name(1), RDONLY), ENOENT);
    checks.is("the second is there", try_open(&name(2), RDONLY), 0);
    checks.is(
        "a name that never was",
        try_open("large/never", RDONLY),
        ENOENT,
    );

    // The kernel tells most names apart by their first and last bytes.
    let alike = |index: usize| format!("large/the-same-{index}-the-same");
    let make = |index: usize| create(&alike(index), index.to_string().as_bytes());
    let has_own = |index: usize| read_all(&alike(index)) == index.to_string().as_bytes();
    checks.is("make names with the same ends", count(&make, 20), 150);
    checks.is("each is its own", count(&has_own, 20), 150);
    checks.is("one goes", one(sys::unlink, &alike(40)), 0);
    checks.is("only that one", count(&has_own, 20), 149);

    let names = list("large");
    checks.is("list", names.len() as isize, all + 1 + 149);
    for (name, _) in &names {
        one(sys::unlink, &format!("large/{name}"));
    }
    checks.is("rmdir", one(sys::rmdir, "large"), 0);
    // The next directory can get the same number, and has nothing of this one.
    checks.is("make it again", mkdir("large"), 0);
    checks.is("without old names", try_open(&name(4), RDONLY), ENOENT);
    checks.is("rmdir again", one(sys::rmdir, "large"), 0);
}

/// The flags of `open` that say what may be opened. `short` is a link to `file`.
fn check_open_flags(checks: &mut Checks) {
    const EBADF: isize = -9;
    const GET_FLAGS: i32 = 3;
    checks.is(
        "only a directory",
        try_open("file", RDONLY | DIRECTORY),
        ENOTDIR,
    );
    checks.is("a directory", try_open(".", RDONLY | DIRECTORY), 0);
    checks.is("not a link", try_open("short", RDONLY | NO_FOLLOW), ELOOP);
    checks.is(
        "a link is no directory",
        try_open("short", RDONLY | NO_FOLLOW | DIRECTORY),
        ENOTDIR,
    );
    checks.is(
        "not a link, a file",
        try_open("file", RDONLY | NO_FOLLOW),
        0,
    );
    checks.is(
        "a new directory",
        try_open("new", RDONLY | CREATE | DIRECTORY),
        EINVAL,
    );
    let link = open("short", ONLY_PATH | NO_FOLLOW);
    let mut data = [0; 144];
    let kind = parse_stat(sys::fstat(link, data.as_mut_ptr()), &data).mode & 0o170000;
    checks.is("a link itself", kind as isize, 0o120000);
    let _ = sys::close(link);
    let place = open(".", ONLY_PATH);
    checks.is(
        "no reading from a place",
        sys::read(place, &mut [0; 8]),
        EBADF,
    );
    let inside = sys::openat(place, b"file\0".as_ptr(), RDONLY, 0);
    checks.that("a path from a place", inside >= 0);
    let _ = (sys::close(place), sys::close(inside as i32));
    let fd = open("synced", WRONLY | CREATE | SYNC);
    checks.that("write at once", write_all(fd, b"safe"));
    let flags = sys::fcntl(fd, GET_FLAGS, 0);
    checks.is("the flags stay", flags, (WRONLY | SYNC) as isize);
    let _ = (sys::close(fd), one(sys::unlink, "synced"));
}

fn names(checks: &mut Checks) {
    let _ = create("file", b"one");
    let _ = create("other", b"two");
    checks.is("link", two(sys::link, "file", "same"), 0);
    checks.that(
        "one file",
        stat("file") == stat("same") && stat("file").links == 2,
    );
    // By the rules of POSIX, this does nothing.
    checks.is("rename to itself", two(sys::rename, "file", "same"), 0);
    checks.that(
        "both stay",
        stat("file").links == 2 && stat("same").links == 2,
    );
    checks.is("replace", two(sys::rename, "other", "same"), 0);
    checks.that(
        "replaced",
        read_all("same") == b"two" && stat("file").links == 1,
    );
    checks.is("the old name", try_open("other", RDONLY), ENOENT);
    checks.is(
        "link to a name in use",
        two(sys::link, "file", "same"),
        EEXIST,
    );
    checks.is(
        "exclusive",
        try_open("file", WRONLY | CREATE | EXCLUSIVE),
        EEXIST,
    );
    checks.is("link a directory", two(sys::link, ".", "dir"), EPERM);

    let long = "n".repeat(255);
    checks.is("longest name", try_open(&long, WRONLY | CREATE), 0);
    checks.is("delete it", one(sys::unlink, &long), 0);
    let too_long = "n".repeat(256);
    checks.is(
        "too long",
        try_open(&too_long, WRONLY | CREATE),
        ENAMETOOLONG,
    );
    checks.is("through a file", try_open("file/x", RDONLY), ENOTDIR);
    checks.is("a file with /", try_open("file/", RDONLY), ENOTDIR);
    checks.is(
        "a new file with /",
        try_open("new/", WRONLY | CREATE),
        EISDIR,
    );
    checks.is("write to a directory", try_open(".", WRONLY), EISDIR);
    checks.is(
        "missing directory",
        try_open("no/x", WRONLY | CREATE),
        ENOENT,
    );
    checks.is("empty path", try_open("", RDONLY), ENOENT);

    checks.is("symlink", two(sys::symlink, "file", "short"), 0);
    checks.that("follow", read_all("short") == b"one");
    let kind = |mode: u32| mode & 0o170000;
    checks.that("lstat", kind(lstat("short").mode) == 0o120000);
    checks.that("stat", kind(stat("short").mode) == 0o100000);
    let path = format!("{}file", "./".repeat(600));
    checks.is("long symlink", two(sys::symlink, &path, "long"), 0);
    let mut target = vec![0; 2000];
    let count = sys::readlink(b"long\0".as_ptr(), &mut target).max(0) as usize;
    checks.that("read it", &target[..count] == path.as_bytes());
    checks.that("follow it", read_all("long") == b"one");
    checks.is("dangling", two(sys::symlink, "later", "early"), 0);
    checks.is("it leads nowhere", try_open("early", RDONLY), ENOENT);
    checks.that(
        "create through it",
        create("early", b"now") && read_all("later") == b"now",
    );
    checks.is(
        "not exclusively",
        try_open("early", CREATE | EXCLUSIVE),
        EEXIST,
    );
    let _ = (two(sys::symlink, "y", "x"), two(sys::symlink, "x", "y"));
    checks.is("loop", try_open("x", RDONLY), ELOOP);
    check_open_flags(checks);
    checks.is("delete the symlink", one(sys::unlink, "short"), 0);
    checks.that("not the file", read_all("file") == b"one");
    for name in ["file", "same", "long", "early", "later", "x", "y"] {
        checks.is(name, one(sys::unlink, name), 0);
    }
}

fn times(checks: &mut Checks) {
    let start = now();
    let _ = create("file", b"x");
    let created = stat("file").mtime;
    checks.that(
        "a new file has the time of now",
        start <= created && created <= now(),
    );
    let set = [
        sys::Timespec {
            tv_sec: 1_000_000_000,
            tv_nsec: 123_456_789,
        },
        sys::Timespec {
            tv_sec: 5_000_000_000,
            tv_nsec: 7,
        },
    ];
    let result = sys::utimensat(-100, b"file\0".as_ptr(), set.as_ptr(), 0);
    checks.is("set times", result, 0);
    let file = stat("file");
    checks.that("atime", file.atime == (1_000_000_000, 123_456_789));
    checks.that("mtime after 2038", file.mtime == (5_000_000_000, 7));
    let before = now();
    let fd = open("file", WRONLY);
    for _ in 0..50 {
        let _ = sys::write(fd, b"x");
    }
    let _ = sys::close(fd);
    let written = stat("file").mtime;
    checks.that("writing sets it", before <= written && written <= now());
    let _ = one(sys::unlink, "file");
}

fn locks(checks: &mut Checks) {
    let _ = create("lock", b"");
    let first = open("lock", RDONLY);
    let second = open("lock", RDONLY);
    checks.is("lock", sys::flock(first, LOCK_EXCLUSIVE), 0);
    checks.is("taken", sys::flock(second, LOCK_SHARED | LOCK_NOW), EAGAIN);
    checks.is("share it", sys::flock(first, LOCK_SHARED), 0);
    checks.is("shared", sys::flock(second, LOCK_SHARED | LOCK_NOW), 0);
    checks.is(
        "not alone",
        sys::flock(second, LOCK_EXCLUSIVE | LOCK_NOW),
        EAGAIN,
    );
    checks.is("unlock", sys::flock(second, UNLOCK), 0);
    let _ = sys::flock(first, LOCK_EXCLUSIVE);
    let pid = sys::fork();
    if pid == 0 {
        // The parent holds the lock until it closes the file.
        let own = open("lock", RDONLY);
        let _ = sys::close(first);
        sys::exit(i32::from(sys::flock(own, LOCK_EXCLUSIVE) != 0));
    }
    let _ = sys::nanosleep(&sys::Timespec {
        tv_sec: 0,
        tv_nsec: 50_000_000,
    });
    let _ = sys::close(first);
    checks.is("wait for a lock", wait(pid) as isize, 0);
    let _ = (sys::close(second), one(sys::unlink, "lock"));
}

fn mappings(checks: &mut Checks) {
    const SHARED: i32 = 1;
    let _ = create("map", b"0123456789");
    let fd = open("map", RDWR);
    let address = sys::mmap(0, 4096, 3, SHARED, fd, 0);
    checks.that("map", address > 0);
    if address > 0 {
        // SAFETY: the page was just mapped for reading and writing.
        unsafe {
            *(address as *mut u8) = b'X';
            *(address as *mut u8).add(100) = b'Y';
        }
        checks.is("unmap", sys::munmap(address as usize, 4096), 0);
    }
    checks.that("only the file changes", read_all("map") == b"X123456789");
    let _ = (sys::close(fd), one(sys::unlink, "map"));
}

/// Goes through a file as `cp` does, which copies only what is not in a hole.
/// Several processes that look at the file system at the same time, while others change it.
fn sharing(checks: &mut Checks) {
    const READERS: usize = 4;
    const SIZE: usize = 4 * MIB;
    const PIECE: usize = 4096;
    checks.that("write 4 MiB", write_pattern("shared", SIZE));

    // They share the position, so each piece goes to exactly one of them.
    let fd = open("shared", RDONLY);
    let mut results = [0; 2];
    let _ = sys::pipe(results.as_mut_ptr());
    let read_pieces = || {
        let mut bytes = [0_u8; PIECE];
        let mut expected = [0_u8; PIECE];
        let mut count = 0_u32;
        while sys::read(fd, &mut bytes) == PIECE as isize {
            // The first word says which piece it is.
            let word = u64::from_le_bytes(bytes[..8].try_into().unwrap_or_default());
            // The inverse of the factor in `fill`
            let place = word.wrapping_mul(0xf1de_83e1_9937_733d) as usize * 8;
            fill(&mut expected, place);
            if place >= SIZE || !place.is_multiple_of(PIECE) || bytes != expected {
                return 1;
            }
            count += 1;
            let _ = sys::write(results[1], &((place / PIECE) as u32).to_le_bytes());
        }
        i32::from(count == 0)
    };
    let readers: Vec<isize> = (0..READERS)
        .map(|_| match sys::fork() {
            0 => sys::exit(read_pieces()),
            pid => pid,
        })
        .collect();
    let _ = sys::close(results[1]);
    let mut seen = vec![0; SIZE / PIECE];
    let mut place = [0; 4];
    while sys::read(results[0], &mut place) == 4 {
        if let Some(count) = seen.get_mut(u32::from_le_bytes(place) as usize) {
            *count += 1;
        }
    }
    let results_ok = readers.iter().filter(|pid| wait(**pid) == 0).count();
    checks.is(
        "each reader gets pieces",
        results_ok as isize,
        READERS as isize,
    );
    checks.that(
        "each piece comes once",
        seen.iter().all(|count| *count == 1),
    );
    checks.is("the end", seek(fd, 0, CURRENT), SIZE as isize);
    let _ = sys::close(results[0]);
    let _ = sys::close(fd);

    // One changes the name all the time, and others open whatever is there.
    let changer = sys::fork();
    if changer == 0 {
        let is_fine = (0..300).all(|_| {
            create("new", b"text")
                && two(sys::rename, "new", "name") == 0
                && one(sys::unlink, "name") == 0
        });
        sys::exit(i32::from(!is_fine));
    }
    let openers: Vec<isize> = (0..READERS)
        .map(|_| match sys::fork() {
            0 => {
                let is_fine = (0..1000).all(|_| match open("name", RDONLY) {
                    fd if fd as isize == ENOENT => true,
                    fd if fd >= 0 => {
                        let mut text = [0; 8];
                        let count = sys::read(fd, &mut text);
                        let _ = sys::close(fd);
                        count == 4 && text.starts_with(b"text")
                    }
                    _ => false,
                });
                sys::exit(i32::from(!is_fine));
            }
            pid => pid,
        })
        .collect();
    checks.is("change names", wait(changer) as isize, 0);
    let fine = openers.iter().filter(|pid| wait(**pid) == 0).count();
    checks.is("open them meanwhile", fine as isize, READERS as isize);

    // What is read ahead must not come back after the file has become another one.
    let fd = open("shared", RDWR);
    let mut half = vec![0; MIB];
    checks.is("read a part", sys::read(fd, &mut half), MIB as isize);
    checks.is(
        "read more",
        sys::read(fd, &mut half[..PIECE]),
        PIECE as isize,
    );
    checks.is("make it short", sys::ftruncate(fd, PIECE as i64), 0);
    checks.is("make it long", sys::ftruncate(fd, SIZE as i64), 0);
    let _ = seek(fd, PIECE as i64, SET);
    let is_empty = (1..SIZE / MIB)
        .all(|_| sys::read(fd, &mut half) == MIB as isize && half.iter().all(|byte| *byte == 0));
    checks.that("the rest is gone", is_empty);
    let _ = sys::close(fd);
    let _ = one(sys::unlink, "shared");
}

fn find_holes(checks: &mut Checks, fd: i32, expected: &[u8]) {
    const DATA: usize = 3;
    const HOLE: usize = 4;
    let len = expected.len() as isize;
    let seek = |fd: i32, place: isize, whence| sys::lseek(fd, place as usize, whence);
    let (mut place, mut parts, mut held) = (0, 0, 0);
    let mut holes_are_empty = true;
    loop {
        let start = seek(fd, place, DATA);
        let is_last = start == ENXIO;
        let next = if is_last { len } else { start };
        let Some(hole) = expected.get(place as usize..next as usize) else {
            break;
        };
        holes_are_empty &= hole.iter().all(|byte| *byte == 0);
        if is_last {
            break;
        }
        place = seek(fd, start, HOLE);
        if place <= start {
            break;
        }
        held += place - start;
        parts += 1;
    }
    checks.that("nothing is in the holes", holes_are_empty);
    checks.that("there are several parts", parts >= 2);
    checks.that("and real holes", held < len - 600_000);
    checks.is("the position", seek(fd, 100_000, DATA), seek(fd, 0, 1));
    checks.is("in a hole", seek(fd, 100_001, HOLE), 100_001);
    checks.is("a hole behind the end", seek(fd, len, HOLE), ENXIO);
    checks.is("data before the start", seek(fd, -1, DATA), ENXIO);
    checks.is("no such way", seek(fd, 0, 5), EINVAL);
    let directory = open(".", RDONLY);
    checks.is("not in a directory", seek(directory, 0, DATA), EINVAL);
    let _ = sys::close(directory);

    let fd = open("hole", RDWR | CREATE | TRUNCATE);
    checks.is("a file without data", sys::ftruncate(fd, 1 << 33), 0);
    checks.is("has none", seek(fd, 5, DATA), ENXIO);
    checks.is("only a hole", seek(fd, 5, HOLE), 5);
    checks.is("write far behind", sys::pwrite64(fd, b"x", 5 << 30), 1);
    checks.is("is found", seek(fd, 5, DATA), 5 << 30);
    let end = seek(fd, 5 << 30, HOLE) - (5 << 30);
    checks.that("and its end", (1..=4096).contains(&end));
    let _ = (sys::close(fd), one(sys::unlink, "hole"));
}

/// Space that is reserved, and holes.
fn space(checks: &mut Checks) {
    const KEEP_SIZE: i32 = 1;
    const HOLE: i32 = 2 | KEEP_SIZE;
    const LEN: usize = 14 * CHUNK;
    let sectors = |bytes: usize| bytes as u64 / 512;
    let free = free_blocks(".");
    let fd = open("space", RDWR | CREATE | TRUNCATE);
    checks.is("reserve space", sys::fallocate(fd, 0, 0, LEN as i64), 0);
    let found = fstat(fd);
    checks.that("the file grows", found.size == LEN as u64);
    checks.that("and has the space", found.sectors >= sectors(LEN));
    checks.that("which is empty", read_all("space") == vec![0; LEN]);
    checks.that("fill it", write_pattern("space", LEN));
    checks.is("reserve it again", sys::fallocate(fd, 0, 100, 5000), 0);
    checks.that("keeps what is there", has_pattern("space", LEN));
    checks.is(
        "without growing",
        sys::fallocate(fd, KEEP_SIZE, 0, LEN as i64),
        0,
    );
    checks.is(
        "behind the end",
        sys::fallocate(fd, KEEP_SIZE, 0, LEN as i64 + 1),
        EOPNOTSUPP,
    );

    let mut expected = read_all("space");
    // Within a block, over the borders of blocks, and through the pointer blocks.
    for (start, end) in [(100, 200), (3000, 9000), (5000, 700_000), (899_000, LEN)] {
        let result = sys::fallocate(fd, HOLE, start as i64, (end - start) as i64);
        checks.is("make a hole", result, 0);
        expected[start..end].fill(0);
        checks.that("only there are zeros", read_all("space") == expected);
    }
    let found = fstat(fd);
    checks.that("the size stays", found.size == LEN as u64);
    checks.that("the space is free", found.sectors < sectors(LEN - 600_000));
    find_holes(checks, fd, &expected);
    let far = sys::fallocate(fd, HOLE, LEN as i64 - 10, 1 << 40);
    checks.is("a hole behind the end", far, 0);
    checks.is("fill the holes", sys::fallocate(fd, 0, 0, LEN as i64), 0);
    expected[LEN - 10..].fill(0);
    checks.that("with zeros", read_all("space") == expected);
    checks.that("they have space", fstat(fd).sectors >= sectors(LEN));

    checks.is("no length", sys::fallocate(fd, 0, 0, 0), EINVAL);
    checks.is("a negative offset", sys::fallocate(fd, 0, -1, 1), EINVAL);
    checks.is("a hole that grows", sys::fallocate(fd, 2, 0, 1), EOPNOTSUPP);
    checks.is("too far", sys::fallocate(fd, 0, i64::MAX, 2), EFBIG);
    let before = free_blocks(".");
    let result = sys::fallocate(fd, 0, 0, 1 << 36);
    checks.that("too much", matches!(result, ENOSPC | EFBIG));
    checks.is_free("uses nothing", before);
    let _ = sys::close(fd);
    let fd = open("space", RDONLY);
    checks.is("only reading", sys::fallocate(fd, 0, 0, 1), EBADF);
    let _ = sys::close(fd);
    let _ = one(sys::unlink, "space");
    checks.is_free("everything is free again", free);
}

fn sending(checks: &mut Checks) {
    const LEN: usize = 5 * CHUNK;
    checks.that("write the source", write_pattern("from", LEN));
    let data = read_all("from");
    let (input, output) = (open("from", RDONLY), open("to", RDWR | CREATE | TRUNCATE));
    checks.is(
        "send a file",
        sys::sendfile(output, input, None, LEN + 1000),
        LEN as isize,
    );
    checks.that("the copy", has_pattern("to", LEN));
    checks.is("moves the position", seek(input, 0, CURRENT), LEN as isize);
    checks.is("at the end", sys::sendfile(output, input, None, 10), 0);
    let mut offset = 1000;
    let _ = seek(output, 0, SET);
    let result = sys::sendfile(output, input, Some(&mut offset), 500);
    checks.is("from an offset", result, 500);
    checks.that("which moves", offset == 1500);
    checks.is("alone", seek(input, 0, CURRENT), LEN as isize);
    checks.that("the right part", read_all("to")[..500] == data[1000..1500]);
    offset = -1;
    let result = sys::sendfile(output, input, Some(&mut offset), 1);
    checks.is("a negative offset", result, EINVAL);

    for is_socket in [false, true] {
        let mut ends = [-1; 2];
        let _ = if is_socket {
            sys::socketpair(1, &mut ends)
        } else {
            sys::pipe(ends.as_mut_ptr())
        };
        let sender = sys::fork();
        if sender == 0 {
            let _ = sys::close(ends[0]);
            let mut offset = 0;
            while offset < LEN as i64 {
                let left = LEN - offset as usize;
                if sys::sendfile(ends[1], input, Some(&mut offset), left) <= 0 {
                    sys::exit(1);
                }
            }
            sys::exit(0);
        }
        let _ = sys::close(ends[1]);
        let mut found = Vec::new();
        let mut buffer = [0; 5000];
        while let count @ 1.. = sys::read(ends[0], &mut buffer) {
            found.extend_from_slice(&buffer[..count as usize]);
        }
        checks.that("through a stream", found == data);
        checks.is("to its end", wait(sender) as isize, 0);
        let _ = sys::close(ends[0]);
    }

    let mut ends = [-1; 2];
    let _ = sys::pipe2(ends.as_mut_ptr(), NONBLOCK);
    offset = 0;
    let result = sys::sendfile(ends[1], input, Some(&mut offset), LEN);
    checks.that(
        "a pipe takes a part",
        (4096..LEN as isize).contains(&result),
    );
    checks.that("and no more", offset == result as i64);
    let result = sys::sendfile(ends[1], input, Some(&mut offset), LEN);
    checks.is("a full pipe", result, EAGAIN);
    checks.is(
        "from a pipe",
        sys::sendfile(output, ends[0], None, 1),
        EINVAL,
    );
    let _ = seek(output, 0, SET);
    checks.is("only reading", sys::sendfile(input, output, None, 1), EBADF);
    checks.is("a closed file", sys::sendfile(output, 99, None, 1), EBADF);
    let append = open("to", WRONLY | APPEND);
    checks.is("appending", sys::sendfile(append, input, None, 1), EINVAL);
    checks.is(
        "no space in a pipe",
        sys::fallocate(ends[1], 0, 0, 1),
        ESPIPE,
    );
    let null = open("/dev/null", WRONLY);
    checks.is("nor in a device", sys::fallocate(null, 0, 0, 1), ENODEV);
    for fd in [input, output, append, null, ends[0], ends[1]] {
        let _ = sys::close(fd);
    }
    for name in ["from", "to"] {
        let _ = one(sys::unlink, name);
    }
}

fn pipes(checks: &mut Checks) {
    const SIGPIPE: usize = 13;
    const IGNORE: usize = 1;
    let mut ends = [0; 2];
    checks.is("pipe", sys::pipe2(ends.as_mut_ptr(), NONBLOCK), 0);
    let [output, input] = ends;
    checks.is("empty", sys::read(output, &mut [0; 4]), EAGAIN);
    let mut total = 0;
    loop {
        match sys::write(input, &[1; 4096]) {
            count if count > 0 => total += count,
            _ => break,
        }
    }
    checks.is("room", total, 65536);
    checks.is("seek", seek(output, 0, SET), ESPIPE);
    let mut left = total;
    let mut buffer = [0; 10_000];
    let _ = sys::close(input);
    loop {
        match sys::read(output, &mut buffer) {
            count if count > 0 => left -= count,
            _ => break,
        }
    }
    checks.is("all came out", left, 0);
    checks.is("then it ends", sys::read(output, &mut buffer), 0);
    let _ = sys::close(output);

    let _ = sys::rt_sigaction(SIGPIPE, IGNORE);
    let _ = sys::pipe(ends.as_mut_ptr());
    let _ = sys::close(ends[0]);
    checks.is("nobody reads", sys::write(ends[1], b"x"), EPIPE);
    let _ = sys::close(ends[1]);

    // More than fits, so that both sides must wait.
    let _ = sys::pipe(ends.as_mut_ptr());
    let pid = sys::fork();
    if pid == 0 {
        let _ = sys::close(ends[0]);
        let mut data = vec![0; 300 * 1024];
        fill(&mut data, 0);
        sys::exit(i32::from(!write_all(ends[1], &data)));
    }
    let _ = sys::close(ends[1]);
    let mut expected = vec![0; 300 * 1024];
    fill(&mut expected, 0);
    let mut data = Vec::new();
    loop {
        match sys::read(ends[0], &mut buffer) {
            count if count > 0 => data.extend_from_slice(&buffer[..count as usize]),
            _ => break,
        }
    }
    let _ = sys::close(ends[0]);
    checks.is("the writer finished", wait(pid) as isize, 0);
    checks.that("everything arrived in order", data == expected);
}

fn system(checks: &mut Checks, disk: &str) {
    let _ = create("/tmp/fs_check/x", b"");
    let moved = two(sys::rename, "/tmp/fs_check/x", &format!("{disk}/x"));
    checks.is("move to another filesystem", moved, EXDEV);
    let _ = one(sys::unlink, "/tmp/fs_check/x");

    let point = "/tmp/fs_check/mnt";
    let _ = mkdir(point);
    let mount = |kind: &[u8]| {
        let target = cstr(point.as_bytes());
        sys::mount(b"none\0".as_ptr(), target.as_ptr(), kind.as_ptr())
    };
    let _ = create("/tmp/fs_check/mnt/hidden", b"");
    checks.is("mount", mount(b"tmpfs\0"), 0);
    checks.is("the old file is hidden", list(point).len() as isize, 2);
    let inside = format!("{point}/file");
    checks.that("write", create(&inside, b"in the mount"));
    checks.that(
        "parent",
        stat(&format!("{point}/..")).ino == stat("/tmp/fs_check").ino,
    );
    let _ = one(sys::chdir, point);
    checks.that("path", cwd() == point);
    checks.is("in use", one(sys::umount, point), EBUSY);
    let _ = one(sys::chdir, "/");
    checks.is("remove", one(sys::rmdir, point), EBUSY);
    let mounts = read_all("/proc/mounts");
    let has_mount = |mounts: &[u8]| String::from_utf8_lossy(mounts).contains(point);
    checks.that("/proc/mounts", has_mount(&mounts));
    checks.that("/proc/self/mounts", read_all("/proc/self/mounts") == mounts);
    let full = String::from_utf8_lossy(&read_all("/proc/self/mountinfo")).into_owned();
    let line = full.lines().find(|line| line.contains(point));
    let fields: Vec<_> = line.unwrap_or("").split(' ').collect();
    checks.that(
        "/proc/self/mountinfo",
        fields.get(2) == Some(&&*format!("0:{}", stat(point).device))
            && fields.get(3..6) == Some(&["/", point, "rw"])
            && fields.get(6..) == Some(&["-", "tmpfs", "tmpfs", "rw"]),
    );
    checks.is("unmount", one(sys::umount, point), 0);
    checks.that("it is gone", !has_mount(&read_all("/proc/mounts")));
    checks.that("the old file", stat(&format!("{point}/hidden")).links == 1);
    checks.is("not mounted", one(sys::umount, point), EINVAL);
    let _ = one(sys::unlink, &format!("{point}/hidden"));
    let _ = one(sys::rmdir, point);

    let me = sys::getpid().to_string();
    let mut target = [0; 32];
    let count = sys::readlink(b"/proc/self\0".as_ptr(), &mut target).max(0) as usize;
    checks.that("/proc/self", &target[..count] == me.as_bytes());
    let status = read_all("/proc/self/status");
    let has_pid = String::from_utf8_lossy(&status).contains(&format!("\nPid:\t{me}\n"));
    checks.that("/proc/self/status", has_pid);
    checks.that("listed", list("/proc").iter().any(|(name, _)| *name == me));
    checks.is("no such process", try_open("/proc/999999", RDONLY), ENOENT);
    checks.is(
        "/proc is fixed",
        try_open("/proc/new", WRONLY | CREATE),
        EROFS,
    );
    open_files(checks);
    // This once stopped the whole kernel.
    let path = cstr(b"/proc/self/status");
    let none = [ptr::null()];
    let ran = sys::execve(path.as_ptr(), none.as_ptr(), none.as_ptr());
    checks.is("run a file of /proc", ran, EACCES);
}

/// `/proc/self/fd`, `/dev/stdin`, and the like.
fn open_files(checks: &mut Checks) {
    let link = |path: &str| {
        let mut target = [0; 64];
        let count = sys::readlink(cstr(path.as_bytes()).as_ptr(), &mut target).max(0);
        String::from_utf8_lossy(&target[..count as usize]).into_owned()
    };
    let file = open("/tmp/fs_check/descriptor", RDWR | CREATE | TRUNCATE);
    let path = format!("/proc/self/fd/{file}");
    let _ = sys::write(file, b"0123456789");
    checks.that("ask for an open file", stat(&path).ino == fstat(file).ino);
    let is_link = |mode: u32| mode & 0o170000 == 0o120000;
    checks.that("it is a link", is_link(lstat(&path).mode));
    let _ = seek(file, 4, SET);
    checks.that("open it again", read_all(&path) == b"456789");
    checks.that("listed", {
        let files = list("/proc/self/fd");
        files.iter().any(|(name, _)| *name == file.to_string())
    });
    checks.is(
        "not as a new file",
        try_open(&path, WRONLY | CREATE | EXCLUSIVE),
        EEXIST,
    );
    checks.is(
        "not as a directory",
        try_open(&path, RDONLY | DIRECTORY),
        ENOTDIR,
    );
    checks.is(
        "nothing below it",
        try_open(&format!("{path}/x"), RDONLY),
        ENOTDIR,
    );
    checks.is("nor behind it", one(sys::chdir, &path), ENOTDIR);
    let _ = sys::close(file);
    checks.is("a closed one", try_open(&path, RDONLY), ENOENT);
    let _ = one(sys::unlink, "/tmp/fs_check/descriptor");

    let mut ends = [0; 2];
    let _ = sys::pipe(ends.as_mut_ptr());
    let [output, input] = ends;
    let path = format!("/dev/fd/{output}");
    let kind = stat(&path).mode & 0o170000;
    checks.that(
        "a pipe",
        kind == 0o010000 && link(&path).starts_with("pipe:["),
    );
    checks.is("only for reading", try_open(&path, WRONLY), EACCES);
    let _ = sys::write(input, b"through");
    let _ = sys::close(input);
    checks.that("read from it", read_all(&path) == b"through");
    let _ = sys::close(output);

    let directory = open("/tmp/fs_check", RDONLY);
    let path = format!("/proc/self/fd/{directory}");
    checks.that("a directory", link(&path) == "/tmp/fs_check");
    let old = cwd();
    checks.is("go there", one(sys::chdir, &path), 0);
    checks.that("we are there", cwd() == "/tmp/fs_check");
    let _ = one(sys::chdir, &old);
    let _ = sys::close(directory);
    checks.is("files of others", try_open("/proc/1/fd/0", RDONLY), EACCES);
    checks.that("/dev/stdin", stat("/dev/stdin").ino == fstat(0).ino);
    checks.that("/dev/stdout", link("/dev/stdout") == "/proc/self/fd/1");
}

/// Removes everything below a directory.
fn clear(path: &str) {
    for (name, _) in list(path) {
        if name != "." && name != ".." {
            let inside = format!("{path}/{name}");
            if one(sys::unlink, &inside) != 0 {
                clear(&inside);
                let _ = one(sys::rmdir, &inside);
            }
        }
    }
}

/// The number of a file, or an error. The kernel remembers where a path with several names has led.
fn find(path: &str) -> isize {
    let fd = open(path, ONLY_PATH);
    if fd < 0 {
        return fd as isize;
    }
    let ino = fstat(fd).ino;
    let _ = sys::close(fd);
    ino as isize
}

/// The same with one name at a time, for which nothing is remembered.
fn find_slowly(path: &str) -> isize {
    let mut here = open(".", ONLY_PATH);
    for name in path.split('/') {
        let next = sys::openat(here, cstr(name.as_bytes()).as_ptr(), ONLY_PATH, 0);
        let _ = sys::close(here);
        if next < 0 {
            return next;
        }
        here = next as i32;
    }
    let ino = fstat(here).ino;
    let _ = sys::close(here);
    ino as isize
}

/// Paths lead elsewhere when directories and links move, and nobody may notice that later than at once.
fn ways(checks: &mut Checks) {
    const ROUNDS: usize = 1000;
    const USER: u32 = 1000;
    checks.is("make a directory", mkdir("ways"), 0);
    checks.is("enter it", one(sys::chdir, "ways"), 0);
    let mut seed = 0x2545_f491_u32;
    let mut random = |most: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize % most
    };
    let (mut found, mut changes) = (0, 0);
    let mut mistakes = Vec::new();
    for _ in 0..ROUNDS {
        let mut path = |fewest: usize, names: &[&str]| {
            let count = fewest + random(3);
            let parts: Vec<&str> = (0..count).map(|_| names[random(names.len())]).collect();
            parts.join("/")
        };
        let (one_path, other) = (path(1, &["a", "b", "c"]), path(1, &["a", "b", "c"]));
        let paths = [(); 4].map(|()| path(2, &["a", "a", "b", "b", "c", "c", ".."]));
        let name = cstr(one_path.as_bytes());
        let is_done = match random(9) {
            0 | 1 => mkdir(&one_path) == 0,
            2 => one(sys::rmdir, &one_path) == 0,
            3 | 4 => two(sys::rename, &one_path, &other) == 0,
            5 => two(sys::symlink, ["a", "b", "c"][random(3)], &one_path) == 0,
            6 => one(sys::unlink, &one_path) == 0,
            7 => sys::chmod(name.as_ptr(), [0o755, 0o711, 0o700, 0o070, 0][random(5)]) == 0,
            _ => sys::chown(name.as_ptr(), [0, USER][random(2)], [0, USER][random(2)]) == 0,
        };
        changes += usize::from(is_done);
        for path in &paths {
            for user in [0, USER] {
                let _ = sys::setresuid(0, user, 0);
                // The second one comes from memory.
                let results = [find(path), find(path), find_slowly(path)];
                let _ = sys::setresuid(0, 0, 0);
                found += usize::from(results[0] > 0);
                if results.iter().any(|result| *result != results[2]) && mistakes.len() < 5 {
                    mistakes.push(format!("{path} for {user}: {results:?}"));
                }
            }
        }
    }
    checks.that(
        &format!("always the same {mistakes:?}"),
        mistakes.is_empty(),
    );
    checks.that(
        &format!("{changes} changes, {found} found"),
        changes > ROUNDS / 5 && found > ROUNDS / 2,
    );
    clear(".");

    // Others notice it, too, while somebody goes this way all the time.
    for (directory, text) in [("one", b"1"), ("two", b"2")] {
        let _ = mkdir(directory);
        let _ = create(&format!("{directory}/file"), text);
    }
    let _ = two(sys::symlink, "one", "now");
    let (mut asks, mut answers) = ([0; 2], [0; 2]);
    let _ = (
        sys::pipe(asks.as_mut_ptr()),
        sys::pipe(answers.as_mut_ptr()),
    );
    let walker = sys::fork();
    if walker == 0 {
        let end = millis() + 30_000;
        while matches!(&*read_all("now/file"), b"1" | b"2") {
            if millis() > end {
                sys::exit(1);
            }
        }
        sys::exit(0);
    }
    let reader = sys::fork();
    if reader == 0 {
        let _ = sys::close(asks[1]);
        while sys::read(asks[0], &mut [0]) == 1 {
            let _ = sys::write(answers[1], &read_all("now/file"));
        }
        sys::exit(0);
    }
    let is_noticed = (0..500).all(|round| {
        let (directory, text) = [("one", b"1"), ("two", b"2")][(round + 1) % 2];
        let _ = two(sys::symlink, directory, "next");
        let _ = two(sys::rename, "next", "now");
        let _ = sys::write(asks[1], b"?");
        let mut answer = [0];
        sys::read(answers[0], &mut answer) == 1 && answer == *text && read_all("now/file") == text
    });
    checks.that("a link that changes", is_noticed);
    let _ = one(sys::unlink, "now");
    checks.is("until the end", wait(walker) as isize, 0);
    for fd in asks.into_iter().chain(answers) {
        let _ = sys::close(fd);
    }
    checks.is("and for the other", wait(reader) as isize, 0);

    let _ = (mkdir("one/in"), create("one/in/file", b"old"));
    checks.that("the old directory", read_all("one/in/file") == b"old");
    let _ = (one(sys::unlink, "one/in/file"), one(sys::rmdir, "one/in"));
    // This one gets the number of the old directory, if that is free again.
    let _ = (mkdir("one/other"), mkdir("one/in"));
    let _ = (one(sys::chdir, "one/in"), create("file", b"new"));
    let _ = one(sys::chdir, "../..");
    checks.that("a new one", read_all("one/in/file") == b"new");

    let give = |user| sys::chown(cstr(b"one/in").as_ptr(), user, user);
    let open_as_user = || {
        let _ = sys::setresuid(0, USER, 0);
        let result = try_open("one/in/file", RDONLY);
        let _ = sys::setresuid(0, 0, 0);
        result
    };
    let _ = sys::chmod(cstr(b"one/in").as_ptr(), 0o700);
    checks.is("give it away", give(USER), 0);
    checks.is("for its owner", open_as_user(), 0);
    checks.is("take it back", give(0), 0);
    checks.is("for somebody else", open_as_user(), EACCES);

    checks.is("before a mount", try_open("one/file", RDONLY), 0);
    let texts = [b"none".as_slice(), b"one", b"tmpfs"].map(cstr);
    let mounted = sys::mount(texts[0].as_ptr(), texts[1].as_ptr(), texts[2].as_ptr());
    checks.is("mount something there", mounted, 0);
    checks.is("behind it", try_open("one/file", RDONLY), ENOENT);
    checks.that("something new", create("one/file", b"new"));
    checks.that("it is there", read_all("one/file") == b"new");
    checks.is("unmount it", one(sys::umount, "one"), 0);
    checks.that("the first one is back", read_all("one/file") == b"1");

    const DETACH: usize = 2;
    let mounted = sys::mount(texts[0].as_ptr(), texts[1].as_ptr(), texts[2].as_ptr());
    checks.is("mount it again", mounted, 0);
    checks.that("for a file", create("one/file", b"new"));
    let used = open("one/file", RDONLY);
    checks.that("that is used", used >= 0);
    let detached = sys::umount_with(texts[1].as_ptr(), DETACH);
    checks.is("unmount it all the same", detached, 0);
    checks.that("nobody finds it", read_all("one/file") == b"1");
    let _ = sys::close(used);

    let _ = mkdir("two/one");
    let status = in_child(|| {
        let is_outside = try_open("one/file", RDONLY) == 0;
        let is_inside = one(sys::chdir, "two") == 0 && try_open("one/file", RDONLY) == ENOENT;
        let has_root = one(sys::chroot, "one") == 0 && try_open("/one/file", RDONLY) == ENOENT;
        i32::from(!(is_outside && is_inside && has_root))
    });
    checks.is("the same path from elsewhere", status as isize, 0);
    clear(".");
    let _ = one(sys::chdir, "..");
    checks.is("remove it", one(sys::rmdir, "ways"), 0);
}

fn run_all() -> i32 {
    let mut checks = Checks {
        place: String::new(),
        passed: 0,
        failed: 0,
        tries: 0,
        is_disturbed: false,
    };
    let disk = "/root/fs_check";
    for place in [disk, "/tmp/fs_check"] {
        checks.place = String::from(place);
        checks.is("make the directory", mkdir(place), 0);
        checks.is("enter it", one(sys::chdir, place), 0);
        for group in [
            contents,
            descriptors,
            directories,
            large_directory,
            names,
            ways,
            times,
            locks,
            mappings,
            sharing,
            space,
            sending,
            kernel_memory,
        ] {
            checks.run(group);
        }
        checks.is("nothing is left", list(".").len() as isize, 2);
        let _ = one(sys::chdir, "/");
    }
    checks.place = String::from("the system");
    pipes(&mut checks);
    system(&mut checks, disk);
    for place in [disk, "/tmp/fs_check"] {
        checks.is("remove the directory", one(sys::rmdir, place), 0);
    }
    print(&format!(
        "fs_check: {} passed, {} failed\n",
        checks.passed, checks.failed
    ));
    i32::from(checks.failed != 0)
}

/// What is in files must not fill the memory that the kernel has for itself: the system stops
/// without it.
fn kernel_memory(checks: &mut Checks) {
    const SIZE: usize = 32 * MIB;
    let used = || memory_info("HeapUsed:");
    let before = used();
    checks.that("write a large file", write_pattern("large", SIZE));
    let fd = open("large", 0);
    checks.is("save it", sys::fsync(fd), 0);
    let _ = sys::close(fd);
    let taken = used().saturating_sub(before);
    checks.that(
        &format!("the kernel keeps its memory ({taken} KiB)"),
        taken < SIZE / 1024 / 8,
    );
    checks.is("remove it", one(sys::unlink, "large"), 0);
}

/// The time must grow with the size, not faster.
fn measure() -> i32 {
    let mut ok = true;
    for size in [25, 50, 100] {
        let start = millis();
        ok &= write_pattern("/root/fs_big", size * MIB);
        let written = millis();
        ok &= has_pattern("/root/fs_big", size * MIB);
        print(&format!(
            "fs_check: {size} MiB written in {} ms, read in {} ms\n",
            written - start,
            millis() - written
        ));
    }
    let start = millis();
    ok &= one(sys::unlink, "/root/fs_big") == 0;
    print(&format!("fs_check: deleted in {} ms\n", millis() - start));
    print(if ok {
        "fs_check: big files are correct\n"
    } else {
        "fs_check: FAILED: big files\n"
    });
    i32::from(!ok)
}

/// Saves files, and then keeps writing others until the power goes.
fn save() -> i32 {
    let _ = mkdir("/root/fs_power");
    let ok = write_pattern("/root/fs_power/saved", 4 * MIB);
    print(if ok {
        "fs_check: saved, cut the power now\n"
    } else {
        "fs_check: FAILED: save\n"
    });
    let mut round = 0;
    loop {
        for index in 0..20 {
            let name = format!("/root/fs_power/{index}");
            let _ = create(&name, &vec![round as u8; 5000 * index]);
            if (index + round) % 3 == 0 {
                let _ = one(sys::unlink, &name);
            }
        }
        round += 1;
    }
}

fn verify() -> i32 {
    let ok = has_pattern("/root/fs_power/saved", 4 * MIB) && create("/root/fs_power/new", b"x");
    print(if ok {
        "fs_check: the saved file survived\n"
    } else {
        "fs_check: FAILED: the saved file is damaged\n"
    });
    i32::from(!ok)
}

const KEPT: &str = "/root/fs_kept";

/// Leaves files of all kinds, which `kept` looks for after the computer was started again.
fn keep() -> i32 {
    let path = |name: &str| format!("{KEPT}/{name}");
    let c_path = |name: &str| cstr(path(name).as_bytes());
    let (file, removed) = (path("file"), path("removed"));
    let fd = |name: &str| open(&path(name), RDWR);
    let mut ok = mkdir(KEPT) == 0;
    ok &= write_pattern(&path("first name"), MIB);
    ok &= two(sys::rename, &path("first name"), &file) == 0;
    ok &= two(sys::link, &file, &path("link")) == 0;
    ok &= sys::symlink(c"file".as_ptr().cast(), c_path("symlink").as_ptr()) == 0;
    ok &= create(&removed, b"x") && one(sys::unlink, &removed) == 0;
    ok &= sys::mkdir(c_path("directory").as_ptr(), 0o700) == 0;
    ok &= create(&path("directory/inside"), b"inside");
    ok &= create(&path("short"), b"a longer text");
    let short = fd("short");
    ok &= sys::ftruncate(short, 8) == 0 && sys::ftruncate(short, 3 * MIB as i64) == 0;
    let _ = sys::close(short);
    ok &= sys::chown(c_path("file").as_ptr(), 1234, 5678) == 0;
    ok &= sys::chmod(c_path("file").as_ptr(), 0o4751) == 0;
    let times = [duration_of(1_000_000_000), duration_of(1_100_000_000)];
    ok &= sys::utimensat(-100, c_path("file").as_ptr(), times.as_ptr(), 0) == 0;
    let _ = sys::sync();
    print(if ok {
        "fs_check: left files for the next start\n"
    } else {
        "fs_check: FAILED: keep\n"
    });
    i32::from(!ok)
}

fn duration_of(seconds: i64) -> sys::Timespec {
    sys::Timespec {
        tv_sec: seconds,
        tv_nsec: 0,
    }
}

fn kept() -> i32 {
    let mut checks = Checks {
        place: String::from("kept"),
        passed: 0,
        failed: 0,
        tries: 0,
        is_disturbed: false,
    };
    let path = |name: &str| format!("{KEPT}/{name}");
    let file = stat(&path("file"));
    checks.that("contents", has_pattern(&path("file"), MIB));
    checks.that("owner", file.owner == (1234, 5678));
    checks.that("mode", file.mode == 0o104751);
    checks.is("time", file.mtime.0 as isize, 1_100_000_000);
    checks.is("two names", file.links as isize, 2);
    checks.that("the other name", stat(&path("link")).ino == file.ino);
    checks.that("a link leads there", stat(&path("symlink")).ino == file.ino);
    checks.that(
        "a private directory",
        stat(&path("directory")).mode == 0o40700,
    );
    checks.that(
        "a file in it",
        read_all(&path("directory/inside")) == b"inside",
    );
    let short = read_all(&path("short"));
    let is_right = short.len() == 3 * MIB
        && short.starts_with(b"a longer")
        && short[8..].iter().all(|byte| *byte == 0);
    checks.that("a hole", is_right);
    let mut names: Vec<String> = list(KEPT).into_iter().map(|(name, _)| name).collect();
    names.sort();
    let expected = [".", "..", "directory", "file", "link", "short", "symlink"];
    checks.that("nothing else", names == expected);
    print(&format!(
        "fs_check: {} passed, {} failed after a restart\n",
        checks.passed, checks.failed
    ));
    i32::from(checks.failed != 0)
}

/// Leaves files with holes and reserved space on the disk, for `e2fsck` on another system.
fn leave_holes() -> i32 {
    const HOLE: i32 = 3;
    let mut ok = true;
    for (index, start) in [0, 5000, 64 * 1024, 700_000].into_iter().enumerate() {
        let path = format!("/root/holes{index}");
        ok &= write_pattern(&path, 4 * MIB);
        let fd = open(&path, RDWR);
        ok &= sys::fallocate(fd, HOLE, start, 3 * MIB as i64 - 777) == 0;
        ok &= sys::fallocate(fd, 0, 2 * MIB as i64, 3 * MIB as i64) == 0;
        ok &= sys::fsync(fd) == 0;
        let _ = sys::close(fd);
    }
    let _ = sys::sync();
    print(if ok {
        "fs_check: left files with holes\n"
    } else {
        "fs_check: FAILED: holes\n"
    });
    i32::from(!ok)
}

fn main(args: &[&[u8]]) -> i32 {
    if sys::getuid() != 0 {
        print("fs_check: run this as root\n");
        return 2;
    }
    match args.get(1).copied() {
        None => run_all(),
        Some(b"big") => measure(),
        Some(b"holes") => leave_holes(),
        Some(b"keep") => keep(),
        Some(b"kept") => kept(),
        Some(b"save") => save(),
        Some(b"verify") => verify(),
        Some(_) => {
            print("usage: fs_check [big|holes|keep|kept|save|verify]\n");
            2
        }
    }
}

ristux_userland::program_main!(main);
