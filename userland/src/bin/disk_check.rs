//! Checks disks: reading and writing at any position, their ends, partitions, and that
//! they do not get in the way of each other. Run it as root.
//!
//! `disk_check <copy> <disk>...` destroys what is on the disks. The first one holds a copy
//! of the system, which is mounted and changed.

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
const ENXIO: isize = -6;
const EBADF: isize = -9;
const EFAULT: isize = -14;
const ENOTBLK: isize = -15;
const EBUSY: isize = -16;
const EINVAL: isize = -22;
const ENOTTY: isize = -25;
const ENOSPC: isize = -28;
const EROFS: isize = -30;

const HDIO_GET_IDENTITY: usize = 0x030d;
const BLKROSET: usize = 0x125d;
const BLKROGET: usize = 0x125e;
const BLKSSZGET: usize = 0x1268;

const SECTOR: usize = 512;
const MIB: usize = 1 << 20;
const POINT: &str = "/tmp/disk_check";

fn main(args: &[&[u8]]) -> i32 {
    let names: Vec<String> = args[1..]
        .iter()
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect();
    let Some((copy, disks)) = names.split_first() else {
        print("usage: disk_check <copy of the system, or -> <disk to destroy>...\n");
        return 2;
    };
    let mut checks = Checks::new("disk_check", false);
    let devices = text("/proc/devices.txt");
    for name in names.iter().filter(|name| *name != "-") {
        let is_listed = devices
            .lines()
            .any(|line| line.starts_with(&format!("disk\t{name}\t")));
        checks.that(&format!("{name}: in /proc/devices.txt"), is_listed);
    }
    if copy != "-" {
        second_system(&mut checks, copy);
    }
    for name in disks {
        let Some(disk) = inst::open(format!("/dev/{name}").as_bytes(), inst::O_RDWR) else {
            checks.that(&format!("{name}: open"), false);
            continue;
        };
        bytes(&mut checks, name, disk);
        requests(&mut checks, name, disk);
        partitions(&mut checks, name, disk);
        encrypted(&mut checks, name, disk);
        let _ = sys::close(disk);
    }
    at_the_same_time(&mut checks, disks);
    checks.finish()
}

fn text(path: &str) -> String {
    let content = inst::read_file(path.as_bytes()).unwrap_or_default();
    String::from_utf8_lossy(&content).into_owned()
}

fn pattern(len: usize, seed: usize) -> Vec<u8> {
    let mut state = seed as u32 | 1;
    let next = |_| {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (state >> 16) as u8
    };
    (0..len).map(next).collect()
}

/// Reads until the buffer is full or nothing is left.
fn read_at(fd: i32, at: usize, len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    let mut done = 0;
    while done < len {
        let count = sys::pread64(fd, &mut data[done..], (at + done) as i64);
        if count <= 0 {
            break;
        }
        done += count as usize;
    }
    data.truncate(done);
    data
}

fn write_at(fd: i32, at: usize, data: &[u8]) -> isize {
    sys::pwrite64(fd, data, at as i64)
}

fn bytes(checks: &mut Checks, name: &str, disk: i32) {
    let size = inst::block_size_bytes(disk).unwrap_or(0) as usize;
    let in_list = text("/proc/partitions").lines().any(|line| {
        let mut fields = line.split_whitespace().skip(2);
        fields.next() == Some(&format!("{}", size / 1024)) && fields.next() == Some(name)
    });
    checks.that(&format!("{name}: size in /proc/partitions"), in_list);

    // Whole sectors, parts of them, and more than a disk moves with one command.
    for (at, len) in [
        (0, SECTOR),
        (SECTOR - 1, 2),
        (3 * 4096 + 5, 1026),
        (MIB - 7, 3 * MIB + 11),
        (8 * MIB, 65 * 1024),
    ] {
        let before = read_at(disk, at.saturating_sub(1), 1);
        let after = read_at(disk, at + len, 1);
        let data = pattern(len, at + len);
        let name = format!("{name}: {len} bytes at {at}");
        checks.is(&name, write_at(disk, at, &data), len as isize);
        checks.that(
            &format!("{name}, read again"),
            read_at(disk, at, len) == data,
        );
        checks.that(
            &format!("{name}, what is around them"),
            (at == 0 || read_at(disk, at - 1, 1) == before) && read_at(disk, at + len, 1) == after,
        );
    }

    let end = pattern(20, size);
    let name = |what: &str| format!("{name}: {what}");
    checks.is(
        &name("write at the end"),
        write_at(disk, size - 10, &end),
        10,
    );
    checks.that(
        &name("read at the end"),
        read_at(disk, size - 10, 20) == end[..10],
    );
    checks.is(
        &name("write after the end"),
        write_at(disk, size, &end),
        ENOSPC,
    );
    checks.is(
        &name("read after the end"),
        read_at(disk, size, 20).len() as isize,
        0,
    );
    let far = write_at(disk, i64::MAX as usize - 100, &end);
    checks.that(&name("write far after the end"), far < 0);
    checks.is(&name("fsync"), sys::fsync(disk), 0);
}

