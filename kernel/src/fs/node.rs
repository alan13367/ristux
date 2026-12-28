//! What every filesystem has in common.

use alloc::{format, string::String, sync::Arc};
use core::fmt;

use crate::{
    process::OpenPlace,
    security::{FileMetadata, GroupId, UserId},
    storage::{
        block::{self, Disk},
        partitions::Partition,
    },
};

/// Number of a file within its filesystem.
pub type Ino = u64;

pub const NAME_MAX: usize = 255;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NodeKind {
    File,
    Directory,
    Symlink,
    Fifo,
    Socket,
    Device(DeviceKind),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceKind {
    Null,
    Zero,
    /// Like `Zero`, but it never has space.
    Full,
    Random,
    URandom,
    /// The first of the virtual consoles.
    Console,
    /// A virtual console, by its number from 0: `/dev/tty1` and so on.
    Virtual(usize),
    /// `/dev/tty0`, the virtual console in front when it is opened.
    Front,
    Serial,
    Block(BlockDevice),
    Keyboard,
    /// One of the devices of `drivers::input`.
    Input(usize),
    Sound(SoundDevice),
    Tty,
    Ptmx,
    PtySlave(usize),
    /// `/dev/dri/card0`, the screen.
    Display,
    /// `/dev/dri/renderD128`, the engines of the GPU.
    Graphics,
    /// `/dev/kmsg`, the messages of the kernel.
    Messages,
    /// `/dev/wifi`, the radio for networks.
    Wireless,
}

/// `/dev/dsp` and `/dev/mixer`, with the number of a card or without.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SoundDevice {
    /// None for the usual card.
    pub card: Option<usize>,
    pub is_mixer: bool,
}

impl SoundDevice {
    pub fn name(self) -> String {
        let kind = if self.is_mixer { "mixer" } else { "dsp" };
        match self.card {
            Some(card) => format!("{kind}{card}"),
            None => kind.into(),
        }
    }

