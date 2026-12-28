//! FAT and exFAT, as sticks and memory cards have them. The crate `ristux-fat` knows the volumes,
//! and this gives them what other file systems have: owners and rights, which are the same for all
//! files of a volume and come from whoever mounts it.

use alloc::{string::String, sync::Arc, vec::Vec};

use ristux_fat::{Error, Info, Volume};
pub use ristux_fat::{Progress, waiting_pages};

use super::node::{
    DirectoryEntry, FsResult, Ino, NewContent, NewNode, NewTimes, NodeInfo, NodeKind, VfsError,
    VolumeStats,
};
use crate::{
    memory::page::Page,
    security::{FileMetadata, FileMode, GroupId, UserId},
    storage::block::Disk,
    time,
};

const SECTOR: u64 = 512;
/// As Linux names them.
const FAT_MAGIC: u64 = 0x4d44;
const EXFAT_MAGIC: u64 = 0x2011_bab0;

/// The part of a disk with a volume.
pub struct Part {
    disk: Arc<Disk>,
    start: u64,
    len: u64,
}

impl Part {
    /// `start` is a sector, and `len` is in bytes.
    pub fn new(disk: Arc<Disk>, start: u64, len: u64) -> Self {
        Self { disk, start, len }
    }

    fn sector(&self, place: u64, len: usize) -> ristux_fat::Result<u64> {
        let end = place.checked_add(len as u64);
        let is_right = place % SECTOR == 0 && end.is_some_and(|end| end <= self.len);
        match is_right {
            true => Ok(self.start + place / SECTOR),
            false => Err(Error::Damaged),
        }
    }
}

impl ristux_fat::Disk for Part {
    fn len(&self) -> u64 {
        self.len
    }

    fn read(&self, place: u64, output: &mut [u8]) -> ristux_fat::Result<()> {
        if place
            .checked_add(output.len() as u64)
            .is_none_or(|end| end > self.len)
        {
            return Err(Error::Damaged);
        }
        let read = self.disk.read_bytes(self.start * SECTOR + place, output);
        match read {
            Ok(count) if count == output.len() => Ok(()),
            _ => Err(Error::Disk),
        }
    }

    fn write(&self, place: u64, input: &[u8]) -> ristux_fat::Result<()> {
        let sector = self.sector(place, input.len())?;
        let written = self.disk.write_sectors(sector, input);
        written.map_err(|_| Error::Disk)
    }

    fn flush(&self) -> ristux_fat::Result<()> {
        self.disk.flush().map_err(|_| Error::Disk)
    }
}

/// A page with changes that wait for the disk.
pub struct Sheet(Page);

impl ristux_fat::Page for Sheet {
    fn new() -> Option<Self> {
        Page::new().ok().map(Self)
    }

    fn read(&self, start: usize, output: &mut [u8]) {
        self.0.read(start, output);
    }

    fn write(&mut self, start: usize, input: &[u8]) {
        self.0.write(start, input);
    }
}

pub type Work = ristux_fat::Work<Part, Sheet>;

impl From<Error> for VfsError {
    fn from(err: Error) -> Self {
        match err {
            Error::NotFound => Self::NotFound,
            Error::NotDirectory => Self::NotDirectory,
            Error::IsDirectory => Self::IsDirectory,
            Error::NotEmpty => Self::NotEmpty,
            Error::Exists => Self::AlreadyExists,
            Error::WrongName | Error::Unknown => Self::Invalid,
            Error::LongName => Self::NameTooLong,
            Error::NoSpace => Self::NoSpace,
            Error::TooLarge => Self::TooLarge,
            Error::Gap => Self::Gap(0),
            Error::NoMemory => Self::OutOfMemory,
            Error::ReadOnly => Self::ReadOnly,
            Error::Damaged | Error::Disk => Self::Io,
        }
    }
}

/// What whoever mounts a volume says about its files.
#[derive(Clone, Copy, Debug)]
pub struct Rights {
    pub owner: UserId,
    pub group: GroupId,
    /// Rights that files and directories do not have.
    pub file_mask: u16,
    pub directory_mask: u16,
    /// What the local time is ahead of UTC, in seconds. The volumes have local times.
    pub ahead: i64,
    pub is_read_only: bool,
}

pub struct FatFs {
    volume: Volume<Part, Sheet>,
    rights: Rights,
}

fn now() -> u64 {
    time::now_nanos()
}

