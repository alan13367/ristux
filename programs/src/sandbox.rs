//! The system calls for sandboxes. `docs/abi.md` describes them.

use std::{
    ffi::CString,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

const CREATE: usize = 4096;
const LIMIT: usize = 4097;
const ALLOW: usize = 4098;
const REPLACE: usize = 4099;
const ENTER: usize = 4100;
const END: usize = 4101;
const USAGE: usize = 4102;
const CLOSE_RANGE: usize = 436;

pub const READ: usize = 1;
pub const WRITE: usize = 2;
pub const RUN: usize = 4;

#[derive(Clone, Copy)]
pub enum Limit {
    /// In bytes.
    Memory = 1,
    /// Bytes that the programs may add to the disk.
    Disk = 2,
    Threads = 3,
    /// 0 for none.
    Network = 4,
}

/// How much the programs inside use, in bytes, threads, and nanoseconds.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub threads: u64,
    pub most_threads: u64,
    pub memory: u64,
    pub most_memory: u64,
    pub disk: u64,
    pub runtime: u64,
}

/// A sandbox. Its programs end when this is dropped.
pub struct Sandbox(OwnedFd);

impl Sandbox {
    /// One in which nothing is allowed yet.
    pub fn new() -> io::Result<Self> {
        let fd = call(CREATE, [0; 5])?;
        // SAFETY: The kernel has just made this descriptor for us.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd as RawFd) }))
    }

    fn number(&self) -> usize {
        self.0.as_raw_fd() as usize
    }

    pub fn limit(&self, what: Limit, value: u64) -> io::Result<()> {
        call(LIMIT, [self.number(), what as usize, value as usize, 0, 0]).map(drop)
    }

    /// Sets the rights for a file or directory and everything below. Without `follows`, a
    /// symbolic link itself is meant.
    pub fn allow(&self, path: &Path, rights: usize, follows: bool) -> io::Result<()> {
        let path = text(path)?;
        let flags = if follows {
            0
        } else {
            libc::AT_SYMLINK_NOFOLLOW as usize
        };
        let here = libc::AT_FDCWD as usize;
        let args = [self.number(), here, path.as_ptr() as usize, rights, flags];
        call(ALLOW, args).map(drop)
    }

    /// Shows the programs something else in the place of a file or directory.
    pub fn replace(&self, path: &Path, by: &Path) -> io::Result<()> {
        let (path, by) = (text(path)?, text(by)?);
        let args = [
            self.number(),
            path.as_ptr() as usize,
            by.as_ptr() as usize,
            0,
            0,
        ];
        call(REPLACE, args).map(drop)
    }

    /// Puts the current process inside, and closes its descriptor of the sandbox. Needs no
    /// memory, so that it can be called after `fork`.
    pub fn enter(&self) -> io::Result<()> {
        call(ENTER, [self.number(), 0, 0, 0, 0]).map(drop)
    }

    /// Ends all programs inside. They are gone when the descriptor is readable.
    pub fn end(&self) -> io::Result<()> {
        call(END, [self.number(), 0, 0, 0, 0]).map(drop)
    }

    pub fn usage(&self) -> io::Result<Usage> {
        let mut usage = Usage::default();
        let output = &raw mut usage as usize;
        call(USAGE, [self.number(), output, size_of::<Usage>(), 0, 0])?;
        Ok(usage)
    }
}

/// Files with this number and higher ones are closed when another program starts. Needs no
/// memory, so that it can be called after `fork`.
pub fn close_for_next_program(first: u32) -> io::Result<()> {
    const CLOSE_ON_EXEC: usize = 4;
    let last = u32::MAX as usize;
    call(CLOSE_RANGE, [first as usize, last, CLOSE_ON_EXEC, 0, 0]).map(drop)
}

impl AsRawFd for Sandbox {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

fn text(path: &Path) -> io::Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}

#[cfg(target_os = "ristux")]
fn call(number: usize, args: [usize; 5]) -> io::Result<usize> {
    let result: isize;
    // SAFETY: These calls only use memory that belongs to their arguments.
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
        0.. => Ok(result as usize),
        err => Err(io::Error::from_raw_os_error(-err as i32)),
    }
}

/// Where the programs are only checked.
#[cfg(not(target_os = "ristux"))]
fn call(_: usize, _: [usize; 5]) -> io::Result<usize> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}
