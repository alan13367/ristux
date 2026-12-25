//! What is mounted, and how to change that.

use std::{ffi::CString, fs, fs::File, io, path::Path};

use crate::{
    dates,
    disks::{self, Content, Device, Entry},
};

/// A line of `/proc/mounts`.
#[derive(Clone, Debug, PartialEq)]
pub struct Mount {
    pub source: String,
    pub target: String,
    pub kind: String,
    pub options: String,
}

/// Names there have some letters as octal numbers.
fn unescape(text: &str) -> String {
    let codes = [
        ("\\040", " "),
        ("\\011", "\t"),
        ("\\012", "\n"),
        ("\\134", "\\"),
    ];
    codes.iter().fold(text.to_owned(), |text, (code, letter)| {
        text.replace(code, letter)
    })
}

pub fn parse(text: &str) -> Vec<Mount> {
    let mounts = text.lines().filter_map(|line| {
        let mut fields = line.split(' ').map(unescape);
        Some(Mount {
            source: fields.next()?,
            target: fields.next()?,
            kind: fields.next()?,
            options: fields.next()?,
        })
    });
    mounts.collect()
}

pub fn mounts() -> io::Result<Vec<Mount>> {
    Ok(parse(&fs::read_to_string("/proc/mounts")?))
}

pub fn content(device: &Device) -> Option<Content> {
    disks::content(&File::open(device.path()).ok()?)
}

/// What the table of the disk says about a partition.
pub fn entry(devices: &[Device], part: &Device) -> Option<Entry> {
    let number = part.partition()?;
    let disk = devices
        .iter()
        .find(|disk| Some(&disk.name) == part.parent.as_ref())?;
    let table = disks::table(&File::open(disk.path()).ok()?)?;
    table
        .entries
        .into_iter()
        .find(|entry| entry.number == number)
}

/// What the local time is ahead of UTC, in minutes.
pub fn local_minutes() -> i64 {
    dates::parts(dates::now(), false).tm_gmtoff as i64 / 60
}

const READ_ONLY: usize = 1;
const NO_SETUID: usize = 2;
const NO_DEVICES: usize = 4;
const NO_PROGRAMS: usize = 8;
const REMOUNT: usize = 0x20;
const NO_ACCESS_TIMES: usize = 0x400;
const BIND: usize = 0x1000;
const FEW_ACCESS_TIMES: usize = 0x20_0000;

/// How a volume is mounted: numbers for the kernel, and words for the kind of volume.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options {
    pub flags: usize,
    pub data: String,
}

impl Options {
    pub fn new<'a>(kind: &str, words: impl IntoIterator<Item = &'a str>) -> Self {
        let mut options = Self::default();
        let mut data: Vec<String> = Vec::new();
        for word in words {
            let (flag, is_set) = match word {
                "" | "defaults" | "auto" | "noauto" | "user" | "users" | "nofail" | "async" => {
                    continue;
                }
                "ro" => (READ_ONLY, true),
                "rw" => (READ_ONLY, false),
                "nosuid" => (NO_SETUID, true),
                "suid" => (NO_SETUID, false),
                "nodev" => (NO_DEVICES, true),
                "dev" => (NO_DEVICES, false),
                "noexec" => (NO_PROGRAMS, true),
                "exec" => (NO_PROGRAMS, false),
                "noatime" => (NO_ACCESS_TIMES, true),
                "atime" => (NO_ACCESS_TIMES, false),
                "relatime" => (FEW_ACCESS_TIMES, true),
                "remount" => (REMOUNT, true),
                "bind" => (BIND, true),
                other => {
                    data.push(other.to_owned());
                    continue;
                }
            };
            match is_set {
                true => options.flags |= flag,
                false => options.flags &= !flag,
            }
        }
        // These volumes have the local time, which the kernel does not know.
        let is_local = matches!(kind, "vfat" | "msdos" | "exfat");
        if is_local && !data.iter().any(|word| word.starts_with("time_offset=")) {
            data.push(format!("time_offset={}", local_minutes()));
        }
        options.data = data.join(",");
        options
    }
}

pub fn mount(source: &str, target: &str, kind: &str, options: &Options) -> io::Result<()> {
    const MOUNT: usize = 165;
    let [source, target, kind, data] = [source, target, kind, &options.data].map(CString::new);
    let (source, target, kind, data) = (source?, target?, kind?, data?);
    let place = |text: &CString| text.as_ptr() as usize;
    call(
        MOUNT,
        [
            place(&source),
            place(&target),
            place(&kind),
            options.flags,
            place(&data),
        ],
    )
}

/// With `is_lazy`, only the path goes away while files are open.
pub fn unmount(target: impl AsRef<Path>, is_lazy: bool) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    const UMOUNT: usize = 166;
    const DETACH: usize = 2;
    let target = CString::new(target.as_ref().as_os_str().as_bytes())?;
    let flags = if is_lazy { DETACH } else { 0 };
    call(UMOUNT, [target.as_ptr() as usize, flags, 0, 0, 0])
}

#[cfg(target_os = "ristux")]
fn call(number: usize, args: [usize; 5]) -> io::Result<()> {
    let result: isize;
    // SAFETY: both calls only read strings that belong to their arguments.
    unsafe {
        std::arch::asm!(
            "syscall",
            inlateout("rax") number as isize => result,
            in("rdi") args[0],
            in("rsi") args[1],
            in("rdx") args[2],
            in("r10") args[3],
            in("r8") args[4],
            lateout("rcx") _,
            lateout("r11") _,
        );
    }
    match result {
        0.. => Ok(()),
        error => Err(io::Error::from_raw_os_error(-error as i32)),
    }
}

#[cfg(not(target_os = "ristux"))]
fn call(_: usize, _: [usize; 5]) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words() {
        let options = Options::new("vfat", ["ro", "nosuid,"].iter().flat_map(|w| w.split(',')));
        assert_eq!(options.flags, READ_ONLY | NO_SETUID);
        let options = Options::new("exfat", ["ro", "uid=5", "rw", "time_offset=60", "defaults"]);
        assert_eq!((options.flags, &*options.data), (0, "uid=5,time_offset=60"));
        assert_eq!(Options::new("ext2", ["noexec"]).data, "");
    }

    #[test]
    fn lines() {
        let found = parse("/dev/sda1 /media/my\\040stick vfat rw,uid=5 0 0\n");
        assert_eq!(found[0].target, "/media/my stick");
        assert_eq!(found[0].options, "rw,uid=5");
    }
}
