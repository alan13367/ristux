//! Checks volumes with FAT and exFAT: what programs can do with them, what they cannot, and that
//! everything is there after they were mounted again. Run it as root.
//!
//! `fat_check <vfat|exfat> <device>` needs an empty volume, and leaves files on it.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String, vec, vec::Vec};
use ristux_userland::{
    checks::{self, Checks, exited, print, spawn, wait},
    installer_support::{self as inst, cstr},
    sys,
};

const EPERM: isize = -1;
const ENOENT: isize = -2;
const EACCES: isize = -13;
const EBUSY: isize = -16;
const EEXIST: isize = -17;
const ENODEV: isize = -19;
const EISDIR: isize = -21;
const EINVAL: isize = -22;
const ENOSPC: isize = -28;
const EROFS: isize = -30;
const ENAMETOOLONG: isize = -36;
const ENOTEMPTY: isize = -39;
const EOPNOTSUPP: isize = -95;

const READ_ONLY: usize = 1;
const NO_SETUID: usize = 2;
const NO_PROGRAMS: usize = 8;
const DETACH: usize = 2;

const POINT: &str = "/tmp/fat_check";
const KIB: usize = 1024;
const MIB: usize = 1 << 20;
const CREATE: i32 = 0o100;
const EXCLUSIVE: i32 = 0o200;

fn place(name: &str) -> Vec<u8> {
    let mut path = format!("{POINT}/{name}").into_bytes();
    path.push(0);
    path
}

fn open(name: &str, flags: i32) -> isize {
    sys::open(place(name).as_ptr(), flags, 0o644)
}

/// Opens a file, and closes it again.
fn opens(name: &str, flags: i32) -> isize {
    let file = open(name, flags);
    if file >= 0 {
        let _ = sys::close(file as i32);
    }
    file.min(0)
}

fn mount(device: &str, kind: &str, flags: usize, options: &str) -> isize {
    let [device, kind, options] = [device, kind, options].map(|text| cstr(text.as_bytes()));
    sys::mount_with(
        device.as_ptr(),
        cstr(POINT.as_bytes()).as_ptr(),
        kind.as_ptr(),
        flags,
        options.as_ptr(),
    )
}

fn unmount(flags: usize) -> isize {
    sys::umount_with(cstr(POINT.as_bytes()).as_ptr(), flags)
}

fn pattern(len: usize, seed: usize) -> Vec<u8> {
    let mut state = seed as u32 | 1;
    let next = |_| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state as u8
    };
    (0..len).map(next).collect()
}

fn read(name: &str) -> Option<Vec<u8>> {
    let path = format!("{POINT}/{name}");
    inst::read_file(path.as_bytes())
}

fn put(name: &str, data: &[u8]) -> bool {
    let path = format!("{POINT}/{name}");
    inst::write_file(path.as_bytes(), data, 0o644)
}

#[derive(Default)]
struct Stat {
    mode: u32,
    user: u32,
    group: u32,
    size: u64,
    modified: u64,
}

fn stat(name: &str) -> Stat {
    let mut data = [0; 144];
    if sys::stat(place(name).as_ptr(), data.as_mut_ptr()) != 0 {
        return Stat::default();
    }
    let field = |at: usize, len: usize| {
        let bytes = data[at..at + len].iter().rev();
        bytes.fold(0, |value, byte| value << 8 | u64::from(*byte))
    };
    Stat {
        mode: field(24, 4) as u32,
        user: field(28, 4) as u32,
        group: field(32, 4) as u32,
        size: field(48, 8),
        modified: field(88, 8),
    }
}

/// The names in a directory.
fn list(name: &str) -> Vec<String> {
    let directory = open(name, 0) as i32;
    let mut names = Vec::new();
    let mut data = vec![0u8; 16 * KIB];
    while let len @ 1.. = sys::getdents64(directory, &mut data) {
        let mut rest = &data[..len as usize];
        while rest.len() > 19 {
            let size = usize::from(u16::from_le_bytes([rest[16], rest[17]]));
            let name = rest[19..size].split(|byte| *byte == 0).next();
            names.push(String::from_utf8_lossy(name.unwrap_or_default()).into_owned());
            rest = &rest[size..];
        }
    }
    let _ = sys::close(directory);
    names.sort_unstable();
    names
}