impl FatFs {
    /// Reads which clusters are free, which takes a while on a large volume.
    pub fn mount(disk: Arc<Disk>, start: u64, sectors: u64, rights: Rights) -> FsResult<Self> {
        let is_read_only = rights.is_read_only || disk.is_read_only();
        let part = Part::new(disk, start, sectors * SECTOR);
        let volume = Volume::open(Arc::new(part), is_read_only, rights.ahead);
        let volume = volume.map_err(|err| match err {
            Error::Damaged => {
                crate::println!("FAT: the volume is damaged.");
                VfsError::Invalid
            }
            err => err.into(),
        })?;
        if volume.was_in_use() {
            crate::println!("FAT: not unmounted last time; some clusters may be lost.");
        }
        Ok(Self { volume, rights })
    }

    /// The type as `/proc/mounts` has it.
    pub fn kind(&self) -> &'static str {
        match self.volume.stats().is_exfat {
            true => "exfat",
            false => "vfat",
        }
    }

    // Saving

    pub fn prepare(&mut self) -> FsResult<()> {
        Ok(self.volume.prepare()?)
    }

    pub fn progress(&self) -> (Arc<Progress>, u64) {
        self.volume.progress()
    }

    pub fn is_saving(&self) -> bool {
        self.volume.is_saving()
    }

    pub fn has_held_blocks(&self) -> bool {
        self.volume.has_freed()
    }

    pub fn begin_saving(&mut self) -> FsResult<Option<Work>> {
        Ok(self.volume.begin_saving()?)
    }

    pub fn begin_resting(&mut self) -> FsResult<Option<Work>> {
        self.volume.prepare()?;
        Ok(self.volume.begin_resting()?)
    }

    pub fn finish_saving(&mut self, work: Work, result: ristux_fat::Result<()>) {
        if result.is_err() {
            crate::println!("FAT: cannot save changes. Nothing more is written.");
        }
        self.volume.finish_saving(work, result);
    }

    /// With `clean`, everything is saved now, and nobody may be saving already.
    pub fn sync(&mut self, clean: bool) -> FsResult<()> {
        match clean {
            true => Ok(self.volume.save()?),
            false => Ok(()),
        }
    }

    // Files

    pub fn root(&self) -> Ino {
        ristux_fat::ROOT
    }

    pub fn is_in_use(&self) -> bool {
        self.volume.is_in_use()
    }

    pub fn stats(&self) -> VolumeStats {
        let stats = self.volume.stats();
        VolumeStats {
            magic: if stats.is_exfat {
                EXFAT_MAGIC
            } else {
                FAT_MAGIC
            },
            block_size: stats.cluster_bytes,
            blocks: stats.clusters,
            blocks_free: stats.free,
            blocks_available: stats.free,
            files: 0,
            files_free: 0,
        }
    }

    pub fn take_deleted(&mut self) -> Vec<Ino> {
        self.volume.take_deleted()
    }

    pub fn retain(&mut self, ino: Ino) {
        self.volume.retain(ino);
    }

    pub fn release(&mut self, ino: Ino) -> FsResult<()> {
        Ok(self.volume.release(ino)?)
    }

    fn mode(&self, info: &Info) -> u16 {
        // On a directory, the note against writing means something else.
        match (info.is_directory, info.is_read_only) {
            (true, _) => 0o777 & !self.rights.directory_mask,
            (false, true) => 0o555 & !self.rights.file_mask,
            (false, false) => 0o777 & !self.rights.file_mask,
        }
    }

    pub fn info(&self, ino: Ino) -> FsResult<NodeInfo> {
        let info = self.volume.info(ino)?;
        Ok(NodeInfo {
            ino,
            kind: match info.is_directory {
                true => NodeKind::Directory,
                false => NodeKind::File,
            },
            metadata: FileMetadata {
                owner: self.rights.owner,
                group: self.rights.group,
                mode: FileMode::new(self.mode(&info)),
            },
            size: info.size,
            links: info.has_name.into(),
            sectors: info.room / SECTOR,
            atime: info.accessed,
            mtime: info.modified,
            ctime: info.modified,
        })
    }

    /// Only the right to write can change, for all at once. As on Linux, everything else does
    /// nothing, because too many programs would stop at an error.
    pub fn set_mode(&mut self, ino: Ino, mode: u16) -> FsResult<()> {
        const WRITE: u16 = 0o222;

        let info = self.volume.info(ino)?;
        if info.is_directory {
            return Ok(());
        }
        let possible = 0o777 & !self.rights.file_mask;
        let is_same = mode & 0o555 & possible == possible & 0o555;
        let is_read_only = match mode & WRITE & possible {
            0 => true,
            writes if writes == possible & WRITE => false,
            _ => return Ok(()),
        };
        if is_same && is_read_only != info.is_read_only {
            self.volume.set_read_only(ino, is_read_only)?;
        }
        Ok(())
    }

    pub fn set_owner(&mut self, _: Ino, owner: UserId, group: GroupId) -> FsResult<()> {
        match (owner, group) == (self.rights.owner, self.rights.group) {
            true => Ok(()),
            false => Err(VfsError::NotOwner),
        }
    }

    pub fn set_times(&mut self, ino: Ino, times: NewTimes) -> FsResult<()> {
        if ino == self.root() {
            return Ok(());
        }
        Ok(self.volume.set_times(ino, times.atime, times.mtime)?)
    }

    pub fn read(&self, ino: Ino, offset: u64, output: &mut [u8]) -> FsResult<usize> {
        Ok(self.volume.read(ino, offset, output)?)
    }

    /// Gives `Gap` if something before is missing. `allocate` writes that.
    pub fn write(&mut self, ino: Ino, offset: u64, input: &[u8]) -> FsResult<usize> {
        let result = self.volume.write(ino, offset, input, now());
        result.map_err(|err| match err {
            Error::Gap => VfsError::Gap(offset),
            err => err.into(),
        })
    }

    pub fn set_size(&mut self, ino: Ino, size: u64) -> FsResult<()> {
        let result = self.volume.set_size(ino, size, now());
        result.map_err(|err| match err {
            Error::Gap => VfsError::Gap(size),
            err => err.into(),
        })
    }

    /// Writes zeros up to a place, or a part of them. Returns where it stopped.
    pub fn allocate(&mut self, ino: Ino, _: u64, end: u64) -> FsResult<u64> {
        let reached = self.volume.fill(ino, end, now())?;
        Ok(reached.min(end))
    }

    /// These volumes cannot leave out a part of a file.
    pub fn punch(&mut self, _: Ino, _: u64, _: u64) -> FsResult<u64> {
        Err(VfsError::Unsupported)
    }

    pub fn extent(&self, _: Ino, _: u64) -> FsResult<(bool, u64)> {
        Ok((true, u64::MAX))
    }

    // Names

    pub fn lookup(&self, directory: Ino, name: &str) -> FsResult<Option<Ino>> {
        Ok(self.volume.lookup(directory, name)?)
    }

    pub fn list(&self, directory: Ino) -> FsResult<Vec<DirectoryEntry>> {
        let entry = |(name, ino, is_directory): (String, Ino, bool)| DirectoryEntry {
            name,
            ino,
            kind: match is_directory {
                true => NodeKind::Directory,
                false => NodeKind::File,
            },
        };
        let names = self.volume.list(directory)?;
        Ok(names.into_iter().map(entry).collect())
    }

    pub fn create(&mut self, directory: Ino, name: &str, node: &NewNode) -> FsResult<Ino> {
        let is_directory = match node.content {
            NewContent::File => false,
            NewContent::Directory => true,
            NewContent::Symlink(_) | NewContent::Fifo | NewContent::Socket => {
                return Err(VfsError::NotOwner);
            }
        };
        Ok(self.volume.create(directory, name, is_directory, now())?)
    }

    pub fn read_link(&self, _: Ino) -> FsResult<Vec<u8>> {
        Err(VfsError::Invalid)
    }

    pub fn link(&mut self, _: Ino, _: &str, _: Ino) -> FsResult<()> {
        Err(VfsError::NotOwner)
    }

    pub fn unlink(&mut self, directory: Ino, name: &str) -> FsResult<()> {
        Ok(self.volume.unlink(directory, name, now())?)
    }

    pub fn remove_directory(&mut self, directory: Ino, name: &str) -> FsResult<()> {
        Ok(self.volume.remove_directory(directory, name, now())?)
    }

    pub fn rename(&mut self, from: Ino, name: &str, to: Ino, new: &str) -> FsResult<()> {
        Ok(self.volume.rename((from, name), (to, new), now())?)
    }
}
