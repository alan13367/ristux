//! The ext2 filesystem on a disk or on a partition of it.
//!
//! Files are known by their inode number here. Paths, permissions, and open files are the business
//! of whoever uses this, and so are the disk, memory, locks, and the clock: see `Host`.
//!
//! With a journal, changes are kept in memory for some time, and an operation is
//! on the disk either completely or not at all; see `journal`. The volume with the
//! system gets one when it is mounted for the first time.
//!
//! Without a journal, changes go to the disk at once, in an order that keeps other
//! files safe if the power fails: new data before the pointers to it, and
//! removed pointers before their blocks can be used again. What can be left
//! behind is space that belongs to no file, and a wrong count of free blocks,
//! which the next mount corrects.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod checked_cell;
mod host;
mod journal;
mod names;

use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};

use checked_cell::CheckedCell;
pub use host::{
    Content, Disk, Entry, Error, Host, Info, Ino, Kind, Lock, New, PAGE, Page, Result, Stats, Times,
};
use host::buffer;
use journal::Journal;
pub use journal::{HAS_CHANGED, Progress, Work, waiting_blocks};
use names::Names;

const NAME_MAX: usize = 255;

/// There is a journal, which makes it ext3.
const COMPAT_JOURNAL: u32 = 0x4;
/// The journal may have something that is not in its place.
const INCOMPAT_RECOVER: u32 = 0x4;
/// Directory entries that store the type of the file.
const INCOMPAT_FILETYPE: u32 = 0x2;
/// Sparse superblock copies.
const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
/// Files of 2 GiB and more.
const RO_COMPAT_LARGE_FILE: u32 = 0x2;
const MAGIC: u16 = 0xEF53;
const STATE_CLEAN: u16 = 1;
const ROOT: Ino = 2;
/// The inode that is reserved for the journal.
const JOURNAL: u32 = 8;
/// Volumes with fewer blocks do not get a journal.
const MIN_FOR_JOURNAL: u32 = 16 * 1024;
/// How many blocks a new journal has: a part of the volume in these bounds.
const JOURNAL_BLOCKS: (u32, u32) = (1024, 8192);
const JOURNAL_SHARE: u32 = 64;
const DIRECT: usize = 12;
const POINTERS: usize = 15;
const DESCRIPTOR: usize = 32;
/// Part of an inode that every filesystem has.
const INODE_BYTES: usize = 128;
/// More fields, which new inodes get if there is room.
const EXTRA_BYTES: u16 = 32;
const CTIME_EXTRA: usize = 132;
const MTIME_EXTRA: usize = 136;
const ATIME_EXTRA: usize = 140;
/// The time at which it was deleted. Until then, the next inode in the list of those that
/// have no name any more.
const DELETED_AT: usize = 20;
const FLAGS: usize = 32;
/// The directory has an index, which is wrong once a name is added without it.
const FLAG_INDEX: u32 = 0x1000;
const NANOS: u64 = 1_000_000_000;
const MAX_LINKS: u16 = 32000;
/// A larger file would overflow the count of its sectors.
const MAX_FILE: u64 = 1 << 40;
/// Largest piece that is read or written at once.
const MAX_TRANSFER: usize = 64 * 1024;
/// A symbolic link up to this length is stored in the inode.
const SHORT_LINK: usize = POINTERS * 4;

const S_IFMT: u16 = 0o170000;
const S_IFIFO: u16 = 0o010000;
const S_IFDIR: u16 = 0o040000;
const S_IFREG: u16 = 0o100000;
const S_IFLNK: u16 = 0o120000;
const S_IFSOCK: u16 = 0o140000;

/// Where a volume is.
pub(crate) struct Place<H: Host> {
    disk: Arc<H::Disk>,
    start_sector: u64,
    block_size: usize,
}

impl<H: Host> Clone for Place<H> {
    fn clone(&self) -> Self {
        Self {
            disk: self.disk.clone(),
            ..*self
        }
    }
}

pub struct Volume<H: Host> {
    place: Place<H>,
    block_size: usize,
    blocks_count: u32,
    /// Where the first group starts: 1 with 1 KiB blocks, otherwise 0.
    first_block: u32,
    inodes_count: u32,
    blocks_per_group: u32,
    inodes_per_group: u32,
    inode_size: usize,
    /// Whether directory entries store the type of the file.
    typed_entries: bool,
    large_files: bool,
    /// Whether there is a journal on the disk, also one that is not used now.
    has_journal: bool,
    /// Nobody uses it for longer than one call.
    journal: Option<CheckedCell<Journal<H>>>,
    /// Files that have no name any more but are still open. The disk has them as a list from
    /// the last to the first, so that the next mount can delete them after a crash.
    nameless: Vec<u32>,
    groups: Vec<BlockGroup>,
    /// First and last group whose counts differ from the disk.
    changed_groups: Option<(usize, usize)>,
    /// How often each file or directory is open. One that is deleted while open
    /// keeps its contents until it is closed.
    open: H::Lock<BTreeMap<u32, usize>>,
    names: H::Lock<Names>,
    /// Files that are gone, for others to forget them, too.
    deleted: Vec<Ino>,
}

#[derive(Clone, Copy)]
struct BlockGroup {
    block_bitmap: u32,
    inode_bitmap: u32,
    inode_table: u32,
    free_blocks: u16,
    free_inodes: u16,
    directories: u16,
}

#[derive(Clone)]
struct Inode {
    mode: u16,
    uid: u32,
    gid: u32,
    size: u64,
    /// Nanoseconds since 1970.
    atime: u64,
    ctime: u64,
    mtime: u64,
    links: u16,
    /// Blocks in use, also those with pointers, in units of 512 bytes.
    sectors: u32,
    blocks: [u32; POINTERS],
}

/// Way to a data block: an entry of the inode, and then one entry in each of
/// `depth` pointer blocks.
struct Position {
    slot: usize,
    depth: usize,
    offsets: [usize; 3],
}

/// Consecutive blocks on the disk. For a gap in a file, `first` is 0.
#[derive(Clone, Copy)]
struct Run {
    first: u32,
    count: usize,
}

/// Entry in a directory block.
#[derive(Clone, Copy)]
struct Record {
    offset: usize,
    len: usize,
    ino: u32,
    name_len: usize,
    kind: u8,
}

/// Where a name was found, with the contents of its block.
struct Found {
    ino: u32,
    record: Record,
    /// The entry before it in the same block.
    previous: Option<Record>,
    /// The block on the disk, and which one of the directory it is.
    block: u32,
    index: u32,
    data: Vec<u8>,
}

impl Inode {
    fn new(node: &New, now: u64) -> Self {
        let kind = match node.content {
            Content::File => S_IFREG,
            Content::Directory => S_IFDIR,
            Content::Symlink(_) => S_IFLNK,
            Content::Fifo => S_IFIFO,
            Content::Socket => S_IFSOCK,
        };
        Self {
            mode: kind | (node.mode & 0o7777),
            uid: node.owner,
            gid: node.group,
            size: 0,
            atime: now,
            ctime: now,
            mtime: now,
            links: 1,
            sectors: 0,
            blocks: [0; POINTERS],
        }
    }

    fn kind(&self) -> Result<Kind> {
        match self.mode & S_IFMT {
            S_IFREG => Ok(Kind::File),
            S_IFDIR => Ok(Kind::Directory),
            S_IFLNK => Ok(Kind::Symlink),
            S_IFIFO => Ok(Kind::Fifo),
            S_IFSOCK => Ok(Kind::Socket),
            _ => Err(Error::Unknown),
        }
    }

    fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    fn is_file(&self) -> bool {
        self.mode & S_IFMT == S_IFREG
    }

    fn is_symlink(&self) -> bool {
        self.mode & S_IFMT == S_IFLNK
    }

    /// Whether the pointers are the text of a symbolic link.
    fn is_short_link(&self) -> bool {
        self.is_symlink() && self.sectors == 0
    }

    fn touch(&mut self, now: u64) {
        self.mtime = now;
        self.ctime = now;
    }
}

impl<H: Host> Volume<H> {
    /// Opens the filesystem that starts at a sector of a disk and may use `sectors`. With
    /// `adds_journal`, it gets a journal if it has none.
    pub fn mount(
        disk: Arc<H::Disk>,
        start_sector: u64,
        sectors: u64,
        adds_journal: bool,
    ) -> Result<Self> {
        let is_memory = disk.spare_bytes().is_some();
        let (mut fs, mut superblock) = Self::open(disk.clone(), start_sector, sectors)?;
        let mut journal = None;
        if fs.has_journal {
            if le_u32(&superblock, 224) != JOURNAL {
                H::say(format_args!("Ext2: the journal is somewhere else."));
                return Err(Error::Invalid);
            }
            journal = Some(Journal::open(&fs.place, fs.journal_blocks()?)?);
            // What was in the journal can have changed everything.
            (fs, superblock) = Self::open(disk, start_sector, sectors)?;
        }
        if !fs.read_inode(ROOT as u32)?.is_dir() {
            H::say(format_args!("Ext2: the root directory is damaged."));
            return Err(Error::Invalid);
        }
        if !fs.has_journal && le_u16(&superblock, 58) & STATE_CLEAN == 0 {
            H::say(format_args!(
                "Ext2: not unmounted last time; counting free blocks and files."
            ));
            fs.recount()?;
        }
        if !fs.has_journal && adds_journal && !is_memory && le_u32(&superblock, 76) >= 1 {
            journal = fs.add_journal()?;
        }
        if fs.has_journal {
            fs.read_nameless(le_u32(&superblock, 232))?;
        }
        fs.write_superblock(false)?;
        fs.place.flush()?;
        fs.journal = journal.map(CheckedCell::new);
        fs.delete_nameless()?;
        Ok(fs)
    }

