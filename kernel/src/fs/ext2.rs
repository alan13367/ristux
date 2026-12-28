//! ext2 and ext3, as the system itself is on. The crate `ristux-ext2` knows the volumes, and this
//! gives it disks, memory, locks, and the clock of the kernel.

use alloc::{sync::Arc, vec::Vec};
use core::{fmt, ops::DerefMut};

use ristux_ext2::{self as ext2, Content, Error, Host, Kind, New, Times};
pub use ristux_ext2::{HAS_CHANGED, Progress, waiting_blocks};

use super::node::{
    DirectoryEntry, FsResult, Ino, NewContent, NewNode, NewTimes, NodeInfo, NodeKind, VfsError,
    VolumeStats,
};
use crate::{
    memory::{self, frame_allocator::FRAME_SIZE, page::Page},
    sched::{self, Event},
    security::{FileMetadata, FileMode, GroupId, UserId},
    storage::block::{BlockError, Disk},
    sync::spinlock::SpinLock,
    time,
};

pub struct Kernel;

impl Host for Kernel {
    type Disk = Disk;
    type Page = Page;
    type Lock<T: Send> = SpinLock<T>;

    fn now() -> u64 {
        time::now_nanos()
    }

    fn say(text: fmt::Arguments) {
        crate::println!("{}", text);
    }

    fn wake_saver() {
        sched::notify(Event::Saving);
    }
}

impl ext2::Disk for Disk {
    fn read(&self, sector: u64, output: &mut [u8]) -> ext2::Result<()> {
        self.read_sectors(sector, output).map_err(|_| Error::Disk)
    }

    fn write(&self, sector: u64, input: &[u8]) -> ext2::Result<()> {
        self.write_sectors(sector, input).map_err(|err| match err {
            BlockError::IoError => Error::Disk,
            BlockError::ReadOnly => Error::ReadOnly,
        })
    }

    fn flush(&self) -> ext2::Result<()> {
        Disk::flush(self).map_err(|_| Error::Disk)
    }

    fn spare_bytes(&self) -> Option<u64> {
        let spare = || memory::spare_pages() as u64 * FRAME_SIZE as u64;
        self.is_in_memory().then(spare)
    }
}

impl ext2::Page for Page {
    fn new() -> Option<Self> {
        Page::new().ok()
    }

    fn read(&self, start: usize, output: &mut [u8]) {
        Page::read(self, start, output);
    }

    fn write(&mut self, start: usize, input: &[u8]) {
        Page::write(self, start, input);
    }
}

impl<T> ext2::Lock<T> for SpinLock<T> {
    fn new(value: T) -> Self {
        SpinLock::new(value)
    }

    fn lock(&self) -> impl DerefMut<Target = T> {
        SpinLock::lock(self)
    }

    fn get_mut(&mut self) -> &mut T {
        SpinLock::get_mut(self)
    }
}

pub type Work = ext2::Work<Kernel>;

impl From<Error> for VfsError {
    fn from(err: Error) -> Self {
        match err {
            Error::NotFound => Self::NotFound,
            Error::NotDirectory => Self::NotDirectory,
            Error::IsDirectory => Self::IsDirectory,
            Error::NotEmpty => Self::NotEmpty,
            Error::Exists => Self::AlreadyExists,
            Error::NotOwner => Self::NotOwner,
            Error::LongName => Self::NameTooLong,
            Error::TooManyLinks => Self::TooManyLinks,
            Error::TooLarge => Self::TooLarge,
            Error::NoSpace => Self::NoSpace,
            Error::NoMemory => Self::OutOfMemory,
            Error::Invalid => Self::Invalid,
            Error::Unsupported => Self::Unsupported,
            Error::Unknown => Self::NoDevice,
            Error::ReadOnly => Self::ReadOnly,
            Error::Disk => Self::Io,
        }
    }
}

impl From<Kind> for NodeKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::File => Self::File,
            Kind::Directory => Self::Directory,
            Kind::Symlink => Self::Symlink,
            Kind::Fifo => Self::Fifo,
            Kind::Socket => Self::Socket,
        }
    }
}

pub struct Ext2Fs(ext2::Volume<Kernel>);

impl Ext2Fs {
    /// Opens the volume that starts at a sector of a disk and may use `sectors`. With
    /// `adds_journal`, it gets a journal if it has none.
    pub fn mount(disk: Arc<Disk>, start: u64, sectors: u64, adds_journal: bool) -> FsResult<Self> {
        let volume = ext2::Volume::mount(disk, start, sectors, adds_journal)?;
        Ok(Self(volume))
    }

    // Saving

    /// Has to be called before a change, so that memory cannot run out in the middle.
    pub fn prepare(&mut self) -> FsResult<()> {
        Ok(self.0.prepare()?)
    }

    /// With a journal, how to find out that a transaction is safe, and the number of the one with
    /// the last change.
    pub fn progress(&self) -> Option<(Arc<Progress>, u64)> {
        self.0.progress()
    }

    pub fn is_saving(&self) -> bool {
        self.0.is_saving()
    }

    /// Whether there may be more room once the running transaction is safe.
    pub fn has_held_blocks(&self) -> bool {
        self.0.has_held_blocks()
    }

    /// The work must be done without having this volume, and then given to `finish_saving`.
    pub fn begin_saving(&mut self) -> FsResult<Option<Work>> {
        Ok(self.0.begin_saving()?)
    }

    /// The same for what puts everything from the journal in its place.
    pub fn begin_emptying(&mut self) -> Option<Work> {
        self.0.begin_emptying()
    }

