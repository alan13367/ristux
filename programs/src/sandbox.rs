//! The system calls for sandboxes. `docs/abi.md` describes them.

use std::{
    ffi::CString,
    fs::File,
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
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
const LAYER: usize = 4103;
const RECORD: usize = 4104;
const ROOT: usize = 4105;
const SIGNAL: usize = 4109;
const MEMBERS: usize = 4110;
const CLOSE_RANGE: usize = 436;
const GET_AFFINITY: usize = 204;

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
    /// As bits. They count for programs that enter from then on.
    Processors = 5,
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

    /// One that forbids nothing, but holds, counts, and limits its programs. Only for root.
    pub fn group() -> io::Result<Self> {
        let fd = call(CREATE, [1, 0, 0, 0, 0])?;
        // SAFETY: The kernel has just made this descriptor for us.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd as RawFd) }))
    }

    /// Gives a signal to all programs inside.
    pub fn signal(&self, signal: i32) -> io::Result<()> {
        call(SIGNAL, [self.number(), signal as usize, 0, 0, 0]).map(drop)
    }

    /// The numbers of all processes inside.
    pub fn members(&self) -> io::Result<Vec<u32>> {
        let mut members = vec![0_u32; 16];
        loop {
            let place = members.as_mut_ptr() as usize;
            let count = call(MEMBERS, [self.number(), place, members.len(), 0, 0])?;
            let is_all = count <= members.len();
            members.resize(count, 0);
            if is_all {
                return Ok(members);
            }
        }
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
        self.put(REPLACE, path, by)
    }

    /// Keeps what the programs change in a directory in another one.
    pub fn layer(&self, path: &Path, changes: &Path) -> io::Result<()> {
        self.put(LAYER, path, changes)
    }

    /// Makes a directory what the programs know as `/`.
    pub fn set_root(&self, path: &Path) -> io::Result<()> {
        let path = text(path)?;
        call(ROOT, [self.number(), path.as_ptr() as usize, 0, 0, 0]).map(drop)
    }

    fn put(&self, number: usize, path: &Path, by: &Path) -> io::Result<()> {
        let (path, by) = (text(path)?, text(by)?);
        let args = [
            self.number(),
            path.as_ptr() as usize,
            by.as_ptr() as usize,
            0,
            0,
        ];
        call(number, args).map(drop)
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

    /// Gives a file that has an `Entry` for everything that the programs do from now on. It is
    /// at its end when they have all ended.
    pub fn record(&self) -> io::Result<File> {
        let fd = call(RECORD, [self.number(), 0, 0, 0, 0])?;
        // SAFETY: The kernel has just made this descriptor for us.
        Ok(unsafe { File::from_raw_fd(fd as RawFd) })
    }

    pub fn usage(&self) -> io::Result<Usage> {
        let mut usage = Usage::default();
        let output = &raw mut usage as usize;
        call(USAGE, [self.number(), output, size_of::<Usage>(), 0, 0])?;
        Ok(usage)
    }
}

/// Something that a program in a sandbox has done.
pub struct Entry {
    /// Nanoseconds since 1970.
    pub time: u64,
    pub pid: u32,
    pub event: Event,
}

pub enum Event {
    Start {
        parent: u32,
        program: Vec<u8>,
        args: Vec<Vec<u8>>,
    },
    /// With the status as `wait` gives it.
    End { status: u32 },
    /// A connection to another computer, or the first message to it.
    Connection {
        protocol: &'static str,
        is_refused: bool,
        address: Vec<u8>,
    },
    /// Nobody has read these in time.
    Lost { count: u32 },
}

impl Entry {
    const HEADER: usize = 24;

    /// The entries that one `read` gave, without those of an unknown kind.
    pub fn all(mut data: &[u8]) -> impl Iterator<Item = Self> {
        std::iter::from_fn(move || {
            let (header, rest) = data.split_at_checked(Self::HEADER)?;
            let word = |index: usize| {
                let at = 8 + index * 4;
                u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
            };
            let len = word(3) as usize;
            let text = rest.get(..len)?;
            data = rest.get(len.next_multiple_of(8)..).unwrap_or_default();
            let event = Event::new(word(0), word(2), text);
            let time = u64::from_le_bytes(*header.first_chunk()?);
            let pid = word(1);
            Some(event.map(|event| Self { time, pid, event }))
        })
        .flatten()
    }
}

impl Event {
    fn new(kind: u32, value: u32, data: &[u8]) -> Option<Self> {
        Some(match kind {
            1 => {
                let mut words = data.split(|byte| *byte == 0).map(<[u8]>::to_vec);
                Self::Start {
                    parent: value,
                    program: words.next()?,
                    args: words.collect(),
                }
            }
            2 => Self::End { status: value },
            3 => Self::Connection {
                protocol: if value & 0xffff == 6 { "tcp" } else { "udp" },
                is_refused: value >> 16 != 0,
                address: data.to_vec(),
            },
            4 => Self::Lost { count: value },
            _ => return None,
        })
    }
}

/// The processors that this program may use, as bits.
pub fn own_processors() -> io::Result<u64> {
    let mut set = 0_u64;
    call(
        GET_AFFINITY,
        [0, size_of_val(&set), &raw mut set as usize, 0, 0],
    )?;
    Ok(set)
}

/// Files with this number and higher ones are closed when another program starts. Needs no
/// memory, so that it can be called after `fork`.
pub fn close_for_next_program(first: u32) -> io::Result<()> {
    const CLOSE_ON_EXEC: usize = 4;
    let last = u32::MAX as usize;
    call(CLOSE_RANGE, [first as usize, last, CLOSE_ON_EXEC, 0, 0]).map(drop)
}

impl AsFd for Sandbox {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// One that another process has made. Calls give errors if it is none.
impl From<OwnedFd> for Sandbox {
    fn from(file: OwnedFd) -> Self {
        Self(file)
    }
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