    /// Reads the superblock and the groups.
    fn open(disk: Arc<H::Disk>, start_sector: u64, sectors: u64) -> Result<(Self, [u8; 1024])> {
        let mut superblock = [0u8; 1024];
        disk.read(start_sector + 2, &mut superblock)?;
        if le_u16(&superblock, 56) != MAGIC {
            return Err(Error::Invalid);
        }
        let inodes_count = le_u32(&superblock, 0);
        let blocks_count = le_u32(&superblock, 4);
        let first_block = le_u32(&superblock, 20);
        let log_block_size = le_u32(&superblock, 24);
        let blocks_per_group = le_u32(&superblock, 32);
        let inodes_per_group = le_u32(&superblock, 40);
        let revision = le_u32(&superblock, 76);
        if log_block_size > 2 {
            H::say(format_args!("Ext2: the block size is not supported."));
            return Err(Error::Invalid);
        }
        let block_size = 1024usize << log_block_size;
        // A bitmap fills one block at most.
        let bits_per_block = block_size as u32 * 8;
        let (inode_size, compat, incompat, ro_compat) = if revision >= 1 {
            (
                usize::from(le_u16(&superblock, 88)),
                le_u32(&superblock, 92),
                le_u32(&superblock, 96),
                le_u32(&superblock, 100),
            )
        } else {
            (INODE_BYTES, 0, 0, 0)
        };
        if !(1..=bits_per_block).contains(&blocks_per_group)
            || !(1..=bits_per_block).contains(&inodes_per_group)
            || first_block >= blocks_count
            || inodes_count < ROOT as u32
            || !(INODE_BYTES..=block_size).contains(&inode_size)
            || !inode_size.is_power_of_two()
            || u64::from(blocks_count) * (block_size as u64 / 512) > sectors
        {
            H::say(format_args!("Ext2: the superblock is damaged."));
            return Err(Error::Invalid);
        }
        // Writing to a filesystem with unknown features, such as ext4, would
        // damage it.
        if incompat & !(INCOMPAT_FILETYPE | INCOMPAT_RECOVER) != 0
            || ro_compat & !(RO_COMPAT_SPARSE_SUPER | RO_COMPAT_LARGE_FILE) != 0
        {
            return Err(Error::Unsupported);
        }

        let mut fs = Self {
            place: Place {
                disk,
                start_sector,
                block_size,
            },
            block_size,
            blocks_count,
            first_block,
            inodes_count,
            blocks_per_group,
            inodes_per_group,
            inode_size,
            typed_entries: incompat & INCOMPAT_FILETYPE != 0,
            large_files: ro_compat & RO_COMPAT_LARGE_FILE != 0,
            has_journal: compat & COMPAT_JOURNAL != 0,
            journal: None,
            nameless: Vec::new(),
            groups: Vec::new(),
            changed_groups: None,
            open: H::Lock::new(BTreeMap::new()),
            names: H::Lock::new(Names::new()),
            deleted: Vec::new(),
        };
        fs.read_groups()?;
        Ok((fs, superblock))
    }

    // The journal

    /// Where the blocks of the journal are.
    fn journal_blocks(&self) -> Result<Vec<u32>> {
        let inode = self.read_inode(JOURNAL)?;
        let count = inode.size / self.block_size as u64;
        let mut blocks = Vec::new();
        while (blocks.len() as u64) < count {
            let left = usize::try_from(count).unwrap_or(usize::MAX) - blocks.len();
            let run = self.find_run(&inode, blocks.len() as u64, left)?;
            if !self.holds(run.first, run.count) {
                H::say(format_args!("Ext2: the journal is damaged."));
                return Err(Error::Invalid);
            }
            blocks
                .try_reserve(run.count)
                .map_err(|_| Error::NoMemory)?;
            blocks.extend(run.first..run.first + run.count as u32);
        }
        Ok(blocks)
    }

    /// Makes a journal if there is room for it. The superblock then says that there is one.
    fn add_journal(&mut self) -> Result<Option<Journal<H>>> {
        let (least, most) = JOURNAL_BLOCKS;
        let count = (self.blocks_count / JOURNAL_SHARE).clamp(least, most);
        let size = u64::from(count) * self.block_size as u64;
        if self.blocks_count < MIN_FOR_JOURNAL {
            return Ok(None);
        }
        let mut inode = self.read_inode(JOURNAL)?;
        // One that is there was not finished the last time.
        if inode.mode == 0 && inode.blocks == [0; POINTERS] {
            if self.free_blocks() / 4 < count {
                return Ok(None);
            }
            inode = Inode::new(&New {
                content: Content::File,
                owner: 0,
                group: 0,
                mode: 0o600,
            }, H::now());
            let mut index = 0;
            while index < u64::from(count) {
                let left = (u64::from(count) - index) as usize;
                let gap = self.find_run(&inode, index, left)?;
                let goal = self.goal(ROOT as u32, &inode, index)?;
                let run = self.allocate_run(goal, gap.count)?;
                self.link_run(&mut inode, index, run)?;
                index += run.count as u64;
            }
            inode.size = size;
            self.write_inode(JOURNAL, &inode)?;
        } else if !inode.is_file() || inode.size != size {
            return Ok(None);
        }
        self.save_counts()?;
        let blocks = self.journal_blocks()?;
        Journal::create(&self.place, &blocks)?;
        self.has_journal = true;
        H::say(format_args!("Ext2: added a journal of {} MiB.", size >> 20));
        Journal::open(&self.place, blocks).map(Some)
    }

    /// Reads the list of files that were open, but had no name, when the computer stopped.
    fn read_nameless(&mut self, mut next: u32) -> Result<()> {
        while next != 0 && !self.nameless.contains(&next) {
            let (block, offset) = self.inode_place(next)?;
            let mut data = buffer(self.block_size)?;
            self.read_block(block, &mut data)?;
            self.nameless.push(next);
            next = le_u32(&data[offset..], DELETED_AT);
        }
        self.nameless.reverse();
        Ok(())
    }

    fn delete_nameless(&mut self) -> Result<()> {
        while let Some(ino) = self.nameless.last().copied() {
            let inode = self.read_inode(ino)?;
            if inode.mode != 0 && inode.links == 0 {
                self.destroy(ino, inode)?;
            } else {
                // Linux also has files here that it was cutting off.
                self.remove_nameless(ino)?;
                self.set_next_nameless(ino, None)?;
            }
        }
        Ok(())
    }

    /// Adds a file to the list of those without a name.
    fn add_nameless(&mut self, ino: u32) -> Result<()> {
        if self.has_journal {
            self.set_next_nameless(ino, self.nameless.last().copied())?;
            self.nameless.push(ino);
        }
        Ok(())
    }

    fn remove_nameless(&mut self, ino: u32) -> Result<()> {
        let Some(place) = self.nameless.iter().rposition(|other| *other == ino) else {
            return Ok(());
        };
        self.nameless.remove(place);
        match self.nameless.get(place) {
            Some(later) => {
                let earlier = place.checked_sub(1).map(|place| self.nameless[place]);
                self.set_next_nameless(*later, earlier)
            }
            None => Ok(()),
        }
    }

    fn set_next_nameless(&self, ino: u32, next: Option<u32>) -> Result<()> {
        let (block, offset) = self.inode_place(ino)?;
        let mut data = buffer(self.block_size)?;
        self.read_block(block, &mut data)?;
        put_u32(&mut data[offset..], DELETED_AT, next.unwrap_or(0));
        self.write_blocks(block, &data)
    }

    /// With a journal, how to find out that a transaction is safe, and the number of the one
    /// with the last change.
    pub fn progress(&self) -> Option<(Arc<Progress>, u64)> {
        let journal = self.journal.as_ref()?.borrow();
        Some((journal.progress(), journal.last_change()))
    }

    /// Whether `finish_saving` has not been called yet.
    pub fn is_saving(&self) -> bool {
        let journal = self.journal.as_ref();
        journal.is_some_and(|journal| journal.borrow().is_saving())
    }

    /// Ends the running transaction. The work that it returns must be done, without having
    /// this volume, and then given to `finish_saving`.
    pub fn begin_saving(&mut self) -> Result<Option<Work<H>>> {
        let Some(journal) = &self.journal else {
            return Ok(None);
        };
        let can_begin = {
            let journal = journal.borrow();
            journal.has_running() && !journal.is_saving()
        };
        if !can_begin {
            return Ok(None);
        }
        self.save_counts()?;
        self.write_superblock(false)?;
        let journal = self.journal.as_ref();
        Ok(journal.and_then(|journal| journal.borrow_mut().begin()))
    }

    /// The same for the work that puts everything from the journal in its place.
    pub fn begin_emptying(&mut self) -> Option<Work<H>> {
        self.journal.as_ref()?.borrow_mut().empty()
    }

    pub fn finish_saving(&mut self, work: Work<H>, result: Result<()>) {
        if let Some(journal) = &self.journal {
            journal.borrow_mut().finish(work, result);
        }
    }

    /// Has to be called before a change, so that memory cannot run out in the middle.
    pub fn prepare(&mut self) -> Result<()> {
        match &self.journal {
            Some(journal) => journal.borrow_mut().prepare(),
            None => Ok(()),
        }
    }

    /// Whether there may be more room once the running transaction is safe.
    pub fn has_held_blocks(&self) -> bool {
        let journal = self.journal.as_ref();
        journal.is_some_and(|journal| journal.borrow().has_freed())
    }