    pub fn finish_saving(&mut self, work: Work, result: ext2::Result<()>) {
        self.0.finish_saving(work, result);
    }

    /// With `clean`, everything is saved now, and nobody may be saving already.
    pub fn sync(&mut self, clean: bool) -> FsResult<()> {
        Ok(self.0.sync(clean)?)
    }

    // Files

    pub fn root(&self) -> Ino {
        self.0.root()
    }

    pub fn is_in_use(&self) -> bool {
        self.0.is_in_use()
    }

    pub fn stats(&self) -> VolumeStats {
        let stats = self.0.stats();
        VolumeStats {
            magic: stats.magic,
            block_size: stats.block_size,
            blocks: stats.blocks,
            blocks_free: stats.blocks_free,
            files: stats.files,
            files_free: stats.files_free,
        }
    }

    pub fn take_deleted(&mut self) -> Vec<Ino> {
        self.0.take_deleted()
    }

    /// Keeps a file until `release`, even if its last name is removed.
    pub fn retain(&self, ino: Ino) {
        self.0.retain(ino);
    }

    /// The same as `release`, unless that has to delete the file. Then this returns false.
    pub fn release_if_kept(&self, ino: Ino) -> FsResult<bool> {
        Ok(self.0.release_if_kept(ino)?)
    }

    pub fn release(&mut self, ino: Ino) -> FsResult<()> {
        Ok(self.0.release(ino)?)
    }

    pub fn info(&self, ino: Ino) -> FsResult<NodeInfo> {
        let info = self.0.info(ino)?;
        Ok(NodeInfo {
            ino,
            kind: info.kind.into(),
            metadata: FileMetadata {
                owner: info.owner,
                group: info.group,
                mode: FileMode::new(info.mode),
            },
            size: info.size,
            links: info.links,
            sectors: info.sectors,
            atime: info.atime,
            mtime: info.mtime,
            ctime: info.ctime,
        })
    }

    pub fn set_mode(&mut self, ino: Ino, mode: u16) -> FsResult<()> {
        Ok(self.0.set_mode(ino, mode)?)
    }

    pub fn set_owner(&mut self, ino: Ino, owner: UserId, group: GroupId) -> FsResult<()> {
        Ok(self.0.set_owner(ino, owner, group)?)
    }

    pub fn set_times(&mut self, ino: Ino, times: NewTimes) -> FsResult<()> {
        let NewTimes { atime, mtime } = times;
        Ok(self.0.set_times(ino, Times { atime, mtime })?)
    }

    pub fn read(&self, ino: Ino, offset: u64, output: &mut [u8]) -> FsResult<usize> {
        Ok(self.0.read(ino, offset, output)?)
    }

    pub fn write(&mut self, ino: Ino, offset: u64, input: &[u8]) -> FsResult<usize> {
        Ok(self.0.write(ino, offset, input)?)
    }

    pub fn set_size(&mut self, ino: Ino, size: u64) -> FsResult<()> {
        Ok(self.0.set_size(ino, size)?)
    }

    pub fn allocate(&mut self, ino: Ino, start: u64, end: u64) -> FsResult<u64> {
        Ok(self.0.allocate(ino, start, end)?)
    }

    pub fn extent(&self, ino: Ino, offset: u64) -> FsResult<(bool, u64)> {
        Ok(self.0.extent(ino, offset)?)
    }

    pub fn punch(&mut self, ino: Ino, start: u64, end: u64) -> FsResult<u64> {
        Ok(self.0.punch(ino, start, end)?)
    }

    // Names

    pub fn lookup(&self, directory: Ino, name: &str) -> FsResult<Option<Ino>> {
        Ok(self.0.lookup(directory, name)?)
    }

    pub fn list(&self, directory: Ino) -> FsResult<Vec<DirectoryEntry>> {
        let entry = |entry: ext2::Entry| DirectoryEntry {
            name: entry.name,
            ino: entry.ino,
            kind: entry.kind.into(),
        };
        let entries = self.0.list(directory)?;
        Ok(entries.into_iter().map(entry).collect())
    }

    pub fn create(&mut self, directory: Ino, name: &str, node: &NewNode) -> FsResult<Ino> {
        let new = New {
            content: match node.content {
                NewContent::File => Content::File,
                NewContent::Directory => Content::Directory,
                NewContent::Symlink(target) => Content::Symlink(target),
                NewContent::Fifo => Content::Fifo,
                NewContent::Socket => Content::Socket,
            },
            owner: node.owner,
            group: node.group,
            mode: node.mode,
        };
        Ok(self.0.create(directory, name, &new)?)
    }

    pub fn read_link(&self, ino: Ino) -> FsResult<Vec<u8>> {
        Ok(self.0.read_link(ino)?)
    }

    pub fn link(&mut self, directory: Ino, name: &str, ino: Ino) -> FsResult<()> {
        Ok(self.0.link(directory, name, ino)?)
    }

    pub fn unlink(&mut self, directory: Ino, name: &str) -> FsResult<()> {
        Ok(self.0.unlink(directory, name)?)
    }

    pub fn remove_directory(&mut self, directory: Ino, name: &str) -> FsResult<()> {
        Ok(self.0.remove_directory(directory, name)?)
    }

    pub fn rename(&mut self, from: Ino, name: &str, to: Ino, new: &str) -> FsResult<()> {
        Ok(self.0.rename(from, name, to, new)?)
    }
}