fn requests(checks: &mut Checks, name: &str, disk: i32) {
    // Those on USB have the same names, but do not answer questions for ATA disks.
    let list = inst::read_file(b"/proc/devices.txt").unwrap_or_default();
    let is_sata = String::from_utf8_lossy(&list).lines().any(|line| {
        let mut words = line.split('\t');
        words.next() == Some("disk") && words.next() == Some(name) && words.nth(2) == Some("sata")
    });
    let name = |what: &str| format!("{name}: {what}");
    let ask = |request| {
        let mut answer = 77u32;
        let result = sys::ioctl(disk, request, &raw mut answer as usize);
        (result, answer)
    };
    checks.that(&name("BLKSSZGET"), ask(BLKSSZGET) == (0, SECTOR as u32));
    let mut identity = [0u8; SECTOR];
    checks.is(
        &name("HDIO_GET_IDENTITY"),
        sys::ioctl(disk, HDIO_GET_IDENTITY, identity.as_mut_ptr() as usize),
        if is_sata { 0 } else { ENOTTY },
    );

    let protect = |is_read_only: u32| sys::ioctl(disk, BLKROSET, &raw const is_read_only as usize);
    checks.that(&name("BLKROGET"), ask(BLKROGET) == (0, 0));
    checks.is(&name("BLKROSET"), protect(1), 0);
    checks.that(
        &name("BLKROGET of a protected disk"),
        ask(BLKROGET) == (0, 1),
    );
    let before = read_at(disk, 100, 4);
    checks.is(
        &name("write to a protected disk"),
        write_at(disk, 100, b"text"),
        EPERM,
    );
    checks.that(&name("it is unchanged"), read_at(disk, 100, 4) == before);
    checks.is(&name("BLKROSET back"), protect(0), 0);
    checks.is(&name("write again"), write_at(disk, 100, b"text"), 4);

    let null = inst::open(b"/dev/null", inst::O_RDWR).unwrap_or(-1);
    for request in [BLKSSZGET, BLKROGET, BLKROSET, HDIO_GET_IDENTITY] {
        let result = sys::ioctl(null, request, identity.as_mut_ptr() as usize);
        checks.is(&name("request to something else"), result, ENOTTY);
    }
    let _ = sys::close(null);
}

fn partitions(checks: &mut Checks, name: &str, disk: i32) {
    // The old kind of table: a type, the first sector, and the number of sectors.
    let mut table = [0u8; SECTOR];
    for (index, start, sectors) in [(0, 2048u32, 100u32), (2, 4096, 2048)] {
        let entry = &mut table[446 + 16 * index..][..16];
        entry[4] = 0x83;
        entry[8..12].copy_from_slice(&start.to_le_bytes());
        entry[12..].copy_from_slice(&sectors.to_le_bytes());
    }
    table[510..].copy_from_slice(&[0x55, 0xaa]);
    let _ = write_at(disk, 0, &table);
    let title = |what: &str| format!("{name}: {what}");
    checks.that(
        &title("read the partitions"),
        inst::refresh_partitions(disk),
    );

    let path = |number| inst::partition_path(format!("/dev/{name}").as_bytes(), number);
    checks.that(
        &title("no partition 2"),
        inst::open(&path(2), inst::O_RDWR).is_none(),
    );
    let (Some(first), Some(third)) = (
        inst::open(&path(1), inst::O_RDWR),
        inst::open(&path(3), inst::O_RDWR),
    ) else {
        checks.that(&title("open the partitions"), false);
        return;
    };
    checks.that(
        &title("sizes"),
        [first, third].map(inst::block_size_bytes) == [Some(100 * 512), Some(MIB as u64)],
    );
    let behind = read_at(disk, 2148 * SECTOR, 100);
    let data = pattern(200, 5);
    let end = 100 * SECTOR;
    checks.is(
        &title("end of a partition"),
        write_at(first, end - 100, &data),
        100,
    );
    checks.is(
        &title("after a partition"),
        write_at(first, end, &data),
        ENOSPC,
    );
    checks.that(
        &title("where it is on the disk"),
        read_at(disk, 2148 * SECTOR - 100, 100) == data[..100]
            && read_at(disk, 2148 * SECTOR, 100) == behind,
    );
    checks.is(&title("write to the third"), write_at(third, 1, &data), 200);
    checks.that(
        &title("read from the third"),
        read_at(disk, 4096 * SECTOR + 1, 200) == data,
    );
    checks.is(&title("mount without a filesystem"), mount(name), EINVAL);
    let _ = sys::close(first);
    let _ = sys::close(third);
}