    fn read_groups(&mut self) -> Result<()> {
        let count = (self.blocks_count - self.first_block).div_ceil(self.blocks_per_group);
        if u64::from(count) * u64::from(self.inodes_per_group) < u64::from(self.inodes_count) {
            return Err(Error::Invalid);
        }
        self.groups
            .try_reserve_exact(count as usize)
            .map_err(|_| Error::NoMemory)?;
        let per_block = self.block_size / DESCRIPTOR;
        let mut table = buffer(self.block_size)?;
        for index in 0..count as usize {
            if index % per_block == 0 {
                self.read_block(
                    self.first_block + 1 + (index / per_block) as u32,
                    &mut table,
                )?;
            }
            let bytes = &table[index % per_block * DESCRIPTOR..][..DESCRIPTOR];
            let group = BlockGroup {
                block_bitmap: le_u32(bytes, 0),
                inode_bitmap: le_u32(bytes, 4),
                inode_table: le_u32(bytes, 8),
                free_blocks: le_u16(bytes, 12),
                free_inodes: le_u16(bytes, 14),
                directories: le_u16(bytes, 16),
            };
            let table_blocks =
                (self.inodes_per_group as usize * self.inode_size).div_ceil(self.block_size);
            let places = [
                (group.block_bitmap, 1),
                (group.inode_bitmap, 1),
                (group.inode_table, table_blocks),
            ];
            if places
                .iter()
                .any(|(first, count)| !self.holds(*first, *count))
            {
                H::say(format_args!("Ext2: the description of group {} is damaged.", index));
                return Err(Error::Invalid);
            }
            self.groups.push(group);
        }
        Ok(())
    }

    /// Corrects the counts of free blocks and inodes after a crash.
    fn recount(&mut self) -> Result<()> {
        let mut bitmap = buffer(self.block_size)?;
        for index in 0..self.groups.len() {
            self.read_block(self.groups[index].block_bitmap, &mut bitmap)?;
            let blocks = clear_bits(&bitmap, self.blocks_in_group(index));
            self.read_block(self.groups[index].inode_bitmap, &mut bitmap)?;
            let inodes = clear_bits(&bitmap, self.inodes_per_group as usize);
            let group = &self.groups[index];
            if (group.free_blocks, group.free_inodes) != (blocks as u16, inodes as u16) {
                self.change_counts(index, |group| {
                    group.free_blocks = blocks as u16;
                    group.free_inodes = inodes as u16;
                });
            }
        }
        self.save_counts()
    }

    /// Brings the disk up to date. With `clean`, the filesystem is not used any
    /// more after this, and must not be saving. Otherwise, one with a journal is saved with
    /// `begin_saving` instead.
    pub fn sync(&mut self, clean: bool) -> Result<()> {
        if self.journal.is_some() {
            if !clean {
                return Ok(());
            }
            let works = [self.begin_saving()?, None];
            for mut work in works {
                work = work.or_else(|| self.begin_emptying());
                if let Some(work) = work {
                    let result = work.run();
                    self.finish_saving(work, result.clone());
                    result?;
                }
            }
            self.journal = None;
        }
        self.save_counts()?;
        self.write_superblock(clean)?;
        self.place.flush()
    }

    pub fn root(&self) -> Ino {
        ROOT
    }

    /// The files that were deleted since the last call.
    pub fn take_deleted(&mut self) -> Vec<Ino> {
        core::mem::take(&mut self.deleted)
    }

    pub fn is_in_use(&self) -> bool {
        !self.open.lock().is_empty()
    }

    /// Free blocks that can also be filled. What a system in memory changes needs more memory.
    fn usable_blocks(&self) -> u64 {
        let free = u64::from(self.free_blocks());
        let spare = self.place.disk.spare_bytes();
        spare.map_or(free, |spare| free.min(spare / self.block_size as u64))
    }

    pub fn stats(&self) -> Stats {
        Stats {
            magic: u64::from(MAGIC),
            block_size: self.block_size as u64,
            blocks: u64::from(self.blocks_count),
            blocks_free: self.usable_blocks(),
            files: u64::from(self.inodes_count),
            files_free: u64::from(self.free_inodes()),
        }
    }

    /// Keeps a file until `release`, even if its last name is removed.
    pub fn retain(&self, ino: Ino) {
        *self.open.lock().entry(ino as u32).or_insert(0) += 1;
    }

    /// The same as `release`, unless that has to delete the file. Then this returns false.
    pub fn release_if_kept(&self, ino: Ino) -> Result<bool> {
        let ino = ino as u32;
        // This cannot change while others look at the volume.
        if self.read_inode(ino)?.links == 0 {
            return Ok(false);
        }
        let mut open = self.open.lock();
        if let Some(count) = open.get_mut(&ino) {
            *count -= 1;
            if *count == 0 {
                open.remove(&ino);
            }
        }
        Ok(true)
    }

    pub fn release(&mut self, ino: Ino) -> Result<()> {
        let ino = ino as u32;
        let open = self.open.get_mut();
        let Some(count) = open.get_mut(&ino) else {
            return Ok(());
        };
        *count -= 1;
        if *count > 0 {
            return Ok(());
        }
        open.remove(&ino);
        let inode = self.read_inode(ino)?;
        if inode.links == 0 {
            self.destroy(ino, inode)?;
        }
        Ok(())
    }

    pub fn info(&self, ino: Ino) -> Result<Info> {
        let inode = self.read_inode(ino as u32)?;
        Ok(Info {
            ino,
            kind: inode.kind()?,
            owner: inode.uid,
            group: inode.gid,
            mode: inode.mode & 0o7777,
            size: inode.size,
            links: u32::from(inode.links),
            sectors: u64::from(inode.sectors),
            atime: inode.atime,
            mtime: inode.mtime,
            ctime: inode.ctime,
        })
    }

    pub fn set_mode(&mut self, ino: Ino, mode: u16) -> Result<()> {
        let mut inode = self.read_inode(ino as u32)?;
        inode.mode = (inode.mode & S_IFMT) | (mode & 0o7777);
        inode.ctime = H::now();
        self.write_inode(ino as u32, &inode)
    }

    pub fn set_owner(&mut self, ino: Ino, owner: u32, group: u32) -> Result<()> {
        let mut inode = self.read_inode(ino as u32)?;
        inode.uid = owner;
        inode.gid = group;
        inode.ctime = H::now();
        self.write_inode(ino as u32, &inode)
    }

    pub fn set_times(&mut self, ino: Ino, times: Times) -> Result<()> {
        let mut inode = self.read_inode(ino as u32)?;
        inode.atime = times.atime.unwrap_or(inode.atime);
        inode.mtime = times.mtime.unwrap_or(inode.mtime);
        inode.ctime = H::now();
        self.write_inode(ino as u32, &inode)
    }

    // Contents of files

    pub fn read(&self, ino: Ino, offset: u64, output: &mut [u8]) -> Result<usize> {
        let inode = self.read_inode(ino as u32)?;
        if inode.is_dir() {
            return Err(Error::IsDirectory);
        }
        if !inode.is_file() {
            return Err(Error::Invalid);
        }
        self.read_data(&inode, offset, output)
    }

    fn read_data(&self, inode: &Inode, offset: u64, output: &mut [u8]) -> Result<usize> {
        let left = inode.size.saturating_sub(offset);
        let len = output
            .len()
            .min(usize::try_from(left).unwrap_or(usize::MAX));
        let size = self.block_size as u64;
        let mut part_block = Vec::new();
        let mut done = 0;
        while done < len {
            let at = offset + done as u64;
            let skip = (at % size) as usize;
            let rest = &mut output[done..len];
            let wanted = (skip + rest.len()).div_ceil(self.block_size);
            let run = self.find_run(inode, at / size, wanted)?;
            let count = if run.first == 0 {
                let count = (run.count * self.block_size - skip).min(rest.len());
                rest[..count].fill(0);
                count
            } else if skip == 0 && rest.len() >= self.block_size {
                let blocks = run
                    .count
                    .min(rest.len() / self.block_size)
                    .min(MAX_TRANSFER / self.block_size);
                let count = blocks * self.block_size;
                self.read_blocks(run.first, &mut rest[..count])?;
                count
            } else {
                if part_block.is_empty() {
                    part_block = buffer(self.block_size)?;
                }
                self.read_block(run.first, &mut part_block)?;
                let count = (self.block_size - skip).min(rest.len());
                rest[..count].copy_from_slice(&part_block[skip..skip + count]);
                count
            };
            done += count;
        }
        Ok(len)
    }

    /// Returns how much was written, which is less than asked for if the disk is
    /// full.
    pub fn write(&mut self, ino: Ino, offset: u64, input: &[u8]) -> Result<usize> {
        let ino = ino as u32;
        let mut inode = self.read_inode(ino)?;
        if !inode.is_file() {
            return Err(Error::Invalid);
        }
        if input.is_empty() {
            return Ok(0);
        }
        let end = offset.checked_add(input.len() as u64);
        if end.is_none_or(|end| end > MAX_FILE) {
            return Err(Error::TooLarge);
        }
        let result = self.write_data(ino, &mut inode, offset, input);
        // Blocks can have been added even if it failed.
        inode.touch(H::now());
        self.write_inode(ino, &inode)?;
        result
    }

    /// Changes the inode in memory only.
    fn write_data(
        &mut self,
        ino: u32,
        inode: &mut Inode,
        offset: u64,
        input: &[u8],
    ) -> Result<usize> {
        self.clear_end(inode, offset)?;
        let skip = (offset % self.block_size as u64) as usize;
        let mut scratch = buffer(
            (skip + input.len())
                .next_multiple_of(self.block_size)
                .min(MAX_TRANSFER),
        )?;
        let mut done = 0;
        while done < input.len() {
            let at = offset + done as u64;
            match self.write_part(ino, inode, at, &input[done..], &mut scratch) {
                Ok(count) => {
                    done += count;
                    inode.size = inode.size.max(at + count as u64);
                }
                Err(err) if done == 0 => return Err(err),
                Err(_) => break,
            }
        }
        Ok(done)
    }

