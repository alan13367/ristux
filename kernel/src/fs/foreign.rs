//! ext4 and NTFS, the volumes of other systems. The crate `ristux-foreign` reads them, and nothing
//! can write to them. Files of NTFS get owners and rights from whoever mounts it, as with FAT.

use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};

pub use ristux_foreign::Format;
use ristux_foreign::{Error, Info, Kind, Volume};

use super::{
    fat::{Part, Rights},
    node::{
        DirectoryEntry, FsResult, Ino, NewNode, NewTimes, NodeInfo, NodeKind, VfsError, VolumeStats,
    },
};
use crate::{
    security::{FileMetadata, FileMode},
    storage::block::Disk,
};

const SECTOR: u64 = 512;
/// As Linux names them.
const EXT4_MAGIC: u64 = 0xef53;
const NTFS_MAGIC: u64 = 0x5346_544e;

impl ristux_foreign::Disk for Part {
    fn len(&self) -> u64 {
        ristux_fat::Disk::len(self)
    }

    fn read(&self, place: u64, output: &mut [u8]) -> ristux_foreign::Result<()> {
        ristux_fat::Disk::read(self, place, output).map_err(|_| Error::Disk)
    }
}

impl From<Error> for VfsError {
    fn from(err: Error) -> Self {
        match err {
            Error::NotFound => Self::NotFound,
            Error::NotDirectory => Self::NotDirectory,
            Error::IsDirectory => Self::IsDirectory,
            Error::Unsupported => Self::Unsupported,
            Error::Unknown => Self::Invalid,
            Error::NoMemory => Self::OutOfMemory,
            Error::Damaged | Error::Disk => Self::Io,
        }
    }
}

pub struct ForeignFs {
    volume: Volume,
    rights: Rights,
    /// How often each file is in use.
    uses: BTreeMap<Ino, usize>,
}

impl ForeignFs {
    /// Reads the journal, or which clusters are free. That can take a while.
    pub fn mount(
        disk: Arc<Disk>,
        start: u64,
        sectors: u64,
        format: Format,
        rights: Rights,
    ) -> FsResult<Self> {
        let part = Part::new(disk, start, sectors * SECTOR);
        let volume = Volume::open(part, format).map_err(|err| match err {
            Error::Damaged => {
                crate::println!("{}: the volume is damaged.", name(format));
                VfsError::Invalid
            }
            Error::Unsupported => {
                crate::println!("{}: the volume has something unknown.", name(format));
                VfsError::Invalid
            }
            err => err.into(),
        })?;
        if volume.was_in_use() && format == Format::Ntfs {
            crate::println!("NTFS: not unmounted last time; the newest changes may be missing.");
        }
        Ok(Self {
            volume,
            rights,
            uses: BTreeMap::new(),
        })
    }