fn free_blocks() -> u64 {
    let mut stats = sys::StatFs::default();
    let _ = sys::statfs(place("").as_ptr(), &mut stats);
    stats.f_bfree as u64
}

fn main(args: &[&[u8]]) -> i32 {
    let [_, kind, device] = args else {
        print("usage: fat_check <vfat|exfat> <device>\n");
        return 2;
    };
    let kind = String::from_utf8_lossy(kind).into_owned();
    let device = String::from_utf8_lossy(device).into_owned();
    let mut checks = Checks::new("fat_check", false);
    let _ = sys::mkdir(cstr(POINT.as_bytes()).as_ptr(), 0o755);
    mounting(&mut checks, &kind, &device);
    checks.is("mount", mount(&device, &kind, 0, "umask=022"), 0);
    names(&mut checks);
    refusals(&mut checks);
    contents(&mut checks);
    mapping(&mut checks);
    deleted(&mut checks);
    full(&mut checks);
    at_the_same_time(&mut checks);
    again(&mut checks, &kind, &device);
    checks.finish()
}

fn mounting(checks: &mut Checks, kind: &str, device: &str) {
    let other = if kind == "vfat" { "exfat" } else { "vfat" };
    checks.is("the other kind", mount(device, other, 0, ""), EINVAL);
    checks.is("an unknown kind", mount(device, "nosuch", 0, ""), ENODEV);
    for options in [
        "nosuch=1",
        "uid=x",
        "umask=1000",
        "umask=9",
        "time_offset=1441",
    ] {
        let name = format!("options {options}");
        checks.is(&name, mount(device, kind, 0, options), EINVAL);
    }
    checks.is("unknown flags", mount(device, kind, 32, ""), EINVAL);
    checks.is(
        "options without use",
        mount("none", "tmpfs", 0, "uid=5"),
        EINVAL,
    );

    let options = "uid=1000,gid=5,fmask=0137,dmask=0027";
    let flags = NO_SETUID | NO_PROGRAMS;
    checks.is("with an owner", mount(device, kind, flags, options), 0);
    checks.is("mount it twice", mount(device, kind, 0, ""), EBUSY);
    let list = inst::read_file(b"/proc/mounts").unwrap_or_default();
    let line = format!(
        "{device} {POINT} {kind} rw,nosuid,noexec,uid=1000,gid=5,fmask=0137,dmask=0027 0 0"
    );
    let is_listed = String::from_utf8_lossy(&list)
        .lines()
        .any(|found| found == line);
    checks.that("in /proc/mounts", is_listed);
    checks.that("write as an owner", put("owned", b"#!/bin/sh\n"));
    let of = |stat: Stat| (stat.user, stat.group, stat.mode & 0o7777);
    checks.that("rights of files", of(stat("owned")) == (1000, 5, 0o640));
    checks.that("rights of directories", of(stat("")) == (1000, 5, 0o750));
    checks.is("unmount", unmount(0), 0);

    let flags = NO_PROGRAMS;
    checks.is("without programs", mount(device, kind, flags, ""), 0);
    let path = place("owned");
    let arguments = [path.as_ptr(), core::ptr::null()];
    let none = [core::ptr::null()];
    let result = sys::execve(path.as_ptr(), arguments.as_ptr(), none.as_ptr());
    checks.is("start one", result, EACCES);
    checks.is("unmount again", unmount(0), 0);

    checks.is("only for reading", mount(device, kind, READ_ONLY, ""), 0);
    checks.is("read there", opens("owned", 0), 0);
    checks.is("write there", opens("owned", 1), EROFS);
    checks.is("create there", opens("new", CREATE | 1), EROFS);
    checks.is("delete there", sys::unlink(place("owned").as_ptr()), EROFS);
    checks.is(
        "make a directory there",
        sys::mkdir(place("new").as_ptr(), 0o755),
        EROFS,
    );
    checks.is(
        "truncate there",
        sys::truncate(place("owned").as_ptr(), 0),
        EROFS,
    );
    checks.is("unmount after that", unmount(0), 0);

    // It only goes away once nobody has the file.
    checks.is("mount for later", mount(device, kind, 0, ""), 0);
    let file = open("owned", 2) as i32;
    checks.is("unmount while it is used", unmount(0), EBUSY);
    checks.is("detach", unmount(DETACH), 0);
    checks.is("no path leads there", opens("owned", 0), ENOENT);
    checks.is("still used", mount(device, kind, 0, ""), EBUSY);
    checks.is("write to it", sys::write(file, b"later"), 5);
    let _ = sys::close(file);
    let mut result = EBUSY;
    for _ in 0..100 {
        result = mount(device, kind, 0, "");
        if result != EBUSY {
            break;
        }
        let _ = checks::sleep(50);
    }
    checks.is("mount after that", result, 0);
    checks.that(
        "what was written",
        read("owned").as_deref() == Some(b"latern/sh\n"),
    );
    let _ = sys::unlink(place("owned").as_ptr());
    checks.is("unmount at last", unmount(0), 0);
}