    /// Writes as much as fits into `scratch` and one run of blocks.
    fn write_part(
        &mut self,
        ino: u32,
        inode: &mut Inode,
        offset: u64,
        input: &[u8],
        scratch: &mut [u8],
    ) -> Result<usize> {
        let index = offset / self.block_size as u64;
        let skip = (offset % self.block_size as u64) as usize;
        let wanted = (skip + input.len())
            .min(scratch.len())
            .div_ceil(self.block_size);
        let mut run = self.find_run(inode, index, wanted)?;
        let is_new = run.first == 0;
        if is_new {
            let goal = self.goal(ino, inode, index)?;
            run = self.allocate_run(goal, run.count)?;
        }
        let data = &mut scratch[..run.count * self.block_size];
        let count = input.len().min(data.len() - skip);
        let result = self
            .fill_blocks(run, is_new, !inode.is_file(), skip, &input[..count], data)
            .and_then(|()| {
                if is_new {
                    self.link_run(inode, index, run)
                } else {
                    Ok(())
                }
            });
        if let Err(err) = result {
            if is_new {
                let _ = self.free((0..run.count as u32).map(|i| run.first + i).collect());
            }
            return Err(err);
        }
        Ok(count)
    }

    /// Writes a run of blocks, keeping what `input` does not cover.
    fn fill_blocks(
        &self,
        run: Run,
        is_new: bool,
        is_metadata: bool,
        skip: usize,
        input: &[u8],
        data: &mut [u8],
    ) -> Result<()> {
        let end = skip + input.len();
        let last = data.len() - self.block_size;
        if is_new {
            data[..skip].fill(0);
            data[end..].fill(0);
        } else {
            if skip > 0 || end < self.block_size {
                self.read_block(run.first, &mut data[..self.block_size])?;
            }
            if last > 0 && end < data.len() {
                self.read_block(run.first + run.count as u32 - 1, &mut data[last..])?;
            }
        }
        data[skip..end].copy_from_slice(input);
        self.put_blocks(run.first, data, is_metadata)
    }

    /// Cuts a file off, or makes it longer without using space.
    pub fn set_size(&mut self, ino: Ino, size: u64) -> Result<()> {
        let ino = ino as u32;
        let mut inode = self.read_inode(ino)?;
        if !inode.is_file() {
            return Err(Error::Invalid);
        }
        if size > MAX_FILE {
            return Err(Error::TooLarge);
        }
        let mut unused = Vec::new();
        if size < inode.size {
            // The end of the last block must read as zeros if the file grows.
            let skip = (size % self.block_size as u64) as usize;
            if skip != 0 {
                let run = self.find_run(&inode, size / self.block_size as u64, 1)?;
                if run.first != 0 {
                    let mut data = buffer(self.block_size)?;
                    self.read_block(run.first, &mut data)?;
                    data[skip..].fill(0);
                    // With a journal, this happens together with the new size.
                    self.put_blocks(run.first, &data, true)?;
                }
            }
            unused = self.cut(&mut inode, size.div_ceil(self.block_size as u64))?;
        } else {
            self.clear_end(&inode, size)?;
        }
        inode.size = size;
        inode.touch(H::now());
        self.write_inode(ino, &inode)?;
        self.free(unused)
    }

    /// Empties the rest of the last block, before a file grows over it up to `start`. After a power
    /// cut, contents can be there that were written, but whose size was not saved.
    fn clear_end(&self, inode: &Inode, start: u64) -> Result<()> {
        let skip = (inode.size % self.block_size as u64) as usize;
        if skip == 0 || start <= inode.size {
            return Ok(());
        }
        let run = self.find_run(inode, inode.size / self.block_size as u64, 1)?;
        if run.first == 0 {
            return Ok(());
        }
        let mut data = buffer(self.block_size)?;
        self.read_block(run.first, &mut data)?;
        if data[skip..].iter().all(|byte| *byte == 0) {
            return Ok(());
        }
        data[skip..].fill(0);
        self.put_blocks(run.first, &data, false)
    }

    /// Gives blocks to the gaps in a part of a file. Returns where it stopped.
    pub fn allocate(&mut self, ino: Ino, start: u64, end: u64) -> Result<u64> {
        let ino = ino as u32;
        let mut inode = self.read_inode(ino)?;
        if !inode.is_file() {
            return Err(Error::Invalid);
        }
        if end > MAX_FILE {
            return Err(Error::TooLarge);
        }
        let block_size = self.block_size as u64;
        let index = start / block_size;
        let missing = end.div_ceil(block_size) - index;
        // Do not fill the disk with something that cannot fit.
        let used = u64::from(inode.sectors / self.sectors_per_block());
        if missing > u64::from(self.free_blocks()) + used {
            return Err(Error::NoSpace);
        }
        let limit = (MAX_TRANSFER / self.block_size).min(missing as usize);
        let mut run = self.find_run(&inode, index, limit)?;
        if run.first == 0 {
            let goal = self.goal(ino, &inode, index)?;
            run = self.allocate_run(goal, run.count)?;
            let empty = buffer(run.count * self.block_size)?;
            let result = self
                .put_blocks(run.first, &empty, false)
                .and_then(|()| self.link_run(&mut inode, index, run));
            if let Err(err) = result {
                let _ = self.free((0..run.count as u32).map(|i| run.first + i).collect());
                self.write_inode(ino, &inode)?;
                return Err(err);
            }
        }
        let stop = end.min((index + run.count as u64) * block_size);
        self.clear_end(&inode, stop)?;
        inode.size = inode.size.max(stop);
        inode.touch(H::now());
        self.write_inode(ino, &inode)?;
        Ok(stop)
    }

    /// Whether a part of a file has blocks, and where that can change next.
    pub fn extent(&self, ino: Ino, offset: u64) -> Result<(bool, u64)> {
        let inode = self.read_inode(ino as u32)?;
        if !inode.is_file() {
            return Err(Error::Invalid);
        }
        let index = offset / self.block_size as u64;
        let run = self.find_run(&inode, index, self.pointers_per_block() as usize)?;
        let end = (index + run.count as u64) * self.block_size as u64;
        Ok((run.first != 0, end))
    }

    /// Takes the blocks away from a part of a file. Returns where it stopped.
    pub fn punch(&mut self, ino: Ino, start: u64, end: u64) -> Result<u64> {
        let ino = ino as u32;
        let mut inode = self.read_inode(ino)?;
        if !inode.is_file() {
            return Err(Error::Invalid);
        }
        // The end of the last block is already empty.
        let block_size = self.block_size as u64;
        let last = end.min(inode.size.next_multiple_of(block_size));
        if start >= last {
            return Ok(end);
        }
        let index = start / block_size;
        let skip = (start % block_size) as usize;
        let blocks = last / block_size - index;
        if skip > 0 || blocks == 0 {
            let stop = last.min((index + 1) * block_size);
            let run = self.find_run(&inode, index, 1)?;
            if run.first != 0 {
                let mut data = buffer(self.block_size)?;
                self.read_block(run.first, &mut data)?;
                data[skip..skip + (stop - start) as usize].fill(0);
                self.put_blocks(run.first, &data, false)?;
            }
            inode.touch(H::now());
            self.write_inode(ino, &inode)?;
            return Ok(if stop == last { end } else { stop });
        }
        let limit = usize::try_from(blocks).unwrap_or(usize::MAX);
        let run = self.find_run(&inode, index, limit)?;
        if run.first != 0 {
            self.unlink_run(&mut inode, index, run.count)?;
        }
        inode.touch(H::now());
        self.write_inode(ino, &inode)?;
        if run.first != 0 {
            self.free((0..run.count as u32).map(|i| run.first + i).collect())?;
        }
        let stop = (index + run.count as u64) * block_size;
        Ok(if stop == last { end } else { stop })
    }

    // Where the blocks of a file are

    fn pointers_per_block(&self) -> u64 {
        self.block_size as u64 / 4
    }

    fn sectors_per_block(&self) -> u32 {
        self.block_size as u32 / 512
    }

    fn position(&self, index: u64) -> Result<Position> {
        if index < DIRECT as u64 {
            return Ok(Position {
                slot: index as usize,
                depth: 0,
                offsets: [0; 3],
            });
        }
        let per_block = self.pointers_per_block();
        let mut rest = index - DIRECT as u64;
        let mut span = per_block;
        for depth in 1..=3 {
            if rest < span {
                let mut offsets = [0; 3];
                for level in (0..depth).rev() {
                    offsets[level] = (rest % per_block) as usize;
                    rest /= per_block;
                }
                return Ok(Position {
                    slot: DIRECT - 1 + depth,
                    depth,
                    offsets,
                });
            }
            rest -= span;
            span *= per_block;
        }
        Err(Error::TooLarge)
    }

    /// Finds up to `limit` blocks of a file that follow each other on the disk,
    /// or the size of a gap. The result never goes beyond one pointer block.
    fn find_run(&self, inode: &Inode, index: u64, limit: usize) -> Result<Run> {
        let position = self.position(index)?;
        if position.depth == 0 {
            return Ok(run_at(
                inode.blocks[position.slot..DIRECT].iter().copied(),
                limit,
            ));
        }
        let leaf = position.offsets[position.depth - 1];
        let mut block = inode.blocks[position.slot];
        let mut table = buffer(self.block_size)?;
        for offset in &position.offsets[..position.depth - 1] {
            if block != 0 {
                self.read_block(block, &mut table)?;
                block = le_u32(&table, offset * 4);
            }
        }
        if block == 0 {
            return Ok(Run {
                first: 0,
                count: (self.pointers_per_block() as usize - leaf).min(limit),
            });
        }
        self.read_block(block, &mut table)?;
        let pointers = table[leaf * 4..].chunks_exact(4);
        Ok(run_at(pointers.map(|bytes| le_u32(bytes, 0)), limit))
    }