    /// The usual card has the numbers of Linux for the first one, and the others follow.
    pub fn number(self) -> (u32, u32) {
        let card = self.card.map_or(0, |card| card as u32 + 1);
        (14, card * 16 + if self.is_mixer { 0 } else { 3 })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockDevice {
    /// The position in the list of `storage::block`.
    pub disk: usize,
    /// 0 for the whole disk.
    pub partition: u32,
    pub start_sector: u64,
    pub sector_count: u64,
}

impl BlockDevice {
    pub fn whole(disk: &Disk) -> Self {
        Self {
            disk: disk.index,
            partition: 0,
            start_sector: 0,
            sector_count: disk.sectors,
        }
    }

    pub fn partition(disk: &Disk, partition: &Partition) -> Self {
        Self {
            disk: disk.index,
            partition: partition.number,
            start_sector: partition.start,
            sector_count: partition.sectors,
        }
    }

    pub fn disk(&self) -> FsResult<Arc<Disk>> {
        block::get(self.disk).ok_or(VfsError::NoDevice)
    }

    /// Major and minor number.
    pub fn number(&self) -> (u32, u32) {
        block::get(self.disk).map_or((0, 0), |disk| disk.number(self.partition))
    }

    pub fn len(&self) -> u64 {
        self.sector_count.saturating_mul(512)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct NodeInfo {
    pub ino: Ino,
    pub kind: NodeKind,
    pub metadata: FileMetadata,
    pub size: u64,
    pub links: u32,
    /// Space on the disk, in units of 512 bytes.
    pub sectors: u64,
    /// Nanoseconds since 1970, like the others.
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
}

impl NodeInfo {
    pub fn is_dir(&self) -> bool {
        self.kind == NodeKind::Directory
    }

    pub fn rights(&self) -> NodeRights {
        NodeRights {
            kind: self.kind,
            metadata: self.metadata,
        }
    }
}

/// What a path needs to know about the directories on its way.
#[derive(Clone, Copy, Debug)]
pub struct NodeRights {
    pub kind: NodeKind,
    pub metadata: FileMetadata,
}

// The compiler copies what is larger with `rep movsq`, because the kernel has no vector registers. That takes about
// as long as the rest of a step along a path.
const _: () = assert!(size_of::<FsResult<NodeRights>>() <= 64);

/// Something new in a directory. The caller has already decided who owns it.
#[derive(Clone, Copy)]
pub struct NewNode<'a> {
    pub content: NewContent<'a>,
    pub owner: UserId,
    pub group: GroupId,
    pub mode: u16,
}

#[derive(Clone, Copy)]
pub enum NewContent<'a> {
    File,
    Directory,
    Symlink(&'a str),
    Fifo,
    Socket,
}

#[derive(Clone, Debug)]
pub struct DirectoryEntry {
    pub name: String,
    pub ino: Ino,
    pub kind: NodeKind,
}

/// A change of the times of a file, in nanoseconds since 1970. `None` keeps a time.
#[derive(Clone, Copy, Debug, Default)]
pub struct NewTimes {
    pub atime: Option<u64>,
    pub mtime: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub struct VolumeStats {
    pub magic: u64,
    pub block_size: u64,
    pub blocks: u64,
    pub blocks_free: u64,
    /// Those of them that not only root may fill.
    pub blocks_available: u64,
    pub files: u64,
    pub files_free: u64,
}

pub type FsResult<T> = Result<T, VfsError>;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum VfsError {
    NotFound,
    NotDirectory,
    IsDirectory,
    NotEmpty,
    /// The file is gone since somebody has looked up its number. Whoever shares the lock of the file
    /// system has to look again, because another file can have the name now.
    Stale,
    BadFd,
    Utf8,
    Invalid,
    AlreadyExists,
    PermissionDenied,
    /// Only the owner or root may do this, whatever the mode says.
    NotOwner,
    WouldBlock,
    TooManyOpenFiles,
    TooManyLinks,
    TooManySymlinks,
    NameTooLong,
    NoSpace,
    TooLarge,
    /// What is before this place in the file has to be written first, because the volume cannot
    /// leave it out.
    Gap(u64),
    /// The volume cannot do this.
    Unsupported,
    /// Larger than the process may make a file (`RLIMIT_FSIZE`).
    OverLimit,
    OutOfMemory,
    BrokenPipe,
    NotSeekable,
    /// There is nothing more to find in a file.
    NoMoreData,
    CrossDevice,
    ReadOnly,
    Busy,
    /// Waiting would never end.
    Deadlock,
    /// The path ends at the descriptor with this number, in `/proc/self/fd`.
    IsOpen(OpenPlace),
    /// The file stands for a keyboard or the like, which `drivers::input` opens.
    IsInput(usize),
    /// The same for sound.
    IsSound(SoundDevice),
    /// The file stands for the screen, which also makes something new for each `open`.
    IsDisplay,
    IsGraphics,
    /// The messages of the kernel, which are opened without the lock.
    IsMessages,
    IsWireless,
    /// The file is below a layer, and has to be copied before it can be changed.
    IsBelow,
    /// The device was unplugged.
    Gone,
    /// The kernel makes the text of this file, without the lock of the file system.
    IsText(Ino),
    NoDevice,
    NotTerminal,
    /// The process has to stop, because its terminal is in use by another group.
    Background,
    /// The file is a program that runs, or somebody writes to it.
    TextBusy,
    /// Something on the volume is wrong.
    Damaged,
    Io,
    /// A timer was for a time of a clock that has been set.
    ClockSet,
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFound | Self::Stale => "not found",
            Self::NotTerminal => "not a terminal",
            Self::Background => "in the background",
            Self::NotDirectory => "not a directory",
            Self::IsDirectory => "is a directory",
            Self::NotEmpty => "directory not empty",
            Self::BadFd => "bad file descriptor",
            Self::Utf8 => "invalid utf-8",
            Self::Invalid => "invalid argument",
            Self::AlreadyExists => "already exists",
            Self::PermissionDenied => "permission denied",
            Self::NotOwner => "not the owner",
            Self::WouldBlock => "would block",
            Self::TooManyOpenFiles => "too many open files",
            Self::TooManyLinks => "too many links",
            Self::TooManySymlinks => "too many levels of symbolic links",
            Self::NameTooLong => "file name too long",
            Self::NoSpace => "no space left on device",
            Self::TooLarge | Self::OverLimit => "file too large",
            Self::OutOfMemory => "out of memory",
            Self::BrokenPipe => "broken pipe",
            Self::NotSeekable => "illegal seek",
            Self::NoMoreData => "no more data",
            Self::CrossDevice => "not on the same filesystem",
            Self::ReadOnly => "read-only filesystem",
            Self::Busy => "in use",
            Self::Deadlock => "would wait forever",
            Self::IsOpen(_) => "is an open file",
            Self::IsInput(_) => "is an input device",
            Self::IsSound(_) => "is a sound device",
            Self::IsDisplay => "is the screen",
            Self::IsGraphics => "is the GPU",
            Self::IsMessages => "is the messages of the kernel",
            Self::IsWireless => "is the radio",
            Self::IsBelow => "is below a layer",
            Self::Gone => "device was removed",
            Self::IsText(_) => "is made by the kernel",
            Self::Gap(_) => "something before is missing",
            Self::Unsupported => "not supported",
            Self::NoDevice => "no such device",
            Self::TextBusy => "program is in use",
            Self::Damaged => "damaged",
            Self::Io => "input/output error",
            Self::ClockSet => "the clock was set",
        })
    }
}

/// A zeroed buffer, or an error if there is no memory for it.
pub fn buffer(len: usize) -> FsResult<alloc::vec::Vec<u8>> {
    let mut bytes = alloc::vec::Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| VfsError::OutOfMemory)?;
    bytes.resize(len, 0);
    Ok(bytes)
}