fn names(checks: &mut Checks) {
    let make = |name: &str| sys::mkdir(place(name).as_ptr(), 0o755);
    let rename = |from: &str, to: &str| sys::rename(place(from).as_ptr(), place(to).as_ptr());
    checks.is("make a directory", make("Ein Verzeichnis"), 0);
    checks.is("other letters", make("ein VERZEICHNIS"), EEXIST);
    checks.that("a file", put("Ein Verzeichnis/Größe.text", b"one"));
    checks.that(
        "find it with other letters",
        read("EIN VERZEICHNIS/GRÖSSE.TEXT").is_none()
            && read("EIN VERZEICHNIS/GRÖßE.TEXT").as_deref() == Some(b"one"),
    );
    checks.is(
        "only new ones",
        opens("Ein Verzeichnis/größe.TEXT", CREATE | EXCLUSIVE | 1),
        EEXIST,
    );
    checks.is(
        "change the letters of a name",
        rename("Ein Verzeichnis/Größe.text", "Ein Verzeichnis/größe.Text"),
        0,
    );
    checks.is(
        "remove a full directory",
        sys::rmdir(place("Ein Verzeichnis").as_ptr()),
        ENOTEMPTY,
    );
    checks.is(
        "a directory into itself",
        rename("Ein Verzeichnis", "Ein Verzeichnis/x"),
        EINVAL,
    );
    checks.that("another file", put("two", b"two"));
    checks.is("replace it", rename("Ein Verzeichnis/größe.Text", "two"), 0);
    checks.that("the replacement", read("two").as_deref() == Some(b"one"));
    checks.is("rename a directory", rename("Ein Verzeichnis", "b"), 0);
    checks.is("remove it", sys::rmdir(place("b").as_ptr()), 0);
    checks.is("it is gone", opens("b", 0), ENOENT);
    for name in ["a:b", "a*b", "a?b", "a\"b", "a|b", "a\\b", "a<b", "a\x01b"] {
        let title = format!("name {name:?}");
        checks.is(&title, opens(name, CREATE | 1), EINVAL);
    }
    let long = "x".repeat(255);
    checks.is("the longest name", opens(&long, CREATE | 1), 0);
    checks.is(
        "one that is too long",
        opens(&format!("{long}x"), CREATE | 1),
        ENAMETOOLONG,
    );
    let _ = sys::unlink(place(&long).as_ptr());

    // More than one cluster of a directory.
    checks.is("a directory for many", make("many"), 0);
    let name = |index: usize| format!("many/A file with a long name, number {index}");
    let made = (0..500).filter(|index| put(&name(*index), name(*index).as_bytes()));
    checks.is("many files", made.count() as isize, 500);
    let odd = (1..500).step_by(2);
    let removed = odd.filter(|index| sys::unlink(place(&name(*index)).as_ptr()) == 0);
    checks.is("remove half of them", removed.count() as isize, 250);
    let left = (0..500).filter(|index| {
        let found = read(&name(*index));
        found.is_some_and(|found| found == name(*index).as_bytes())
    });
    checks.is("the other half", left.count() as isize, 250);
}