    /// Fills a gap that `find_run` found.
    fn link_run(&mut self, inode: &mut Inode, index: u64, run: Run) -> Result<()> {
        let position = self.position(index)?;
        let sectors = self.sectors_per_block();
        let blocks = run.first..run.first + run.count as u32;
        if position.depth == 0 {
            for (slot, block) in inode.blocks[position.slot..].iter_mut().zip(blocks) {
                *slot = block;
            }
            inode.sectors += run.count as u32 * sectors;
            return Ok(());
        }
        let mut block = inode.blocks[position.slot];
        if block == 0 {
            block = self.allocate_pointers(run.first)?;
            inode.blocks[position.slot] = block;
            inode.sectors += sectors;
        }
        let mut table = buffer(self.block_size)?;
        for offset in &position.offsets[..position.depth - 1] {
            self.read_block(block, &mut table)?;
            let mut next = le_u32(&table, offset * 4);
            if next == 0 {
                next = self.allocate_pointers(run.first)?;
                put_u32(&mut table, offset * 4, next);
                self.write_blocks(block, &table)?;
                inode.sectors += sectors;
            }
            block = next;
        }
        self.read_block(block, &mut table)?;
        let leaf = position.offsets[position.depth - 1];
        for (entry, pointer) in table[leaf * 4..].chunks_exact_mut(4).zip(blocks) {
            put_u32(entry, 0, pointer);
        }
        self.write_blocks(block, &table)?;
        inode.sectors += run.count as u32 * sectors;
        Ok(())
    }

    /// Makes a gap of blocks that `find_run` found. The caller frees them.
    fn unlink_run(&mut self, inode: &mut Inode, index: u64, count: usize) -> Result<()> {
        let position = self.position(index)?;
        if position.depth == 0 {
            inode.blocks[position.slot..position.slot + count].fill(0);
        } else {
            let mut block = inode.blocks[position.slot];
            let mut table = buffer(self.block_size)?;
            for offset in &position.offsets[..position.depth - 1] {
                self.read_block(block, &mut table)?;
                block = le_u32(&table, offset * 4);
            }
            self.read_block(block, &mut table)?;
            let leaf = position.offsets[position.depth - 1];
            table[leaf * 4..(leaf + count) * 4].fill(0);
            self.write_blocks(block, &table)?;
        }
        let sectors = count as u32 * self.sectors_per_block();
        inode.sectors = inode.sectors.saturating_sub(sectors);
        Ok(())
    }

    fn allocate_pointers(&mut self, goal: u32) -> Result<u32> {
        let run = self.allocate_run(goal, 1)?;
        let empty = buffer(self.block_size)?;
        if let Err(err) = self.write_blocks(run.first, &empty) {
            let _ = self.free(Vec::from([run.first]));
            return Err(err);
        }
        Ok(run.first)
    }

    /// The best place for a new block: after the one before it in the file, or
    /// near the inode.
    fn goal(&self, ino: u32, inode: &Inode, index: u64) -> Result<u32> {
        if index > 0 {
            let before = self.find_run(inode, index - 1, 1)?;
            if before.first != 0 && before.first + 1 < self.blocks_count {
                return Ok(before.first + 1);
            }
        }
        let group = (ino - 1) / self.inodes_per_group;
        Ok(self.first_block + group * self.blocks_per_group)
    }

    /// Removes all but the first `keep` blocks from a file, and returns them.
    /// They may be freed when the inode is on the disk.
    fn cut(&self, inode: &mut Inode, keep: u64) -> Result<Vec<u32>> {
        let mut unused = Vec::new();
        if inode.is_short_link() || !(inode.is_dir() || inode.is_file() || inode.is_symlink()) {
            return Ok(unused);
        }
        for slot in keep.min(DIRECT as u64) as usize..DIRECT {
            if inode.blocks[slot] != 0 {
                unused.push(core::mem::take(&mut inode.blocks[slot]));
            }
        }
        let mut start = DIRECT as u64;
        let mut span = self.pointers_per_block();
        for depth in 1..=3 {
            let slot = DIRECT - 1 + depth;
            let keep = keep.saturating_sub(start);
            if inode.blocks[slot] != 0
                && self.cut_tree(inode.blocks[slot], depth, keep, &mut unused)?
            {
                inode.blocks[slot] = 0;
            }
            start += span;
            span *= self.pointers_per_block();
        }
        let removed = unused.len() as u32 * self.sectors_per_block();
        inode.sectors = inode.sectors.saturating_sub(removed);
        Ok(unused)
    }

    /// Returns whether nothing is left, so that the pointer block goes too.
    fn cut_tree(
        &self,
        block: u32,
        depth: usize,
        keep: u64,
        unused: &mut Vec<u32>,
    ) -> Result<bool> {
        let per_block = self.pointers_per_block();
        let span = per_block.pow(depth as u32 - 1);
        if keep >= span * per_block {
            return Ok(false);
        }
        let mut table = buffer(self.block_size)?;
        self.read_block(block, &mut table)?;
        unused
            .try_reserve(per_block as usize + 1)
            .map_err(|_| Error::NoMemory)?;
        let mut changed = false;
        for index in keep / span..per_block {
            let at = index as usize * 4;
            let child = le_u32(&table, at);
            if child == 0 {
                continue;
            }
            if depth == 1 {
                unused.push(child);
            } else if !self.cut_tree(child, depth - 1, keep.saturating_sub(index * span), unused)? {
                continue;
            }
            put_u32(&mut table, at, 0);
            changed = true;
        }
        if keep == 0 {
            unused.push(block);
        } else if changed {
            self.write_blocks(block, &table)?;
        }
        Ok(keep == 0)
    }

    // Directories

    fn read_directory(&self, ino: Ino) -> Result<Inode> {
        let inode = self.read_inode(ino as u32)?;
        if !inode.is_dir() {
            return Err(Error::NotDirectory);
        }
        Ok(inode)
    }

    /// For changes: nothing may be added to a directory that was deleted.
    fn open_directory(&self, ino: Ino) -> Result<Inode> {
        let inode = self.read_directory(ino)?;
        if inode.links == 0 {
            return Err(Error::NotFound);
        }
        Ok(inode)
    }