    /// The type as `/proc/mounts` has it.
    pub fn kind(&self) -> &'static str {
        match self.volume.format() {
            Format::Ext4 => "ext4",
            Format::Ntfs => "ntfs",
        }
    }

    pub fn root(&self) -> Ino {
        self.volume.root()
    }

    pub fn is_in_use(&self) -> bool {
        !self.uses.is_empty()
    }

    pub fn stats(&self) -> VolumeStats {
        let stats = self.volume.stats();
        VolumeStats {
            magic: match self.volume.format() {
                Format::Ext4 => EXT4_MAGIC,
                Format::Ntfs => NTFS_MAGIC,
            },
            block_size: stats.block_bytes,
            blocks: stats.blocks,
            blocks_free: stats.free,
            files: stats.files,
            files_free: stats.files_free,
        }
    }

    pub fn take_deleted(&mut self) -> Vec<Ino> {
        Vec::new()
    }

    pub fn retain(&mut self, ino: Ino) {
        *self.uses.entry(ino).or_default() += 1;
    }

    pub fn release(&mut self, ino: Ino) -> FsResult<()> {
        if let Some(count) = self.uses.get_mut(&ino) {
            *count -= 1;
            if *count == 0 {
                self.uses.remove(&ino);
            }
        }
        Ok(())
    }

    fn metadata(&self, info: &Info) -> FileMetadata {
        const WRITE: u16 = 0o222;

        if let Some(owner) = info.owner {
            return FileMetadata {
                owner: owner.user,
                group: owner.group,
                mode: FileMode::new(owner.mode),
            };
        }
        let mode = match info.kind {
            Kind::Directory => 0o777 & !self.rights.directory_mask,
            Kind::Symlink => 0o777,
            _ if info.is_read_only => 0o777 & !WRITE & !self.rights.file_mask,
            _ => 0o777 & !self.rights.file_mask,
        };
        FileMetadata {
            owner: self.rights.owner,
            group: self.rights.group,
            mode: FileMode::new(mode),
        }
    }

    pub fn info(&self, ino: Ino) -> FsResult<NodeInfo> {
        let info = self.volume.info(ino)?;
        Ok(NodeInfo {
            ino,
            kind: node_kind(info.kind),
            metadata: self.metadata(&info),
            size: info.size,
            links: info.links,
            sectors: info.room / SECTOR,
            atime: info.accessed,
            mtime: info.modified,
            ctime: info.changed,
        })
    }

    pub fn read(&self, ino: Ino, offset: u64, output: &mut [u8]) -> FsResult<usize> {
        Ok(self.volume.read(ino, offset, output)?)
    }

    pub fn extent(&self, ino: Ino, offset: u64) -> FsResult<(bool, u64)> {
        Ok(self.volume.extent(ino, offset)?)
    }

    pub fn lookup(&self, directory: Ino, name: &str) -> FsResult<Option<Ino>> {
        Ok(self.volume.lookup(directory, name)?)
    }

    pub fn list(&self, directory: Ino) -> FsResult<Vec<DirectoryEntry>> {
        let entry = |(name, ino, kind): (String, Ino, Kind)| DirectoryEntry {
            name,
            ino,
            kind: node_kind(kind),
        };
        let names = self.volume.list(directory)?;
        Ok(names.into_iter().map(entry).collect())
    }

    pub fn read_link(&self, ino: Ino) -> FsResult<Vec<u8>> {
        Ok(self.volume.read_link(ino)?)
    }

    // The mount is read-only, so nobody gets here. If somebody does, nothing happens.

    pub fn write(&mut self, _: Ino, _: u64, _: &[u8]) -> FsResult<usize> {
        Err(VfsError::ReadOnly)
    }

    pub fn set_size(&mut self, _: Ino, _: u64) -> FsResult<()> {
        Err(VfsError::ReadOnly)
    }

    pub fn allocate(&mut self, _: Ino, _: u64, _: u64) -> FsResult<u64> {
        Err(VfsError::ReadOnly)
    }

    pub fn punch(&mut self, _: Ino, _: u64, _: u64) -> FsResult<u64> {
        Err(VfsError::ReadOnly)
    }

    pub fn set_mode(&mut self, _: Ino, _: u16) -> FsResult<()> {
        Err(VfsError::ReadOnly)
    }

    pub fn set_owner(&mut self, _: Ino, _: u32, _: u32) -> FsResult<()> {
        Err(VfsError::ReadOnly)
    }

    pub fn set_times(&mut self, _: Ino, _: NewTimes) -> FsResult<()> {
        Err(VfsError::ReadOnly)
    }

    pub fn create(&mut self, _: Ino, _: &str, _: &NewNode) -> FsResult<Ino> {
        Err(VfsError::ReadOnly)
    }

    pub fn link(&mut self, _: Ino, _: &str, _: Ino) -> FsResult<()> {
        Err(VfsError::ReadOnly)
    }

    pub fn unlink(&mut self, _: Ino, _: &str) -> FsResult<()> {
        Err(VfsError::ReadOnly)
    }

    pub fn remove_directory(&mut self, _: Ino, _: &str) -> FsResult<()> {
        Err(VfsError::ReadOnly)
    }

    pub fn rename(&mut self, _: Ino, _: &str, _: Ino, _: &str) -> FsResult<()> {
        Err(VfsError::ReadOnly)
    }
}

fn name(format: Format) -> &'static str {
    match format {
        Format::Ext4 => "Ext4",
        Format::Ntfs => "NTFS",
    }
}

/// A device of another system means nothing here, so it is only a pipe that nobody uses.
fn node_kind(kind: Kind) -> NodeKind {
    match kind {
        Kind::File => NodeKind::File,
        Kind::Directory => NodeKind::Directory,
        Kind::Symlink => NodeKind::Symlink,
        Kind::Other => NodeKind::Fifo,
    }
}