/// What these volumes cannot have.
fn refusals(checks: &mut Checks) {
    let two = place("two");
    let new = place("new");
    checks.is(
        "symbolic link",
        sys::symlink(two.as_ptr(), new.as_ptr()),
        EPERM,
    );
    checks.is("hard link", sys::link(two.as_ptr(), new.as_ptr()), EPERM);
    checks.is("change the owner", sys::chown(two.as_ptr(), 7, 7), EPERM);
    checks.is("keep the owner", sys::chown(two.as_ptr(), 0, 0), 0);
    checks.is("no right to write", sys::chmod(two.as_ptr(), 0o555), 0);
    checks.that("it is gone", stat("two").mode & 0o777 == 0o555);
    checks.is("give it back", sys::chmod(two.as_ptr(), 0o755), 0);
    checks.is("other rights", sys::chmod(two.as_ptr(), 0o4600), 0);
    checks.that("stay as they are", stat("two").mode & 0o7777 == 0o755);
    checks.is("open a directory to write", opens("many", 1), EISDIR);
    let file = open("two", 2) as i32;
    const PUNCH: i32 = 3;
    checks.is("a hole", sys::fallocate(file, PUNCH, 0, 4096), EOPNOTSUPP);
    let _ = sys::close(file);
}

fn contents(checks: &mut Checks) {
    const LEN: usize = 3 * MIB;
    let file = open("contents", CREATE | 2) as i32;
    let mut expected = vec![0u8; LEN];
    let mut end = 0;
    let mut state = 1u32;
    let mut random = |most: usize| {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (state >> 8) as usize % most
    };
    let mut is_right = true;
    for round in 0..300 {
        let len = 1 + random(if round % 10 == 0 { 200 * KIB } else { 6000 });
        let at = random(LEN - len);
        if round % 25 == 24 {
            // Shorter, and longer again: what was cut off has to be zero then.
            let new = random(LEN);
            is_right &= sys::ftruncate(file, new as i64) == 0;
            expected[new.min(end)..].fill(0);
            end = new;
        }
        let data = pattern(len, round);
        is_right &= sys::pwrite64(file, &data, at as i64) == len as isize;
        expected[at..at + len].copy_from_slice(&data);
        end = end.max(at + len);
        let len = 1 + random(9000);
        let at = random(LEN);
        let mut found = vec![0; len];
        let count = sys::pread64(file, &mut found, at as i64).max(0) as usize;
        is_right &= count == len.min(end.saturating_sub(at));
        is_right &= found[..count] == expected[at.min(end)..][..count];
    }
    checks.that("write and read anywhere", is_right);
    checks.is("save it", sys::fsync(file), 0);
    let _ = sys::close(file);
    let whole = read("contents").unwrap_or_default();
    checks.that("all of it", whole == expected[..end]);

    let file = open("reserved", CREATE | 2) as i32;
    checks.is(
        "reserve room",
        sys::fallocate(file, 0, 0, 5 * MIB as i64),
        0,
    );
    checks.is("its size", stat("reserved").size as isize, 5 * MIB as isize);
    let mut data = vec![1; 4096];
    let _ = sys::pread64(file, &mut data, 4 * MIB as i64 + 5);
    checks.that("zeros", data.iter().all(|byte| *byte == 0));
    let _ = sys::close(file);
    let times = [
        sys::Timespec {
            tv_sec: 1_600_000_000,
            tv_nsec: 0,
        },
        sys::Timespec {
            tv_sec: 1_700_000_001,
            tv_nsec: 0,
        },
    ];
    let result = sys::utimensat(-100, place("reserved").as_ptr(), times.as_ptr(), 0);
    checks.is("set the times", result, 0);
    let time = stat("reserved").modified;
    checks.that(
        "the time, to two seconds",
        (1_700_000_000..=1_700_000_001).contains(&time),
    );
}

fn mapping(checks: &mut Checks) {
    const PROT_BOTH: i32 = 3;
    const SHARED: i32 = 1;
    const SYNC: i32 = 4;
    let len = 64 * KIB;
    let first = pattern(len, 77);
    let is_put = put("mapped", &first);
    let file = open("mapped", 2) as i32;
    let start = sys::mmap(0, len, PROT_BOTH, SHARED, file, 0);
    checks.that("map a file", is_put && start > 0);
    if start <= 0 {
        return;
    }
    // SAFETY: this is the memory that was just mapped, and nothing else uses it.
    let memory = unsafe { core::slice::from_raw_parts_mut(start as *mut u8, len) };
    checks.that("read it there", *memory == first[..]);
    memory[5000..5005].copy_from_slice(b"HELLO");
    let mut found = [0; 5];
    let _ = sys::pread64(file, &mut found, 5000);
    checks.that("others see changes", found == *b"HELLO");
    let _ = sys::pwrite64(file, b"back", 9000);
    checks.that("and the other way", memory[9000..9004] == *b"back");
    checks.is("msync", sys::msync(start as usize, len, SYNC), 0);
    memory[60_000..60_004].copy_from_slice(b"last");
    let _ = sys::munmap(start as usize, len);
    let _ = sys::close(file);
}

