//! What a volume needs from the system that uses it, and what both speak about.

use alloc::{string::String, vec::Vec};
use core::{fmt, ops::DerefMut};

/// The number of a file on its volume.
pub type Ino = u64;

pub type Result<T> = core::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    NotFound,
    /// The file is gone since its number was looked up.
    Stale,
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
    /// The volume is damaged.
    Damaged,
    /// Something makes no sense.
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

    /// The number of the current thread.
    fn thread() -> usize;

    /// `next_dead` has one more file for the current thread. Called with a lock.
    fn note_dead();

    /// Whether the current thread may also fill the space that is reserved for the owner of the
    /// volume. Called without locks.
    fn may_use_reserve() -> bool;

    /// The current thread has given so many bytes of space to files, or taken them away. Called
    /// without locks.
    fn count_space(bytes: i64);
}

/// A disk with sectors of 512 bytes, which are counted from its start.
pub trait Disk: Send + Sync {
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
pub trait Page: Sized + Send + Sync {
    /// Nothing if there is no memory. Anything can be in it.
    fn new() -> Option<Self>;
    fn bytes(&self) -> &[u8; PAGE];
    fn bytes_mut(&mut self) -> &mut [u8; PAGE];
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

/// What a file is, and who may do what with it.
#[derive(Clone, Copy, Debug)]
pub struct Rights {
    pub kind: Kind,
    pub owner: u32,
    pub group: u32,
    pub mode: u16,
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
    /// Those of them that everybody may fill, and not only the owner of the volume.
    pub blocks_available: u64,
    pub files: u64,
    pub files_free: u64,
}

/// A zeroed buffer, or an error if there is no memory for it.
pub fn buffer(len: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
    bytes.resize(len, 0);
    Ok(bytes)
}
