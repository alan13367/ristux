//! What a volume needs from the system that uses it, and what both speak about.

use alloc::{string::String, vec::Vec};
use core::{fmt, ops::DerefMut};

/// The number of a file on its volume.
pub type Ino = u64;

pub type Result<T> = core::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    NotFound,
    NotDirectory,
    IsDirectory,
    NotEmpty,
    Exists,
    NotOwner,
    LongName,
    TooManyLinks,
    TooLarge,
    NoSpace,
    NoMemory,
    /// The volume is damaged, or something makes no sense.
    Invalid,
    /// It has features that this does not know, such as those of ext4.
    Unsupported,
    /// The file is of a kind that nobody has heard of.
    Unknown,
    ReadOnly,
    Disk,
}

/// The system around the volumes.
pub trait Host: Sized + 'static {
    type Disk: Disk;
    type Page: Page;
    type Lock<T: Send>: Lock<T>;

    /// Nanoseconds since 1970.
    fn now() -> u64;

    /// Tells people something about a volume.
    fn say(text: fmt::Arguments);

    /// Some volume has its first change since `HAS_CHANGED` was false.
    fn wake_saver();
}

/// A disk with sectors of 512 bytes, which are counted from its start.
pub trait Disk {
    fn read(&self, sector: u64, output: &mut [u8]) -> Result<()>;
    fn write(&self, sector: u64, input: &[u8]) -> Result<()>;
    /// Returns when all that was written would survive a loss of power.
    fn flush(&self) -> Result<()>;

    /// For a disk that is only memory, how much its changes may still use.
    fn spare_bytes(&self) -> Option<u64> {
        None
    }
}

pub const PAGE: usize = 4096;

/// Memory for `PAGE` bytes, which no block is larger than.
pub trait Page: Sized {
    /// Nothing if there is no memory.
    fn new() -> Option<Self>;
    fn read(&self, start: usize, output: &mut [u8]);
    fn write(&mut self, start: usize, input: &[u8]);
}

/// A lock for short work, during which nobody sleeps.
pub trait Lock<T> {
    fn new(value: T) -> Self;
    fn lock(&self) -> impl DerefMut<Target = T>;
    /// No lock is necessary if there is only one reference.
    fn get_mut(&mut self) -> &mut T;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    File,
    Directory,
    Symlink,
    Fifo,
    Socket,
}

#[derive(Clone, Copy, Debug)]
pub struct Info {
    pub ino: Ino,
    pub kind: Kind,
    pub owner: u32,
    pub group: u32,
    pub mode: u16,
    pub size: u64,
    pub links: u32,
    /// Space on the disk, in units of 512 bytes.
    pub sectors: u64,
    /// Nanoseconds since 1970, like the others.
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
}

/// Something new in a directory.
#[derive(Clone, Copy)]
pub struct New<'a> {
    pub content: Content<'a>,
    pub owner: u32,
    pub group: u32,
    pub mode: u16,
}

#[derive(Clone, Copy)]
pub enum Content<'a> {
    File,
    Directory,
    Symlink(&'a str),
    Fifo,
    Socket,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub ino: Ino,
    pub kind: Kind,
}

/// Other times for a file, in nanoseconds since 1970. `None` keeps one.
#[derive(Clone, Copy, Debug, Default)]
pub struct Times {
    pub atime: Option<u64>,
    pub mtime: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub struct Stats {
    pub magic: u64,
    pub block_size: u64,
    pub blocks: u64,
    pub blocks_free: u64,
    pub files: u64,
    pub files_free: u64,
}

/// A zeroed buffer, or an error if there is no memory for it.
pub fn buffer(len: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| Error::NoMemory)?;
    bytes.resize(len, 0);
    Ok(bytes)
}