/// Files that are open stay until they are closed.
fn deleted(checks: &mut Checks) {
    let before = free_blocks();
    let data = pattern(MIB, 9);
    let is_put = put("gone", &data);
    let file = open("gone", 2) as i32;
    checks.that("a file to delete", is_put && file >= 0);
    checks.is("delete it", sys::unlink(place("gone").as_ptr()), 0);
    checks.is("no name", opens("gone", 0), ENOENT);
    checks.that("a new one with this name", put("gone", b"new"));
    let mut found = vec![0; 1000];
    let _ = sys::pread64(file, &mut found, 500_000);
    checks.that("the old one is there", found == data[500_000..501_000]);
    checks.is("write to it", sys::pwrite64(file, b"x", 2 << 20), 1);
    let _ = sys::close(file);
    checks.that("the new one, too", read("gone").as_deref() == Some(b"new"));
    let _ = sys::unlink(place("gone").as_ptr());
    let _ = sys::sync();
    checks.is(
        "all room is back",
        free_blocks() as isize - before as isize,
        0,
    );
}

fn full(checks: &mut Checks) {
    let before = free_blocks();
    let file = open("full", CREATE | 1) as i32;
    let data = pattern(MIB, 3);
    let mut written = 0u64;
    let result = loop {
        match sys::write(file, &data) {
            count if count > 0 => written += count as u64,
            error => break error,
        }
    };
    checks.is("write until it is full", result, ENOSPC);
    checks.is("nothing is free", free_blocks() as isize, 0);
    checks.is("the size", stat("full").size as isize, written as isize);
    checks.is(
        "no room for a directory",
        sys::mkdir(place("d").as_ptr(), 0o755),
        ENOSPC,
    );
    let _ = sys::close(file);
    checks.is("delete it", sys::unlink(place("full").as_ptr()), 0);
    // Room that was freed can be used at once.
    checks.that("write after that", put("full", &data));
    checks.that("read it", read("full").as_deref() == Some(&data[..]));
    let _ = sys::unlink(place("full").as_ptr());
    let _ = sys::sync();
    checks.is("all is free", free_blocks() as isize - before as isize, 0);
}

fn at_the_same_time(checks: &mut Checks) {
    let work = |worker: usize| {
        let name = |round: usize| format!("many/worker {worker} file {round}");
        for round in 0..40 {
            let data = pattern(20_000 + round * 1000, worker * 100 + round);
            if !put(&name(round), &data) || read(&name(round)).as_deref() != Some(&data[..]) {
                return 1;
            }
            if round % 3 == 2 && sys::unlink(place(&name(round - 1)).as_ptr()) != 0 {
                return 2;
            }
            let (from, to) = (place(&name(round)), place(&format!("{worker} {round}")));
            if round % 5 == 4 && round % 3 != 1 && sys::rename(from.as_ptr(), to.as_ptr()) != 0 {
                return 3;
            }
        }
        0
    };
    let jobs: Vec<isize> = (0..4).map(|worker| spawn(|| work(worker))).collect();
    let results: Vec<i32> = jobs.into_iter().map(|job| wait(job, 0).1).collect();
    let is_right = results.iter().all(|status| *status == exited(0));
    checks.that(&format!("four at the same time ({results:x?})"), is_right);
}

fn again(checks: &mut Checks, kind: &str, device: &str) {
    let files = [
        "contents",
        "reserved",
        "mapped",
        "two",
        "many/worker 0 file 0",
    ];
    let before = (files.map(read), list(""), list("many"));
    checks.is("unmount all of it", unmount(0), 0);
    checks.is("mount it again", mount(device, kind, 0, ""), 0);
    let after = (files.map(read), list(""), list("many"));
    checks.that("the same files", before.0 == after.0);
    checks.that("the same names", (before.1, before.2) == (after.1, after.2));
    let mapped = read("mapped").unwrap_or_default();
    checks.that(
        "what a mapping has changed",
        mapped.get(60_000..60_004) == Some(b"last") && mapped.get(5000..5005) == Some(b"HELLO"),
    );
    checks.is("unmount for good", unmount(0), 0);
}

ristux_userland::program_main!(main);