fn mount(name: &str) -> isize {
    let source = cstr(format!("/dev/{name}").as_bytes());
    let target = cstr(POINT.as_bytes());
    let _ = sys::mkdir(target.as_ptr(), 0o755);
    sys::mount(source.as_ptr(), target.as_ptr(), c"ext2".as_ptr().cast())
}

fn unmount() -> isize {
    sys::umount(cstr(POINT.as_bytes()).as_ptr())
}

/// A part of the disk that is encrypted, and what must not work.
fn encrypted(checks: &mut Checks, name: &str, disk: i32) {
    const START: usize = 16;
    const SECTORS: usize = 4096;
    const NAME: *const u8 = c"disk_check".as_ptr().cast();
    let title = |what: &str| format!("{name}: encrypted: {what}");
    let key = pattern(64, 5);
    let view = |number: isize| {
        let path = format!("/dev/dm-{number}");
        inst::open(path.as_bytes(), inst::O_RDWR).unwrap_or(-1)
    };
    for unit in [1, 8] {
        let title = |what: &str| title(&format!("{what} ({unit})"));
        let place = [START, SECTORS, unit];
        let number = sys::encrypted_open(disk, place, key.as_ptr(), NAME);
        checks.that(&title("open"), number >= 0);
        let part = view(number);
        let size = inst::block_size_bytes(part).unwrap_or(0) as usize;
        checks.that(&title("size"), size == SECTORS * SECTOR);
        let data = pattern(300_000, unit);
        // At the start of a sector and in the middle of one, in units that are shared.
        for at in [0, 700_001] {
            checks.is(
                &title("write"),
                write_at(part, at, &data),
                data.len() as isize,
            );
        }
        checks.is(&title("save"), sys::fsync(part), 0);
        checks.that(&title("read"), read_at(part, 700_001, data.len()) == data);
        checks.that(
            &title("the disk has something else"),
            read_at(disk, START * SECTOR, 4096) != data[..4096],
        );
        let again = |place| sys::encrypted_open(disk, place, key.as_ptr(), NAME);
        checks.is(&title("the same part again"), again(place), EBUSY);
        let _ = sys::close(part);
        checks.is(&title("close"), sys::encrypted_close(NAME), 0);
        checks.is(&title("close again"), sys::encrypted_close(NAME), ENXIO);
        // Now nothing of it is in memory.
        let part = view(again(place));
        checks.that(
            &title("read after opening again"),
            read_at(part, 0, data.len()) == data && read_at(part, 700_001, data.len()) == data,
        );
        let _ = sys::close(part);
        let _ = sys::encrypted_close(NAME);
        let other = pattern(64, 6);
        let part = view(sys::encrypted_open(disk, place, other.as_ptr(), NAME));
        checks.that(&title("another key"), read_at(part, 0, 512) != data[..512]);
        let _ = sys::close(part);
        let _ = sys::encrypted_close(NAME);
    }

    let try_it = |fd, place, key: *const u8, name: &core::ffi::CStr| {
        let result = sys::encrypted_open(fd, place, key, name.as_ptr().cast());
        if result >= 0 {
            let _ = sys::encrypted_close(name.as_ptr().cast());
        }
        result
    };
    let (place, right) = ([START, SECTORS, 1], key.as_ptr());
    for (what, place) in [
        ("a unit of 3 sectors", [START, SECTORS, 3]),
        ("behind the end", [usize::MAX / SECTOR, 0, 1]),
        ("too much", [START, usize::MAX, 1]),
    ] {
        checks.is(&title(what), try_it(disk, place, right, c"other"), EINVAL);
    }
    for wrong in [c"", c"a/b", c".."] {
        checks.is(
            &title("a wrong name"),
            try_it(disk, place, right, wrong),
            EINVAL,
        );
    }
    checks.is(
        &title("a wrong address"),
        try_it(disk, place, 8 as *const u8, c"other"),
        EFAULT,
    );
    checks.is(&title("no file"), try_it(-1, place, right, c"other"), EBADF);
    let null = inst::open(b"/dev/null", inst::O_RDWR).unwrap_or(-1);
    checks.is(
        &title("no disk"),
        try_it(null, place, right, c"other"),
        ENOTBLK,
    );
    let _ = sys::close(null);
    let first = sys::encrypted_open(disk, place, right, NAME);
    checks.that(&title("for the last ones"), first >= 0);
    let status = checks::status_of(|| {
        let _ = sys::setuid(1000);
        let opened = sys::encrypted_open(disk, [START, 8, 1], right, c"other".as_ptr().cast());
        i32::from(opened != EPERM || sys::encrypted_close(NAME) != EPERM)
    });
    checks.is(&title("only for root"), status as isize, 0);
    let _ = sys::encrypted_close(NAME);
}