    /// Calls `visit` with each block of a directory until it returns something.
    fn search<T>(
        &self,
        directory: &Inode,
        visit: impl FnMut(u32, u32, &mut Vec<u8>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let blocks = directory.size / self.block_size as u64;
        self.search_in(directory, 0..blocks as u32, visit)
    }

    /// The same with some of the blocks. `visit` gets the block on the disk, and which one of the
    /// directory it is.
    fn search_in<T>(
        &self,
        directory: &Inode,
        blocks: impl IntoIterator<Item = u32>,
        mut visit: impl FnMut(u32, u32, &mut Vec<u8>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let mut data = buffer(self.block_size)?;
        for index in blocks {
            let run = self.find_run(directory, index.into(), 1)?;
            if run.first == 0 {
                continue;
            }
            self.read_block(run.first, &mut data)?;
            if let Some(result) = visit(run.first, index, &mut data)? {
                return Ok(Some(result));
            }
        }
        Ok(None)
    }

    /// Learns where the names of a large directory are, if that is not known yet.
    fn learn_names(&self, ino: u32, directory: &Inode) -> Result<()> {
        if directory.size / (self.block_size as u64) < names::MIN_BLOCKS
            || self.names.lock().knows(ino)
        {
            return Ok(());
        }
        let mut known = names::Directory::new(ino);
        let too_many = self.search(directory, |_, index, data| {
            Ok((!known.learn(index, data)).then_some(()))
        })?;
        if too_many.is_none() {
            let gone = self.names.lock().remember(known);
            drop(gone);
        }
        Ok(())
    }

    fn forget_names(&self, ino: u32) {
        let gone = self.names.lock().forget(ino);
        drop(gone);
    }

    fn find(&self, ino: u32, directory: &Inode, name: &str) -> Result<Option<Found>> {
        self.learn_names(ino, directory)?;
        let visit = |block, index, data: &mut Vec<u8>| {
            let mut previous = None;
            let mut next = record_at(data, 0);
            while let Some(record) = next {
                if record.ino != 0 && record.name(data) == name.as_bytes() {
                    return Ok(Some(Found {
                        ino: record.ino,
                        record,
                        previous,
                        block,
                        index,
                        data: core::mem::take(data),
                    }));
                }
                previous = Some(record);
                next = record_at(data, record.offset + record.len);
            }
            Ok(None)
        };
        let blocks = self.names.lock().blocks_with(ino, name.as_bytes());
        match blocks {
            Some(blocks) => self.search_in(directory, blocks, visit),
            None => self.search(directory, visit),
        }
    }

    pub fn lookup(&self, ino: Ino, name: &str) -> Result<Option<Ino>> {
        let directory = self.read_directory(ino)?;
        Ok(self
            .find(ino as u32, &directory, name)?
            .map(|found| found.ino.into()))
    }

    pub fn list(&self, directory: Ino) -> Result<Vec<Entry>> {
        let directory = self.read_directory(directory)?;
        let mut entries = Vec::new();
        self.search(&directory, |_, _, data| {
            for record in records(data) {
                let Ok(name) = core::str::from_utf8(record.name(data)) else {
                    continue;
                };
                if record.ino == 0 || name.is_empty() || name == "." || name == ".." {
                    continue;
                }
                let kind = match record.kind {
                    1 if self.typed_entries => Kind::File,
                    2 if self.typed_entries => Kind::Directory,
                    5 if self.typed_entries => Kind::Fifo,
                    6 if self.typed_entries => Kind::Socket,
                    7 if self.typed_entries => Kind::Symlink,
                    _ => match self.info(record.ino.into()) {
                        Ok(info) => info.kind,
                        Err(_) => continue,
                    },
                };
                entries.try_reserve(1).map_err(|_| Error::NoMemory)?;
                entries.push(Entry {
                    name: String::from(name),
                    ino: record.ino.into(),
                    kind,
                });
            }
            Ok(None::<()>)
        })?;
        Ok(entries)
    }

    fn is_empty(&self, directory: &Inode) -> Result<bool> {
        let other = self.search(directory, |_, _, data| {
            let found = records(data)
                .any(|record| record.ino != 0 && !matches!(record.name(data), b"." | b".." | b""));
            Ok(found.then_some(()))
        })?;
        Ok(other.is_none())
    }

    fn entry_kind(&self, inode: &Inode) -> u8 {
        if !self.typed_entries {
            return 0;
        }
        match inode.mode & S_IFMT {
            S_IFREG => 1,
            S_IFDIR => 2,
            S_IFIFO => 5,
            S_IFSOCK => 6,
            S_IFLNK => 7,
            _ => 0,
        }
    }

    /// Adds a name, and writes the inode of the directory.
    fn insert(
        &mut self,
        directory_ino: u32,
        directory: &mut Inode,
        name: &str,
        ino: u32,
        kind: u8,
    ) -> Result<()> {
        if name.is_empty() || name.contains('/') {
            return Err(Error::Invalid);
        }
        if name.len() > NAME_MAX {
            return Err(Error::LongName);
        }
        let needed = record_len(name.len());
        let known = self.names.lock().block_with_room(directory_ino, needed);
        let visit = |block, index, data: &mut Vec<u8>| {
            let Some(record) = records(data).find(|record| names::room_in(record) >= needed) else {
                return Ok(None);
            };
            let used = record.len - names::room_in(&record);
            if used > 0 {
                put_u16(data, record.offset + 4, used as u16);
            }
            let at = record.offset + used;
            put_record(data, at, record.len - used, ino, name, kind);
            self.write_blocks(block, data)?;
            Ok(Some((index, core::mem::take(data))))
        };
        let added = match known {
            Some(place) => self.search_in(directory, place, visit)?,
            None => self.search(directory, visit)?,
        };
        let (index, data) = match added {
            Some(added) => added,
            None => {
                let mut data = buffer(self.block_size)?;
                put_record(&mut data, 0, self.block_size, ino, name, kind);
                let end = directory.size;
                if self.write_data(directory_ino, directory, end, &data)? != data.len() {
                    return Err(Error::NoSpace);
                }
                ((end / self.block_size as u64) as u32, data)
            }
        };
        let mut names = self.names.lock();
        let gone = names.added(directory_ino, name.as_bytes(), index, &data);
        drop(names);
        drop(gone);
        directory.touch(H::now());
        self.write_inode(directory_ino, directory)
    }

    /// Removes a name that `find` found just before, and writes the directory.
    fn erase(
        &mut self,
        ino: u32,
        directory: &mut Inode,
        name: &str,
        mut found: Found,
    ) -> Result<()> {
        match found.previous {
            // The entry before it takes the space.
            Some(previous) => put_u16(
                &mut found.data,
                previous.offset + 4,
                (previous.len + found.record.len) as u16,
            ),
            None => put_u32(&mut found.data, found.record.offset, 0),
        }
        self.write_blocks(found.block, &found.data)?;
        let mut names = self.names.lock();
        names.removed(ino, name.as_bytes(), found.index, &found.data);
        drop(names);
        directory.touch(H::now());
        self.write_inode(ino, directory)
    }

    /// Lets a name that `find` found refer to another file.
    fn redirect(&mut self, mut found: Found, ino: u32, kind: u8) -> Result<()> {
        put_u32(&mut found.data, found.record.offset, ino);
        found.data[found.record.offset + 7] = kind;
        self.write_blocks(found.block, &found.data)
    }

    pub fn create(&mut self, directory: Ino, name: &str, node: &New) -> Result<Ino> {
        let directory_ino = directory as u32;
        let mut directory = self.open_directory(directory)?;
        if self.find(directory_ino, &directory, name)?.is_some() {
            return Err(Error::Exists);
        }
        let mut inode = Inode::new(node, H::now());
        if inode.is_dir() {
            if directory.links >= MAX_LINKS {
                return Err(Error::TooManyLinks);
            }
            directory.links += 1;
        }
        let ino = self.allocate_inode(directory_ino, inode.is_dir())?;
        let result = self
            .write_new(ino, &mut inode, directory_ino, node.content)
            .and_then(|()| {
                let kind = self.entry_kind(&inode);
                self.insert(directory_ino, &mut directory, name, ino, kind)
            });
        if let Err(err) = result {
            let _ = self.destroy(ino, inode);
            return Err(err);
        }
        Ok(ino.into())
    }

    /// Gives a new inode its first contents, and writes it.
    fn write_new(
        &mut self,
        ino: u32,
        inode: &mut Inode,
        directory: u32,
        content: Content,
    ) -> Result<()> {
        match content {
            Content::File | Content::Fifo | Content::Socket => {}
            Content::Directory => {
                let mut data = buffer(self.block_size)?;
                let kind = self.entry_kind(inode);
                let own = record_len(1);
                put_record(&mut data, 0, own, ino, ".", kind);
                put_record(&mut data, own, self.block_size - own, directory, "..", kind);
                self.write_data(ino, inode, 0, &data)?;
                inode.links = 2;
            }
            Content::Symlink(target) => {
                if target.is_empty() || target.len() > self.block_size {
                    return Err(Error::LongName);
                }
                if target.len() < SHORT_LINK {
                    let mut text = [0; SHORT_LINK];
                    text[..target.len()].copy_from_slice(target.as_bytes());
                    for (slot, bytes) in inode.blocks.iter_mut().zip(text.chunks_exact(4)) {
                        *slot = le_u32(bytes, 0);
                    }
                    inode.size = target.len() as u64;
                } else if self.write_data(ino, inode, 0, target.as_bytes())? != target.len() {
                    return Err(Error::NoSpace);
                }
            }
        }
        self.write_inode(ino, inode)
    }

    pub fn read_link(&self, ino: Ino) -> Result<Vec<u8>> {
        let inode = self.read_inode(ino as u32)?;
        if !inode.is_symlink() {
            return Err(Error::Invalid);
        }
        let len = inode.size as usize;
        if inode.is_short_link() && len <= SHORT_LINK {
            let mut text: Vec<u8> = inode.blocks.iter().flat_map(|b| b.to_le_bytes()).collect();
            text.truncate(len);
            return Ok(text);
        }
        if len > self.block_size {
            return Err(Error::Disk);
        }
        let mut text = buffer(len)?;
        self.read_data(&inode, 0, &mut text)?;
        Ok(text)
    }

    /// Gives a file another name.
    pub fn link(&mut self, directory: Ino, name: &str, ino: Ino) -> Result<()> {
        let directory_ino = directory as u32;
        let mut directory = self.open_directory(directory)?;
        let ino = ino as u32;
        let mut inode = self.read_inode(ino)?;
        if inode.is_dir() {
            return Err(Error::NotOwner);
        }
        if inode.links == 0 {
            return Err(Error::NotFound);
        }
        if inode.links >= MAX_LINKS {
            return Err(Error::TooManyLinks);
        }
        if self.find(directory_ino, &directory, name)?.is_some() {
            return Err(Error::Exists);
        }
        // Too many links are harmless after a crash, too few are not.
        inode.links += 1;
        inode.ctime = H::now();
        self.write_inode(ino, &inode)?;
        let kind = self.entry_kind(&inode);
        let result = self.insert(directory_ino, &mut directory, name, ino, kind);
        if result.is_err() {
            inode.links -= 1;
            self.write_inode(ino, &inode)?;
        }
        result
    }

    pub fn unlink(&mut self, directory: Ino, name: &str) -> Result<()> {
        let directory_ino = directory as u32;
        let mut directory = self.open_directory(directory)?;
        let found = self.find(directory_ino, &directory, name)?.ok_or(Error::NotFound)?;
        let ino = found.ino;
        let inode = self.read_inode(ino)?;
        if inode.is_dir() {
            return Err(Error::IsDirectory);
        }
        self.erase(directory_ino, &mut directory, name, found)?;
        self.drop_link(ino, inode)
    }

    pub fn remove_directory(&mut self, directory: Ino, name: &str) -> Result<()> {
        let directory_ino = directory as u32;
        let mut directory = self.open_directory(directory)?;
        let found = self.find(directory_ino, &directory, name)?.ok_or(Error::NotFound)?;
        let ino = found.ino;
        let inode = self.read_directory(ino.into())?;
        if !self.is_empty(&inode)? {
            return Err(Error::NotEmpty);
        }
        directory.links = directory.links.saturating_sub(1).max(2);
        self.erase(directory_ino, &mut directory, name, found)?;
        self.drop_link(ino, inode)
    }

    /// Moves a file or directory, replacing what has the new name. The caller has
    /// made sure that a directory does not move into itself.
    pub fn rename(
        &mut self,
        from_ino: Ino,
        from_name: &str,
        to_ino: Ino,
        to_name: &str,
    ) -> Result<()> {
        let from = self.open_directory(from_ino)?;
        let mut to = self.open_directory(to_ino)?;
        let source = self
            .find(from_ino as u32, &from, from_name)?
            .ok_or(Error::NotFound)?;
        let moved_ino = source.ino;
        let moved = self.read_inode(moved_ino)?;
        let kind = self.entry_kind(&moved);
        let changes_parent = moved.is_dir() && from_ino != to_ino;

        let replaced = match self.find(to_ino as u32, &to, to_name)? {
            Some(target) if target.ino == moved_ino => return Ok(()),
            Some(target) => {
                let old_ino = target.ino;
                let old = self.read_inode(old_ino)?;
                match (moved.is_dir(), old.is_dir()) {
                    (true, false) => return Err(Error::NotDirectory),
                    (false, true) => return Err(Error::IsDirectory),
                    (true, true) if !self.is_empty(&old)? => return Err(Error::NotEmpty),
                    _ => {}
                }
                // The new name exists at every moment.
                self.redirect(target, moved_ino, kind)?;
                Some((old_ino, old))
            }
            None => {
                if changes_parent && to.links >= MAX_LINKS {
                    return Err(Error::TooManyLinks);
                }
                self.insert(to_ino as u32, &mut to, to_name, moved_ino, kind)?;
                None
            }
        };

        // The same directory may have changed.
        let mut from = self.read_directory(from_ino)?;
        let source = self
            .find(from_ino as u32, &from, from_name)?
            .ok_or(Error::Disk)?;
        if changes_parent {
            from.links = from.links.saturating_sub(1).max(2);
        }
        self.erase(from_ino as u32, &mut from, from_name, source)?;
        if changes_parent {
            let parent = self
                .find(moved_ino, &moved, "..")?
                .ok_or(Error::Disk)?;
            self.redirect(parent, to_ino as u32, kind)?;
        }
        let mut to = self.read_directory(to_ino)?;
        to.links += u16::from(changes_parent);
        if replaced.as_ref().is_some_and(|(_, old)| old.is_dir()) {
            to.links = to.links.saturating_sub(1).max(2);
        }
        to.touch(H::now());
        self.write_inode(to_ino as u32, &to)?;
        let mut moved = self.read_inode(moved_ino)?;
        moved.ctime = H::now();
        self.write_inode(moved_ino, &moved)?;
        match replaced {
            Some((ino, inode)) => self.drop_link(ino, inode),
            None => Ok(()),
        }
    }

    /// Removes one link, and the file with the last one unless it is open. A
    /// directory has no other name.
    fn drop_link(&mut self, ino: u32, mut inode: Inode) -> Result<()> {
        inode.links = if inode.is_dir() {
            0
        } else {
            inode.links.saturating_sub(1)
        };
        if inode.links == 0 && !self.open.lock().contains_key(&ino) {
            return self.destroy(ino, inode);
        }
        inode.ctime = H::now();
        self.write_inode(ino, &inode)?;
        match inode.links {
            0 => self.add_nameless(ino),
            _ => Ok(()),
        }
    }

    fn destroy(&mut self, ino: u32, mut inode: Inode) -> Result<()> {
        self.deleted.push(ino.into());
        if inode.is_dir() {
            self.forget_names(ino);
        }
        self.remove_nameless(ino)?;
        let blocks = self.cut(&mut inode, 0);
        // Checking tools take an inode with links for a lost file.
        self.clear_inode(ino)?;
        self.free_inode(ino, inode.is_dir())?;
        self.free(blocks?)
    }

    // Inodes

    /// Block and offset of an inode.
    fn inode_place(&self, ino: u32) -> Result<(u32, usize)> {
        if ino == 0 || ino > self.inodes_count {
            return Err(Error::Disk);
        }
        let group = &self.groups[((ino - 1) / self.inodes_per_group) as usize];
        let offset = ((ino - 1) % self.inodes_per_group) as usize * self.inode_size;
        Ok((
            group.inode_table + (offset / self.block_size) as u32,
            offset % self.block_size,
        ))
    }

    fn read_inode(&self, ino: u32) -> Result<Inode> {
        let (block, offset) = self.inode_place(ino)?;
        let mut data = buffer(self.block_size)?;
        self.read_block(block, &mut data)?;
        let raw = &data[offset..offset + self.inode_size];
        let mode = le_u16(raw, 0);
        let mut blocks = [0; POINTERS];
        for (index, slot) in blocks.iter_mut().enumerate() {
            *slot = le_u32(raw, 40 + index * 4);
        }
        let high_size = if mode & S_IFMT == S_IFREG {
            le_u32(raw, 108)
        } else {
            0
        };
        Ok(Inode {
            mode,
            uid: u32::from(le_u16(raw, 2)) | (u32::from(le_u16(raw, 120)) << 16),
            gid: u32::from(le_u16(raw, 24)) | (u32::from(le_u16(raw, 122)) << 16),
            size: u64::from(le_u32(raw, 4)) | (u64::from(high_size) << 32),
            atime: read_time(raw, 8, ATIME_EXTRA),
            ctime: read_time(raw, 12, CTIME_EXTRA),
            mtime: read_time(raw, 16, MTIME_EXTRA),
            links: le_u16(raw, 26),
            sectors: le_u32(raw, 28),
            blocks,
        })
    }

    /// Leaves fields alone that this kernel does not use.
    fn write_inode(&mut self, ino: u32, inode: &Inode) -> Result<()> {
        if inode.is_file() && inode.size > i32::MAX as u64 && !self.large_files {
            self.large_files = true;
            self.write_superblock(false)?;
        }
        let (block, offset) = self.inode_place(ino)?;
        let mut data = buffer(self.block_size)?;
        self.read_block(block, &mut data)?;
        let raw = &mut data[offset..offset + self.inode_size];
        put_u16(raw, 0, inode.mode);
        put_u16(raw, 2, inode.uid as u16);
        put_u32(raw, 4, inode.size as u32);
        put_time(raw, 8, ATIME_EXTRA, inode.atime);
        put_time(raw, 12, CTIME_EXTRA, inode.ctime);
        put_time(raw, 16, MTIME_EXTRA, inode.mtime);
        put_u16(raw, 24, inode.gid as u16);
        put_u16(raw, 26, inode.links);
        put_u32(raw, 28, inode.sectors);
        for (index, block) in inode.blocks.iter().enumerate() {
            put_u32(raw, 40 + index * 4, *block);
        }
        if inode.is_file() {
            put_u32(raw, 108, (inode.size >> 32) as u32);
        }
        if inode.is_dir() {
            let flags = le_u32(raw, FLAGS) & !FLAG_INDEX;
            put_u32(raw, FLAGS, flags);
        }
        put_u16(raw, 120, (inode.uid >> 16) as u16);
        put_u16(raw, 122, (inode.gid >> 16) as u16);
        self.write_blocks(block, &data)
    }

    /// Forgets everything about a former file.
    fn clear_inode(&self, ino: u32) -> Result<()> {
        let (block, offset) = self.inode_place(ino)?;
        let mut data = buffer(self.block_size)?;
        self.read_block(block, &mut data)?;
        let raw = &mut data[offset..offset + self.inode_size];
        raw.fill(0);
        if raw.len() >= INODE_BYTES + usize::from(EXTRA_BYTES) {
            put_u16(raw, INODE_BYTES, EXTRA_BYTES);
        }
        self.write_blocks(block, &data)
    }

    /// Prefers the group of the directory.
    fn allocate_inode(&mut self, directory: u32, is_dir: bool) -> Result<u32> {
        let mut bitmap = buffer(self.block_size)?;
        let start = ((directory - 1) / self.inodes_per_group) as usize;
        for step in 0..self.groups.len() {
            let index = (start + step) % self.groups.len();
            if self.groups[index].free_inodes == 0 {
                continue;
            }
            let bitmap_block = self.groups[index].inode_bitmap;
            self.read_block(bitmap_block, &mut bitmap)?;
            // The first inodes are reserved, and marked as used.
            let Some(bit) = clear_bit(&bitmap, 0, self.inodes_per_group as usize) else {
                continue;
            };
            let ino = index as u32 * self.inodes_per_group + bit as u32 + 1;
            if ino > self.inodes_count {
                continue;
            }
            self.clear_inode(ino)?;
            set_bit(&mut bitmap, bit, true);
            self.write_blocks(bitmap_block, &bitmap)?;
            self.change_counts(index, |group| {
                group.free_inodes -= 1;
                group.directories += u16::from(is_dir);
            });
            return Ok(ino);
        }
        Err(Error::NoSpace)
    }

    fn free_inode(&mut self, ino: u32, is_dir: bool) -> Result<()> {
        let index = ((ino - 1) / self.inodes_per_group) as usize;
        let bit = ((ino - 1) % self.inodes_per_group) as usize;
        let bitmap_block = self.groups[index].inode_bitmap;
        let mut bitmap = buffer(self.block_size)?;
        self.read_block(bitmap_block, &mut bitmap)?;
        if !is_set(&bitmap, bit) {
            return Err(Error::Disk);
        }
        set_bit(&mut bitmap, bit, false);
        self.write_blocks(bitmap_block, &bitmap)?;
        self.change_counts(index, |group| {
            group.free_inodes += 1;
            group.directories = group.directories.saturating_sub(is_dir.into());
        });
        Ok(())
    }

    // Free space

    /// Takes up to `wanted` free blocks that follow each other, near `goal`.
    fn allocate_run(&mut self, goal: u32, wanted: usize) -> Result<Run> {
        let goal = goal - self.first_block;
        let start = (goal / self.blocks_per_group) as usize;
        let count = self.groups.len();
        let mut bitmap = buffer(self.block_size)?;
        // The group of the goal comes last again, for the part before the goal.
        for step in 0..=count {
            let index = (start + step) % count;
            if self.groups[index].free_blocks == 0 {
                continue;
            }
            let bitmap_block = self.groups[index].block_bitmap;
            self.read_block(bitmap_block, &mut bitmap)?;
            let bits = self.blocks_in_group(index);
            let from = if step == 0 {
                (goal % self.blocks_per_group) as usize
            } else {
                0
            };
            let mut held;
            let mut in_use = &bitmap;
            if let Some(journal) = &self.journal
                && journal.borrow().has_freed()
            {
                held = buffer(self.block_size)?;
                held.copy_from_slice(&bitmap);
                journal.borrow().hold_freed(index, &mut held);
                in_use = &held;
            }
            let Some(first) = clear_bit(in_use, from, bits) else {
                continue;
            };
            let end = (first..bits.min(first + wanted.max(1)))
                .find(|bit| is_set(in_use, *bit))
                .unwrap_or(bits.min(first + wanted.max(1)));
            for bit in first..end {
                set_bit(&mut bitmap, bit, true);
            }
            self.write_blocks(bitmap_block, &bitmap)?;
            let taken = end - first;
            self.change_counts(index, |group| {
                group.free_blocks = group.free_blocks.saturating_sub(taken as u16);
            });
            let group_start = self.first_block + index as u32 * self.blocks_per_group;
            return Ok(Run {
                first: group_start + first as u32,
                count: taken,
            });
        }
        Err(Error::NoSpace)
    }

    fn free(&mut self, mut blocks: Vec<u32>) -> Result<()> {
        // A damaged file must not free what belongs to the filesystem.
        blocks.retain(|block| self.holds(*block, 1));
        blocks.sort_unstable();
        let mut bitmap = buffer(self.block_size)?;
        let (first, size) = (self.first_block, self.blocks_per_group);
        for blocks in blocks.chunk_by(|a, b| (a - first) / size == (b - first) / size) {
            let index = ((blocks[0] - first) / size) as usize;
            let bitmap_block = self.groups[index].block_bitmap;
            self.read_block(bitmap_block, &mut bitmap)?;
            let mut freed = 0;
            for block in blocks {
                let bit = ((block - first) % size) as usize;
                if is_set(&bitmap, bit) {
                    set_bit(&mut bitmap, bit, false);
                    freed += 1;
                    if let Some(journal) = &self.journal {
                        journal.borrow_mut().free(*block, index, bit)?;
                    }
                }
            }
            self.write_blocks(bitmap_block, &bitmap)?;
            self.change_counts(index, |group| group.free_blocks += freed);
        }
        Ok(())
    }

    /// The last group is usually shorter than the others.
    fn blocks_in_group(&self, index: usize) -> usize {
        let first = self.first_block + index as u32 * self.blocks_per_group;
        self.blocks_per_group.min(self.blocks_count - first) as usize
    }

    fn change_counts(&mut self, index: usize, change: impl FnOnce(&mut BlockGroup)) {
        change(&mut self.groups[index]);
        let (first, last) = self.changed_groups.unwrap_or((index, index));
        self.changed_groups = Some((first.min(index), last.max(index)));
    }

    fn free_blocks(&self) -> u32 {
        self.groups.iter().map(|g| u32::from(g.free_blocks)).sum()
    }

    fn free_inodes(&self) -> u32 {
        self.groups.iter().map(|g| u32::from(g.free_inodes)).sum()
    }

    /// Writes the counts of the groups that changed.
    fn save_counts(&mut self) -> Result<()> {
        let Some((first, last)) = self.changed_groups else {
            return Ok(());
        };
        let per_block = self.block_size / DESCRIPTOR;
        let mut table = buffer(self.block_size)?;
        for index in first / per_block..=last / per_block {
            let block = self.first_block + 1 + index as u32;
            self.read_block(block, &mut table)?;
            let groups = self.groups.iter().skip(index * per_block);
            for (descriptor, group) in table.chunks_mut(DESCRIPTOR).zip(groups) {
                put_u16(descriptor, 12, group.free_blocks);
                put_u16(descriptor, 14, group.free_inodes);
                put_u16(descriptor, 16, group.directories);
            }
            self.write_blocks(block, &table)?;
        }
        self.changed_groups = None;
        Ok(())
    }

    fn write_superblock(&self, clean: bool) -> Result<()> {
        let mut data = buffer(self.block_size)?;
        self.read_any(self.first_block, &mut data)?;
        let superblock = &mut data[1024 % self.block_size..][..1024];
        put_u32(superblock, 12, self.free_blocks());
        put_u32(superblock, 16, self.free_inodes());
        put_u32(superblock, 48, (H::now() / NANOS) as u32);
        let state = le_u16(superblock, 58);
        // With a journal, there is never anything wrong that only a check would find.
        let state = if clean || self.has_journal {
            state | STATE_CLEAN
        } else {
            state & !STATE_CLEAN
        };
        put_u16(superblock, 58, state);
        if self.has_journal {
            let compat = le_u32(superblock, 92) | COMPAT_JOURNAL;
            put_u32(superblock, 92, compat);
            let incompat = le_u32(superblock, 96);
            let incompat = match clean {
                true => incompat & !INCOMPAT_RECOVER,
                false => incompat | INCOMPAT_RECOVER,
            };
            put_u32(superblock, 96, incompat);
            if le_u32(superblock, 224) == 0 {
                put_u32(superblock, 224, JOURNAL);
                // A copy of what says where it is.
                let inode = self.read_inode(JOURNAL)?;
                superblock[253] = 1;
                for (index, block) in inode.blocks.iter().enumerate() {
                    put_u32(superblock, 268 + index * 4, *block);
                }
                put_u32(superblock, 268 + 16 * 4, inode.size as u32);
            }
            put_u32(superblock, 232, self.nameless.last().copied().unwrap_or(0));
        }
        if self.large_files && le_u32(superblock, 76) >= 1 {
            let features = le_u32(superblock, 100) | RO_COMPAT_LARGE_FILE;
            put_u32(superblock, 100, features);
        }
        self.write_any(self.first_block, &data, true)
    }

    // The disk

    /// Whether blocks exist and may belong to a file.
    fn holds(&self, first: u32, count: usize) -> bool {
        first > self.first_block && u64::from(first) + count as u64 <= u64::from(self.blocks_count)
    }

    fn read_block(&self, block: u32, output: &mut [u8]) -> Result<()> {
        self.read_blocks(block, &mut output[..self.block_size])
    }

    fn read_blocks(&self, first: u32, output: &mut [u8]) -> Result<()> {
        self.check(first, output.len())?;
        self.read_any(first, output)
    }

    /// Changes what belongs to the filesystem itself. `input` must be kernel memory: a disk
    /// controller can read it.
    fn write_blocks(&self, first: u32, input: &[u8]) -> Result<()> {
        self.put_blocks(first, input, true)
    }

    /// The same, also for the contents of files.
    fn put_blocks(&self, first: u32, input: &[u8], is_metadata: bool) -> Result<()> {
        self.check(first, input.len())?;
        self.write_any(first, input, is_metadata)
    }

    fn check(&self, first: u32, len: usize) -> Result<()> {
        match len % self.block_size == 0 && self.holds(first, len / self.block_size) {
            true => Ok(()),
            false => Err(Error::Disk),
        }
    }

    fn read_any(&self, first: u32, output: &mut [u8]) -> Result<()> {
        match &self.journal {
            Some(journal) => journal.borrow().read(first, output),
            None => self.place.read(first, output),
        }
    }

    fn write_any(&self, first: u32, input: &[u8], is_metadata: bool) -> Result<()> {
        match &self.journal {
            Some(journal) => journal.borrow_mut().write(first, input, is_metadata),
            None => self.place.write(first, input),
        }
    }
}

/// How many pointers from the first on follow each other, or are all empty.
fn run_at(mut pointers: impl Iterator<Item = u32>, limit: usize) -> Run {
    let first = pointers.next().unwrap_or(0);
    let mut count = 1;
    for pointer in pointers {
        let expected = if first == 0 {
            0
        } else {
            first.wrapping_add(count as u32)
        };
        if count >= limit || pointer != expected {
            break;
        }
        count += 1;
    }
    Run { first, count }
}

impl Record {
    fn name<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        &data[self.offset + 8..self.offset + 8 + self.name_len]
    }
}

/// The entry at an offset of a directory block, unless it is damaged.
fn record_at(data: &[u8], offset: usize) -> Option<Record> {
    let header = data.get(offset..offset + 8)?;
    let record = Record {
        offset,
        len: usize::from(le_u16(header, 4)),
        ino: le_u32(header, 0),
        name_len: usize::from(header[6]),
        kind: header[7],
    };
    let fits = record.len >= record_len(record.name_len)
        && record.len % 4 == 0
        && offset + record.len <= data.len();
    fits.then_some(record)
}

fn records(data: &[u8]) -> impl Iterator<Item = Record> {
    core::iter::successors(record_at(data, 0), |record| {
        record_at(data, record.offset + record.len)
    })
}

fn record_len(name_len: usize) -> usize {
    (8 + name_len).next_multiple_of(4)
}

fn put_record(data: &mut [u8], offset: usize, len: usize, ino: u32, name: &str, kind: u8) {
    put_u32(data, offset, ino);
    put_u16(data, offset + 4, len as u16);
    data[offset + 6] = name.len() as u8;
    data[offset + 7] = kind;
    data[offset + 8..offset + 8 + name.len()].copy_from_slice(name.as_bytes());
}

/// First clear bit from `from` on, below `end`.
fn clear_bit(bitmap: &[u8], from: usize, end: usize) -> Option<usize> {
    let mut bit = from;
    while bit < end {
        if bit % 8 == 0 && bitmap[bit / 8] == 0xff {
            bit += 8;
        } else if is_set(bitmap, bit) {
            bit += 1;
        } else {
            return Some(bit);
        }
    }
    None
}

fn clear_bits(bitmap: &[u8], count: usize) -> usize {
    (0..count).filter(|bit| !is_set(bitmap, *bit)).count()
}

fn is_set(bitmap: &[u8], bit: usize) -> bool {
    bitmap[bit / 8] & (1 << (bit % 8)) != 0
}

fn set_bit(bitmap: &mut [u8], bit: usize, used: bool) {
    if used {
        bitmap[bit / 8] |= 1 << (bit % 8);
    } else {
        bitmap[bit / 8] &= !(1 << (bit % 8));
    }
}

fn le_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn le_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// Reads the seconds, and what an inode of more than 128 bytes stores besides:
/// two more bits of them, and the nanoseconds.
fn read_time(inode: &[u8], offset: usize, extra: usize) -> u64 {
    let seconds = i64::from(le_u32(inode, offset) as i32);
    let extra = if has_extra(inode, extra) {
        le_u32(inode, extra)
    } else {
        0
    };
    let seconds = seconds + (i64::from(extra & 3) << 32);
    let nanos = u64::from(extra >> 2).min(NANOS - 1);
    u64::try_from(seconds).map_or(0, |seconds| seconds * NANOS + nanos)
}

fn put_time(inode: &mut [u8], offset: usize, extra: usize, time: u64) {
    let (seconds, nanos) = (time / NANOS, time % NANOS);
    put_u32(inode, offset, seconds as u32);
    if has_extra(inode, extra) {
        let more = (seconds as i64 - i64::from(seconds as i32)) >> 32;
        put_u32(inode, extra, (nanos as u32) << 2 | more as u32 & 3);
    }
}

fn has_extra(inode: &[u8], offset: usize) -> bool {
    inode.len() > INODE_BYTES && INODE_BYTES + usize::from(le_u16(inode, INODE_BYTES)) >= offset + 4
}