/// Two filesystems of the same kind, each on its own disk.
fn second_system(checks: &mut Checks, name: &str) {
    const NEW: &str = "/etc/disk_check";
    let new = format!("{POINT}{NEW}");
    let Some(disk) = inst::open(format!("/dev/{name}").as_bytes(), inst::O_RDWR) else {
        checks.that("open the second system", false);
        return;
    };
    let protect = |is_read_only: u32| sys::ioctl(disk, BLKROSET, &raw const is_read_only as usize);
    let _ = protect(1);
    checks.is("mount a protected disk", mount(name), EROFS);
    let _ = protect(0);

    checks.is("mount a second system", mount(name), 0);
    checks.is("mount it twice", mount(name), EBUSY);
    let version = text("/etc/os-release");
    checks.that(
        "read from it",
        !version.is_empty() && text(&format!("{POINT}/etc/os-release")) == version,
    );
    checks.that(
        "write to it",
        inst::write_file(new.as_bytes(), b"second", 0o644),
    );
    checks.that(
        "not on the first",
        inst::read_file(NEW.as_bytes()).is_none(),
    );
    checks.is("unmount it", unmount(), 0);
    checks.is("mount it again", mount(name), 0);
    checks.that("the file is still there", text(&new) == "second");
    let _ = sys::unlink(cstr(new.as_bytes()).as_ptr());
    checks.is("unmount it again", unmount(), 0);
    let _ = sys::close(disk);
}

/// One process for each disk, and two for the first one.
fn at_the_same_time(checks: &mut Checks, disks: &[String]) {
    const ROUNDS: usize = 40;
    const PIECE: usize = 150 * 1024;
    let work = |name: &str, place: usize| {
        let Some(disk) = inst::open(format!("/dev/{name}").as_bytes(), inst::O_RDWR) else {
            return 1;
        };
        for round in 0..ROUNDS {
            let at = place + round % 7 * PIECE + round;
            let data = pattern(PIECE, at * 31 + round);
            if write_at(disk, at, &data) != PIECE as isize {
                return 2;
            }
            if round % 8 == 0 && sys::fsync(disk) != 0 {
                return 3;
            }
            if read_at(disk, at, PIECE) != data {
                return 4;
            }
        }
        0
    };
    let first = disks.first().map(|name| (name, 32 * MIB));
    let jobs: Vec<isize> = disks
        .iter()
        .map(|name| (name, 16 * MIB))
        .chain(first)
        .map(|(name, place)| spawn(|| work(name, place)))
        .collect();
    let start = checks::millis();
    let results: Vec<i32> = jobs.into_iter().map(|job| wait(job, 0).1).collect();
    checks.that(
        &format!(
            "all disks at the same time ({results:x?} after {} ms)",
            checks::millis() - start
        ),
        results.iter().all(|status| *status == exited(0)),
    );
}

ristux_userland::program_main!(main);
