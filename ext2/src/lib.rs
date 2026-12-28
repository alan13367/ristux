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
//!
//! # Several threads
//!
//! With a journal, several threads can use a volume at the same time, also to change it, except for
//! what needs `&mut`. Each function is right by itself, but whoever changes a file or a directory
//! must be the only one who does so at that time: the caller has a lock for each of them. A
//! function changes only the files that it gets, and for names also those that they lead to.
//! Without a journal, only one thread may change something, while no others use the volume.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod bits;
mod blocks;
mod host;
mod inodes;
mod journal;
mod names;
mod recent;

use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering};

use blocks::Blocks;
use host::buffer;
pub use host::{
    Content, Disk, Entry, Error, Host, Info, Ino, Kind, Lock, New, PAGE, Page, Result, Rights,
    Stats, Times,
};
use inodes::{Inode, Inodes, POINTERS};
use journal::Journal;
pub use journal::{HAS_CHANGED, Progress, Unused, Work, waiting_blocks};
use names::{Found, Names};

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
/// Something was wrong, and nobody has looked for more since.
const STATE_DAMAGED: u16 = 2;
const ROOT: Ino = 2;
/// The inode that is reserved for the journal.
const JOURNAL: u32 = 8;
/// Volumes with fewer blocks do not get a journal.
const MIN_FOR_JOURNAL: u32 = 16 * 1024;
/// How many blocks a new journal has: a part of the volume in these bounds.
const JOURNAL_BLOCKS: (u32, u32) = (1024, 8192);
const JOURNAL_SHARE: u32 = 64;
const DIRECT: usize = 12;
const DESCRIPTOR: usize = 32;
/// Part of an inode that every filesystem has.
const INODE_BYTES: usize = 128;
/// More fields, which new inodes get if there is room.
const EXTRA_BYTES: u16 = 32;
/// The time at which it was deleted. Until then, the next inode in the list of those that
/// have no name any more.
const DELETED_AT: usize = 20;
const NANOS: u64 = 1_000_000_000;
const MAX_LINKS: u16 = 32000;
/// A larger file would overflow the count of its sectors.
const MAX_FILE: u64 = 1 << 40;
/// Largest piece that is read or written at once.
const MAX_TRANSFER: usize = 64 * 1024;
/// About how many blocks of a file are freed at once: a part of the volume in these bounds. In
/// between, others can save their changes.
const STEP_BLOCKS: (u32, u32) = (64, 16 * 1024);
const STEP_SHARE: u32 = 64;
/// A symbolic link up to this length is stored in the inode.
const SHORT_LINK: usize = POINTERS * 4;

const LOST_NAME: &str = "a directory has lost a name";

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

/// What a volume is mounted for.
#[derive(Clone, Copy, Default)]
pub struct Purpose {
    /// It gets a journal if it has none.
    pub adds_journal: bool,
    /// `mount` gives `Damaged` for one that needs a repair, and only brings the journal to its
    /// place before that.
    pub refuses_damage: bool,
}

pub struct Volume<H: Host> {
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
    large_files: AtomicBool,
    /// Whether there is a journal on the disk, also one that is not used now.
    has_journal: bool,
    /// Nothing may change any more.
    is_closed: bool,
    /// Something on the disk was wrong, now or earlier. The disk keeps this until a repair.
    is_damaged: AtomicBool,
    blocks: Blocks<H>,
    /// Files that have no name any more, but whose space is not free yet. The disk has them as a
    /// list from the last to the first, so that the next mount can delete them after a crash.
    nameless: H::Lock<Vec<Nameless>>,
    lives: H::Lock<Lives>,
    groups: Vec<Group>,
    counts: H::Lock<Counts>,
    /// Blocks that only the owner of the volume may fill.
    reserved: u32,
    names: H::Lock<Names>,
    inodes: H::Lock<Inodes>,
}

struct Nameless {
    ino: u32,
    /// The next one in the list on the disk, if that is known.
    next: Option<u32>,
}

struct Buried {
    ino: u32,
    is_dir: bool,
    /// Directories and links are read without being open, so somebody can still be doing that. Their
    /// blocks must not get other contents before the end of the transaction either.
    rest: Rest,
}

/// Which files are in use, and which have come to their end.
#[derive(Default)]
struct Lives {
    /// How often each file or directory is open. One that is deleted while open keeps its contents
    /// until it is closed.
    open: BTreeMap<u32, usize>,
    /// Those that nobody can open any more, until their numbers can be used again.
    dead: BTreeSet<u32>,
    /// Those of them whose space nobody frees yet, and the thread that has to do it.
    waiting: Vec<(u32, usize)>,
    /// Those of which nothing is left. Somebody can have looked up their numbers shortly before, so
    /// these stay in use until the transaction ends.
    buried: Vec<Buried>,
}

/// Where the parts of a group are.
#[derive(Clone, Copy)]
struct Group {
    block_bitmap: u32,
    inode_bitmap: u32,
    inode_table: u32,
}

/// What is free in a group.
#[derive(Clone, Copy)]
struct Count {
    blocks: u16,
    inodes: u16,
    directories: u16,
    /// All inodes before this one are in use.
    first_inode: u16,
}

struct Counts {
    groups: Vec<Count>,
    /// First and last group whose counts differ from the disk.
    changed: Option<(usize, usize)>,
    blocks: u64,
    inodes: u64,
}

impl Counts {
    fn change(&mut self, index: usize, change: impl FnOnce(&mut Count)) {
        let count = &mut self.groups[index];
        let old = *count;
        change(count);
        self.blocks = self.blocks + u64::from(count.blocks) - u64::from(old.blocks);
        self.inodes = self.inodes + u64::from(count.inodes) - u64::from(old.inodes);
        let (first, last) = self.changed.unwrap_or((index, index));
        self.changed = Some((first.min(index), last.max(index)));
    }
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

/// Blocks that a file does not need any more.
#[derive(Default)]
struct Rest {
    runs: Vec<Run>,
    count: u64,
}

impl Rest {
    fn add(&mut self, block: u32) -> Result<()> {
        self.count += 1;
        if let Some(last) = self.runs.last_mut()
            && last.first.checked_add(last.count as u32) == Some(block)
        {
            last.count += 1;
            return Ok(());
        }
        self.runs.try_reserve(1).map_err(|_| Error::NoMemory)?;
        self.runs.push(Run {
            first: block,
            count: 1,
        });
        Ok(())
    }
}

impl From<Run> for Rest {
    fn from(run: Run) -> Self {
        Self {
            count: run.count as u64,
            runs: Vec::from([run]),
        }
    }
}

impl<H: Host> Volume<H> {
    /// Opens the filesystem that starts at a sector of a disk and may use `sectors`. With
    /// `adds_journal`, it gets a journal if it has none.
    pub fn mount(
        disk: Arc<H::Disk>,
        start_sector: u64,
        sectors: u64,
        purpose: Purpose,
    ) -> Result<Self> {
        let is_memory = disk.spare_bytes().is_some();
        let (mut fs, mut superblock) = Self::open(disk.clone(), start_sector, sectors)?;
        let mut journal = None;
        if fs.has_journal {
            if le_u32(&superblock, 224) != JOURNAL {
                H::say(format_args!("Ext2: the journal is somewhere else."));
                return Err(Error::Invalid);
            }
            journal = Some(Journal::open(fs.blocks.place(), fs.journal_blocks()?)?);
            // What was in the journal can have changed everything.
            (fs, superblock) = Self::open(disk, start_sector, sectors)?;
        }
        if fs.is_damaged() {
            H::say(format_args!(
                "Ext2: the volume is damaged, and needs a repair."
            ));
            // The state can come from the journal, so it was not known before.
            if purpose.refuses_damage {
                return Err(Error::Damaged);
            }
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
        if !fs.has_journal && purpose.adds_journal && !is_memory && le_u32(&superblock, 76) >= 1 {
            journal = fs.add_journal()?;
        }
        if fs.has_journal {
            fs.read_nameless(le_u32(&superblock, 232))?;
        }
        fs.write_superblock(false)?;
        fs.blocks.place().flush()?;
        fs.blocks.set_journal(journal);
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
            blocks: Blocks::new(Place {
                disk,
                start_sector,
                block_size,
            }),
            block_size,
            blocks_count,
            first_block,
            inodes_count,
            blocks_per_group,
            inodes_per_group,
            inode_size,
            typed_entries: incompat & INCOMPAT_FILETYPE != 0,
            large_files: AtomicBool::new(ro_compat & RO_COMPAT_LARGE_FILE != 0),
            has_journal: compat & COMPAT_JOURNAL != 0,
            is_closed: false,
            is_damaged: AtomicBool::new(le_u16(&superblock, 58) & STATE_DAMAGED != 0),
            nameless: H::Lock::new(Vec::new()),
            lives: H::Lock::new(Lives::default()),
            groups: Vec::new(),
            counts: H::Lock::new(Counts {
                groups: Vec::new(),
                changed: None,
                blocks: 0,
                inodes: 0,
            }),
            reserved: le_u32(&superblock, 8).min(blocks_count / 2),
            names: H::Lock::new(Names::new()),
            inodes: H::Lock::new(Inodes::new()),
        };
        fs.read_groups()?;
        Ok((fs, superblock))
    }

    /// Whether something on the disk was wrong since the last repair.
    pub fn is_damaged(&self) -> bool {
        self.is_damaged.load(Ordering::Relaxed)
    }

    /// Remembers that something is wrong. The superblock says so after the next transaction.
    fn damaged(&self, what: &str) -> Error {
        if !self.is_damaged.swap(true, Ordering::Relaxed) {
            H::say(format_args!("Ext2: the volume is damaged: {what}."));
        }
        Error::Damaged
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
            blocks.try_reserve(run.count).map_err(|_| Error::NoMemory)?;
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
            if self.counts.get_mut().blocks / 4 < u64::from(count) {
                return Ok(None);
            }
            inode = Inode::new(
                &New {
                    content: Content::File,
                    owner: 0,
                    group: 0,
                    mode: 0o600,
                },
                H::now(),
            );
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
        Journal::create(self.blocks.place(), &blocks)?;
        self.has_journal = true;
        H::say(format_args!("Ext2: added a journal of {} MiB.", size >> 20));
        Journal::open(self.blocks.place(), blocks).map(Some)
    }

    /// Reads the list of files that were open, but had no name, when the computer stopped.
    fn read_nameless(&mut self, mut next: u32) -> Result<()> {
        let mut nameless = Vec::new();
        while next != 0 && !nameless.iter().any(|known: &Nameless| known.ino == next) {
            let (block, offset) = self.inode_place(next)?;
            let ino = next;
            next = self
                .blocks
                .look(block, |data| le_u32(&data[offset..], DELETED_AT))?;
            let next = Some(next);
            nameless.push(Nameless { ino, next });
        }
        nameless.reverse();
        *self.nameless.get_mut() = nameless;
        Ok(())
    }

    fn delete_nameless(&mut self) -> Result<()> {
        loop {
            let last = self.nameless.get_mut().last().map(|last| last.ino);
            let Some(ino) = last else {
                return Ok(());
            };
            self.prepare()?;
            let inode = self.read_inode(ino)?;
            if inode.mode != 0 && inode.links == 0 {
                while !self.bury(ino.into())? {}
            } else {
                // Linux also has files here that it was cutting off.
                self.nameless.get_mut().pop();
                self.set_next_nameless(ino, 0)?;
            }
        }
    }

    fn set_next_nameless(&self, ino: u32, next: u32) -> Result<()> {
        let (block, offset) = self.inode_place(ino)?;
        self.blocks.change(block, true, |data| {
            put_u32(&mut data[offset..], DELETED_AT, next);
        })
    }

    /// Writes the list of files that have no name any more.
    fn save_nameless(&mut self) -> Result<()> {
        let mut before = 0;
        for index in 0..self.nameless.get_mut().len() {
            let Nameless { ino, next } = self.nameless.get_mut()[index];
            if next != Some(before) {
                self.set_next_nameless(ino, before)?;
                self.nameless.get_mut()[index].next = Some(before);
            }
            before = ino;
        }
        Ok(())
    }

    /// With a journal, how to find out that a transaction is safe, and the number of the one
    /// with the last change.
    pub fn progress(&self) -> Option<(Arc<Progress>, u64)> {
        self.blocks.progress()
    }

    /// Whether several threads can change it at the same time.
    pub fn has_journal(&self) -> bool {
        self.blocks.has_journal()
    }

    /// Whether `finish_saving` has not been called yet.
    pub fn is_saving(&self) -> bool {
        self.blocks.is_saving()
    }

    /// Ends the running transaction. The work that it returns must be done, without having
    /// this volume, and then given to `finish_saving`.
    pub fn begin_saving(&mut self) -> Result<Option<Work<H>>> {
        if !self.blocks.can_begin() {
            return Ok(None);
        }
        self.free_buried()?;
        self.save_nameless()?;
        self.save_counts()?;
        self.write_superblock(false)?;
        Ok(self.blocks.begin())
    }

    /// The same for the work that puts everything from the journal in its place.
    pub fn begin_emptying(&mut self) -> Option<Work<H>> {
        self.blocks.empty()
    }

    /// Returns memory for the caller to drop, when nobody waits for the volume any more.
    pub fn finish_saving(&mut self, work: Work<H>, result: Result<()>) -> Option<Unused<H>> {
        self.blocks.finish(work, result)
    }

    /// Has to be called before a change, so that memory cannot run out in the middle.
    pub fn prepare(&self) -> Result<()> {
        self.blocks.prepare()
    }

    /// Whether there may be more room once the running transaction is safe.
    pub fn has_held_blocks(&self) -> bool {
        self.blocks.has_freed() || !self.lives.lock().buried.is_empty()
    }

    fn read_groups(&mut self) -> Result<()> {
        let count = (self.blocks_count - self.first_block).div_ceil(self.blocks_per_group);
        if u64::from(count) * u64::from(self.inodes_per_group) < u64::from(self.inodes_count) {
            return Err(Error::Invalid);
        }
        self.groups
            .try_reserve_exact(count as usize)
            .map_err(|_| Error::NoMemory)?;
        let mut counts = Vec::new();
        counts
            .try_reserve_exact(count as usize)
            .map_err(|_| Error::NoMemory)?;
        let per_block = self.block_size / DESCRIPTOR;
        let mut table = buffer(self.block_size)?;
        for index in 0..count as usize {
            if index % per_block == 0 {
                let block = self.first_block + 1 + (index / per_block) as u32;
                self.read_blocks(block, &mut table)?;
            }
            let bytes = &table[index % per_block * DESCRIPTOR..][..DESCRIPTOR];
            let group = Group {
                block_bitmap: le_u32(bytes, 0),
                inode_bitmap: le_u32(bytes, 4),
                inode_table: le_u32(bytes, 8),
            };
            counts.push(Count {
                blocks: le_u16(bytes, 12),
                inodes: le_u16(bytes, 14),
                directories: le_u16(bytes, 16),
                first_inode: 0,
            });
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
                H::say(format_args!(
                    "Ext2: the description of group {} is damaged.",
                    index
                ));
                return Err(Error::Invalid);
            }
            self.groups.push(group);
        }
        let all = self.counts.get_mut();
        all.blocks = counts.iter().map(|count| u64::from(count.blocks)).sum();
        all.inodes = counts.iter().map(|count| u64::from(count.inodes)).sum();
        all.groups = counts;
        Ok(())
    }

    /// Corrects the counts of free blocks and inodes after a crash.
    fn recount(&mut self) -> Result<()> {
        for index in 0..self.groups.len() {
            let Group {
                block_bitmap,
                inode_bitmap,
                ..
            } = self.groups[index];
            let bits = self.blocks_in_group(index);
            let count = |block, bits| {
                let count = |bitmap: &[u8]| bits::clear_bits(bitmap, bits);
                self.look(block, count)
            };
            let blocks = count(block_bitmap, bits)?;
            let inodes = count(inode_bitmap, self.inodes_per_group as usize)?;
            self.counts.lock().change(index, |count| {
                count.blocks = blocks as u16;
                count.inodes = inodes as u16;
            });
        }
        self.save_counts()
    }

    /// Brings the disk up to date. With `clean`, the filesystem is not used any
    /// more after this, and must not be saving. Otherwise, one with a journal is saved with
    /// `begin_saving` instead.
    pub fn sync(&mut self, clean: bool) -> Result<()> {
        if self.blocks.has_journal() {
            if !clean {
                return Ok(());
            }
            let works = [self.begin_saving()?, None];
            for mut work in works {
                work = work.or_else(|| self.begin_emptying());
                if let Some(work) = work {
                    let result = work.run();
                    drop(self.finish_saving(work, result.clone()));
                    result?;
                }
            }
            self.blocks.set_journal(None);
        }
        self.save_counts()?;
        self.write_superblock(clean)?;
        self.is_closed = clean;
        self.blocks.place().flush()
    }

    pub fn root(&self) -> Ino {
        ROOT
    }

    /// How many files wait for `next_dead`.
    pub fn dead(&self) -> usize {
        self.lives.lock().waiting.len()
    }

    /// A file that nobody can use any more since the current thread has changed something. The
    /// caller forgets it, too, and then calls `bury` until that says that it is done.
    pub fn next_dead(&self) -> Option<Ino> {
        let waiting = &mut self.lives.lock().waiting;
        let place = waiting
            .iter()
            .position(|(_, thread)| *thread == H::thread())?;
        Some(waiting.swap_remove(place).0.into())
    }

    pub fn is_in_use(&self) -> bool {
        !self.lives.lock().open.is_empty()
    }

    /// Free blocks that can also be filled. What a system in memory changes needs more memory.
    fn usable_blocks(&self) -> u64 {
        let buried = |lives: &Lives| lives.buried.iter().map(|one| one.rest.count).sum::<u64>();
        let free = buried(&self.lives.lock()) + self.counts.lock().blocks;
        let spare = self.blocks.place().disk.spare_bytes();
        spare.map_or(free, |spare| free.min(spare / self.block_size as u64))
    }

    pub fn stats(&self) -> Stats {
        let blocks_free = self.usable_blocks();
        Stats {
            magic: u64::from(MAGIC),
            block_size: self.block_size as u64,
            blocks: u64::from(self.blocks_count),
            blocks_free,
            blocks_available: blocks_free.saturating_sub(self.reserved.into()),
            files: u64::from(self.inodes_count),
            files_free: self.counts.lock().inodes + self.lives.lock().buried.len() as u64,
        }
    }

    /// Keeps a file until `release`, even if its last name is removed. That can have happened since
    /// the caller found it, and then this returns false.
    #[must_use]
    pub fn retain(&self, ino: Ino) -> bool {
        let ino = ino as u32;
        let mut lives = self.lives.lock();
        if lives.dead.contains(&ino) {
            return false;
        }
        *lives.open.entry(ino).or_insert(0) += 1;
        true
    }

    pub fn release(&self, ino: Ino) -> Result<()> {
        let ino = ino as u32;
        let is_last = {
            let open = &mut self.lives.lock().open;
            let Some(count) = open.get_mut(&ino) else {
                return Ok(());
            };
            *count -= 1;
            let is_last = *count == 0;
            if is_last {
                open.remove(&ino);
            }
            is_last
        };
        if is_last && self.read_inode(ino)?.links == 0 {
            self.note_death(ino);
        }
        Ok(())
    }

    /// The last name of a file is gone. If nobody has it open, that is its end.
    fn note_death(&self, ino: u32) {
        let mut lives = self.lives.lock();
        if !lives.open.contains_key(&ino) && lives.dead.insert(ino) {
            lives.waiting.push((ino, H::thread()));
            H::note_dead();
        }
    }

    pub fn info(&self, ino: Ino) -> Result<Info> {
        self.with_inode(ino as u32, |inode| {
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
        })
    }

    /// The part of `info` that decides who may go on from here.
    pub fn rights(&self, ino: Ino) -> Result<Rights> {
        self.with_inode(ino as u32, |inode| {
            Ok(Rights {
                kind: inode.kind()?,
                owner: inode.uid,
                group: inode.gid,
                mode: inode.mode & 0o7777,
            })
        })
    }

    pub fn set_mode(&self, ino: Ino, mode: u16) -> Result<()> {
        let mut inode = self.read_inode(ino as u32)?;
        inode.mode = (inode.mode & S_IFMT) | (mode & 0o7777);
        inode.ctime = H::now();
        self.write_inode(ino as u32, &inode)
    }

    pub fn set_owner(&self, ino: Ino, owner: u32, group: u32) -> Result<()> {
        let mut inode = self.read_inode(ino as u32)?;
        inode.uid = owner;
        inode.gid = group;
        inode.ctime = H::now();
        self.write_inode(ino as u32, &inode)
    }

    pub fn set_times(&self, ino: Ino, times: Times) -> Result<()> {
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
                self.read_blocks(run.first, &mut part_block)?;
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
    pub fn write(&self, ino: Ino, offset: u64, input: &[u8]) -> Result<usize> {
        self.write_and(ino, offset, input, |_| {})
    }

    /// The same, and calls `then` with how much was written, before others can see a new size.
    pub fn write_and(
        &self,
        ino: Ino,
        offset: u64,
        input: &[u8],
        then: impl FnOnce(usize),
    ) -> Result<usize> {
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
        if let Ok(count) = result {
            then(count);
        }
        // Blocks can have been added even if it failed.
        inode.touch(H::now());
        self.write_inode(ino, &inode)?;
        result
    }

    /// Changes the inode in memory only.
    fn write_data(&self, ino: u32, inode: &mut Inode, offset: u64, input: &[u8]) -> Result<usize> {
        self.clear_end(inode, offset)?;
        let mut done = 0;
        while done < input.len() {
            let at = offset + done as u64;
            match self.write_part(ino, inode, at, &input[done..]) {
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

    /// Writes a part of one block, or as many whole ones as follow each other on the disk.
    fn write_part(&self, ino: u32, inode: &mut Inode, offset: u64, input: &[u8]) -> Result<usize> {
        let size = self.block_size;
        let index = offset / size as u64;
        let skip = (offset % size as u64) as usize;
        let is_part = skip > 0 || input.len() < size;
        let wanted = match is_part {
            true => 1,
            false => input.len().min(MAX_TRANSFER) / size,
        };
        let mut run = self.find_run(inode, index, wanted)?;
        let is_new = run.first == 0;
        if is_new {
            let goal = self.goal(ino, inode, index)?;
            run = self.allocate_run(goal, run.count)?;
        }
        let count = match is_part {
            true => input.len().min(size - skip),
            false => run.count * size,
        };
        let input = &input[..count];
        let is_metadata = !inode.is_file();
        let write = || {
            if is_part && !is_new {
                let change = |data: &mut [u8]| data[skip..skip + count].copy_from_slice(input);
                return self.change_any(run.first, is_metadata, change);
            }
            // Without a journal, a disk controller reads this, and what the caller has can be
            // anywhere.
            if is_part || !self.blocks.has_journal() {
                let mut data = buffer(run.count * size)?;
                data[skip..skip + count].copy_from_slice(input);
                return self.write_blocks(run.first, &data, is_metadata);
            }
            self.write_blocks(run.first, input, is_metadata)
        };
        let result = write().and_then(|()| match is_new {
            true => self.link_run(inode, index, run),
            false => Ok(()),
        });
        if let Err(err) = result {
            if is_new {
                let _ = self.free(run.into());
            }
            return Err(err);
        }
        Ok(count)
    }

    /// Cuts a file off, or makes it longer without using space.
    pub fn set_size(&self, ino: Ino, size: u64) -> Result<()> {
        let ino = ino as u32;
        let mut inode = self.read_inode(ino)?;
        if !inode.is_file() {
            return Err(Error::Invalid);
        }
        if size > MAX_FILE {
            return Err(Error::TooLarge);
        }
        let mut rest = Rest::default();
        if size < inode.size {
            // The end of the last block must read as zeros if the file grows.
            let skip = (size % self.block_size as u64) as usize;
            if skip != 0 {
                let run = self.find_run(&inode, size / self.block_size as u64, 1)?;
                if run.first != 0 {
                    // With a journal, this happens together with the new size.
                    self.change(run.first, |data| data[skip..].fill(0))?;
                }
            }
            if size > 0 || !self.give_away(ino, &mut inode)? {
                rest = self.cut(&mut inode, size.div_ceil(self.block_size as u64))?;
            }
        } else {
            self.clear_end(&inode, size)?;
        }
        inode.size = size;
        inode.touch(H::now());
        self.write_inode(ino, &inode)?;
        self.free(rest)
    }

    /// Lets a file without a name have all blocks of a large one, so that they are freed step by
    /// step. Returns false if that is not possible or not worth it.
    fn give_away(&self, ino: u32, inode: &mut Inode) -> Result<bool> {
        if !self.blocks.has_journal() || self.used_blocks(inode) <= self.step() {
            return Ok(false);
        }
        let other = match self.allocate_inode(ino, false) {
            Err(Error::NoSpace) => return Ok(false),
            result => result?,
        };
        let mut dead = inode.clone();
        dead.links = 0;
        self.write_new_inode(other, &dead)?;
        self.add_nameless(other);
        self.note_death(other);
        inode.blocks = [0; POINTERS];
        inode.sectors = 0;
        Ok(true)
    }

    /// How much of a file is freed at once.
    fn step(&self) -> u64 {
        let (least, most) = STEP_BLOCKS;
        (self.blocks_count / STEP_SHARE).clamp(least, most).into()
    }

    fn used_blocks(&self, inode: &Inode) -> u64 {
        u64::from(inode.sectors / self.sectors_per_block())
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
        self.read_blocks(run.first, &mut data)?;
        if data[skip..].iter().all(|byte| *byte == 0) {
            return Ok(());
        }
        self.change_any(run.first, false, |data| data[skip..].fill(0))
    }

    /// Gives blocks to the gaps in a part of a file. Returns where it stopped.
    pub fn allocate(&self, ino: Ino, start: u64, end: u64) -> Result<u64> {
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
        if missing > self.counts.lock().blocks + self.used_blocks(&inode) {
            return Err(Error::NoSpace);
        }
        let limit = (MAX_TRANSFER / self.block_size).min(missing as usize);
        let mut run = self.find_run(&inode, index, limit)?;
        if run.first == 0 {
            let goal = self.goal(ino, &inode, index)?;
            run = self.allocate_run(goal, run.count)?;
            let empty = buffer(run.count * self.block_size)?;
            let result = self
                .write_blocks(run.first, &empty, false)
                .and_then(|()| self.link_run(&mut inode, index, run));
            if let Err(err) = result {
                let _ = self.free(run.into());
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
    pub fn punch(&self, ino: Ino, start: u64, end: u64) -> Result<u64> {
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
                let part = skip..skip + (stop - start) as usize;
                self.change_any(run.first, false, |data| data[part].fill(0))?;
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
            self.free(run.into())?;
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
        for offset in &position.offsets[..position.depth - 1] {
            if block != 0 {
                block = self.look(block, |table| le_u32(table, offset * 4))?;
            }
        }
        if block == 0 {
            return Ok(Run {
                first: 0,
                count: (self.pointers_per_block() as usize - leaf).min(limit),
            });
        }
        self.look(block, |table| {
            let pointers = table[leaf * 4..].chunks_exact(4);
            run_at(pointers.map(|bytes| le_u32(bytes, 0)), limit)
        })
    }

    /// Fills a gap that `find_run` found.
    fn link_run(&self, inode: &mut Inode, index: u64, run: Run) -> Result<()> {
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
        for offset in &position.offsets[..position.depth - 1] {
            let mut next = self.look(block, |table| le_u32(table, offset * 4))?;
            if next == 0 {
                next = self.allocate_pointers(run.first)?;
                self.change(block, |table| put_u32(table, offset * 4, next))?;
                inode.sectors += sectors;
            }
            block = next;
        }
        let leaf = position.offsets[position.depth - 1];
        self.change(block, |table| {
            for (entry, pointer) in table[leaf * 4..].chunks_exact_mut(4).zip(blocks) {
                put_u32(entry, 0, pointer);
            }
        })?;
        inode.sectors += run.count as u32 * sectors;
        Ok(())
    }

    /// Makes a gap of blocks that `find_run` found. The caller frees them.
    fn unlink_run(&self, inode: &mut Inode, index: u64, count: usize) -> Result<()> {
        let position = self.position(index)?;
        if position.depth == 0 {
            inode.blocks[position.slot..position.slot + count].fill(0);
        } else {
            let mut block = inode.blocks[position.slot];
            for offset in &position.offsets[..position.depth - 1] {
                block = self.look(block, |table| le_u32(table, offset * 4))?;
            }
            let leaf = position.offsets[position.depth - 1];
            self.change(block, |table| table[leaf * 4..(leaf + count) * 4].fill(0))?;
        }
        let sectors = count as u32 * self.sectors_per_block();
        inode.sectors = inode.sectors.saturating_sub(sectors);
        Ok(())
    }

    fn allocate_pointers(&self, goal: u32) -> Result<u32> {
        let run = self.allocate_run(goal, 1)?;
        let empty = buffer(self.block_size);
        let result = empty.and_then(|empty| self.write_blocks(run.first, &empty, true));
        if let Err(err) = result {
            let _ = self.free(run.into());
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
    fn cut(&self, inode: &mut Inode, keep: u64) -> Result<Rest> {
        let mut rest = Rest::default();
        if inode.is_short_link() || !(inode.is_dir() || inode.is_file() || inode.is_symlink()) {
            return Ok(rest);
        }
        for slot in keep.min(DIRECT as u64) as usize..DIRECT {
            if inode.blocks[slot] != 0 {
                rest.add(core::mem::take(&mut inode.blocks[slot]))?;
            }
        }
        let mut start = DIRECT as u64;
        let mut span = self.pointers_per_block();
        for depth in 1..=3 {
            let slot = DIRECT - 1 + depth;
            let keep = keep.saturating_sub(start);
            if inode.blocks[slot] != 0
                && self.cut_tree(inode.blocks[slot], depth, keep, &mut rest)?
            {
                inode.blocks[slot] = 0;
            }
            start += span;
            span *= self.pointers_per_block();
        }
        let removed = rest.count as u32 * self.sectors_per_block();
        inode.sectors = inode.sectors.saturating_sub(removed);
        Ok(rest)
    }

    /// Returns whether nothing is left, so that the pointer block goes too.
    fn cut_tree(&self, block: u32, depth: usize, keep: u64, rest: &mut Rest) -> Result<bool> {
        let per_block = self.pointers_per_block();
        let span = per_block.pow(depth as u32 - 1);
        if keep >= span * per_block {
            return Ok(false);
        }
        if !self.holds(block, 1) {
            return Err(self.damaged("a file has blocks that do not exist"));
        }
        let table = self.blocks.pointers(block)?;
        let first = (keep / span) as usize;
        // The first one can keep a part of what it has.
        let mut gone = first;
        for (index, child) in table.iter().enumerate().skip(first) {
            if *child == 0 {
                continue;
            }
            if depth == 1 {
                rest.add(*child)?;
            } else if !self.cut_tree(
                *child,
                depth - 1,
                keep.saturating_sub(index as u64 * span),
                rest,
            )? {
                gone = index + 1;
            }
        }
        if keep == 0 {
            rest.add(block)?;
        } else if table[gone..].iter().any(|child| *child != 0) {
            self.change(block, |table| table[gone * 4..].fill(0))?;
        }
        Ok(keep == 0)
    }

    // Directories

    fn read_directory(&self, ino: Ino) -> Result<Inode> {
        let inode = self.read_inode(ino as u32)?;
        match inode.kind()? {
            Kind::Directory => Ok(inode),
            _ => Err(Error::NotDirectory),
        }
    }

    /// For changes: nothing may be added to a directory that was deleted.
    fn open_directory(&self, ino: Ino) -> Result<Inode> {
        let inode = self.read_directory(ino)?;
        if inode.links == 0 {
            return Err(Error::NotFound);
        }
        Ok(inode)
    }

    /// Calls `visit` with each block of a directory until it returns something, and with which one
    /// of the directory it is.
    fn search<T>(
        &self,
        directory: &Inode,
        mut visit: impl FnMut(u32, &[u8]) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let mut data = buffer(self.block_size)?;
        for index in 0..(directory.size / self.block_size as u64) as u32 {
            let run = self.find_run(directory, index.into(), 1)?;
            if run.first == 0 {
                self.damaged("a directory has a gap");
                continue;
            }
            self.look(run.first, |block| data.copy_from_slice(block))?;
            let end = records(&data).last().map(|last| last.offset + last.len);
            if end != Some(data.len()) {
                self.damaged("a directory has names that cannot be read");
            }
            if let Some(result) = visit(index, &data)? {
                return Ok(Some(result));
            }
        }
        Ok(None)
    }

    /// Finds a name, and remembers all others of the directory on the way.
    fn find(&self, ino: u32, directory: &Inode, name: &str) -> Result<Option<Found>> {
        if let Some(found) = self.names.lock().find(ino, name.as_bytes()) {
            return Ok(found);
        }
        let reader = self.names.lock().begin(ino);
        let mut known = Some(names::Directory::default());
        let mut found = None;
        let result = self.search(directory, |index, data| {
            if known
                .as_mut()
                .is_some_and(|known| !known.learn(index, data))
            {
                known = None;
            }
            let has_name =
                |record: &Record| record.ino != 0 && record.name(data) == name.as_bytes();
            if found.is_none()
                && let Some(Record { ino, .. }) = records(data).find(has_name)
            {
                found = Some(Found { ino, index });
            }
            Ok((known.is_none() && found.is_some()).then_some(()))
        });
        let known = known.filter(|_| result.is_ok());
        let gone = self.names.lock().finish(reader, known);
        drop(gone);
        result?;
        Ok(found)
    }

    pub fn lookup(&self, ino: Ino, name: &str) -> Result<Option<Ino>> {
        // Only directories have names.
        let known = self.names.lock().find(ino as u32, name.as_bytes());
        let found = match known {
            Some(found) => found,
            None => self.find(ino as u32, &self.read_directory(ino)?, name)?,
        };
        Ok(found.map(|found| found.ino.into()))
    }

    pub fn list(&self, directory: Ino) -> Result<Vec<Entry>> {
        let directory = self.read_directory(directory)?;
        let mut entries = Vec::new();
        self.search(&directory, |_, data| {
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

    fn is_empty(&self, ino: u32, directory: &Inode) -> Result<bool> {
        if let Some(is_empty) = self.names.lock().is_empty(ino) {
            return Ok(is_empty);
        }
        let other = self.search(directory, |_, data| {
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

    /// Changes a block of a directory. `change` returns nothing if that is not possible, and the
    /// result also has how much room the block has after it.
    fn change_directory<T>(
        &self,
        directory: &Inode,
        index: u32,
        change: impl FnOnce(&mut [u8]) -> Option<T>,
    ) -> Result<Option<(T, usize)>> {
        let run = self.find_run(directory, index.into(), 1)?;
        self.change(run.first, |data| {
            change(data).map(|result| (result, names::largest_room(data)))
        })
    }

    /// Adds a name, and writes the inode of the directory.
    fn insert(
        &self,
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
        let index = match known {
            Some(index) => index,
            None => self.search(directory, |index, data| {
                Ok((names::largest_room(data) >= needed).then_some(index))
            })?,
        };
        let added = match index {
            Some(index) => {
                let add = |data: &mut [u8]| add_record(data, needed, ino, name, kind);
                let added = self.change_directory(directory, index, add)?;
                added.map(|((), room)| (index, room))
            }
            None => None,
        };
        let (index, room) = match added {
            Some(added) => added,
            None => {
                let mut data = buffer(self.block_size)?;
                put_record(&mut data, 0, self.block_size, ino, name, kind);
                let end = directory.size;
                if self.write_data(directory_ino, directory, end, &data)? != data.len() {
                    return Err(Error::NoSpace);
                }
                let index = (end / self.block_size as u64) as u32;
                (index, names::largest_room(&data))
            }
        };
        let found = Found { ino, index };
        let mut names = self.names.lock();
        let gone = names.put(directory_ino, name.as_bytes(), found, room);
        drop(names);
        drop(gone);
        directory.touch(H::now());
        self.write_inode(directory_ino, directory)
    }

    /// Removes a name that `find` found just before, and writes the directory.
    fn erase(&self, ino: u32, directory: &mut Inode, name: &str, found: Found) -> Result<()> {
        let erase = |data: &mut [u8]| {
            let (record, previous) = record_with(data, name)?;
            match previous {
                // The entry before it takes the space.
                Some(previous) => {
                    let len = (previous.len + record.len) as u16;
                    put_u16(data, previous.offset + 4, len);
                }
                None => put_u32(data, record.offset, 0),
            }
            Some(())
        };
        let erased = self.change_directory(directory, found.index, erase)?;
        let ((), room) = erased.ok_or_else(|| self.damaged(LOST_NAME))?;
        let mut names = self.names.lock();
        names.remove(ino, name.as_bytes(), found.index, room);
        drop(names);
        directory.touch(H::now());
        self.write_inode(ino, directory)
    }

    /// Lets a name that `find` found refer to another file.
    fn redirect(
        &self,
        directory_ino: u32,
        directory: &Inode,
        name: &str,
        found: Found,
        ino: u32,
        kind: u8,
    ) -> Result<()> {
        let redirect = |data: &mut [u8]| {
            let (record, _) = record_with(data, name)?;
            put_u32(data, record.offset, ino);
            data[record.offset + 7] = kind;
            Some(())
        };
        let redirected = self.change_directory(directory, found.index, redirect)?;
        let ((), room) = redirected.ok_or_else(|| self.damaged(LOST_NAME))?;
        let found = Found { ino, ..found };
        let mut names = self.names.lock();
        let gone = names.put(directory_ino, name.as_bytes(), found, room);
        drop(names);
        drop(gone);
        Ok(())
    }

    pub fn create(&self, directory: Ino, name: &str, node: &New) -> Result<Ino> {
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
            // What it has got until now is freed like that of others.
            inode.links = 0;
            let _ = self.write_new_inode(ino, &inode);
            self.add_nameless(ino);
            self.note_death(ino);
            return Err(err);
        }
        Ok(ino.into())
    }

    /// Gives a new inode its first contents, and writes it.
    fn write_new(
        &self,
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
                let mut known = names::Directory::default();
                known.learn(0, &data);
                let gone = self.names.lock().remember(ino, known);
                drop(gone);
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
        self.write_new_inode(ino, inode)
    }

    pub fn read_link(&self, ino: Ino) -> Result<Vec<u8>> {
        let inode = self.read_inode(ino as u32)?;
        if inode.kind()? != Kind::Symlink {
            return Err(Error::Invalid);
        }
        let len = inode.size as usize;
        if inode.is_short_link() && len <= SHORT_LINK {
            let mut text: Vec<u8> = inode.blocks.iter().flat_map(|b| b.to_le_bytes()).collect();
            text.truncate(len);
            return Ok(text);
        }
        if len > self.block_size {
            return Err(self.damaged("a symbolic link is too long"));
        }
        let mut text = buffer(len)?;
        self.read_data(&inode, 0, &mut text)?;
        Ok(text)
    }

    /// Gives a file another name.
    pub fn link(&self, directory: Ino, name: &str, ino: Ino) -> Result<()> {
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

    pub fn unlink(&self, directory: Ino, name: &str) -> Result<()> {
        let directory_ino = directory as u32;
        let mut directory = self.open_directory(directory)?;
        let found = self
            .find(directory_ino, &directory, name)?
            .ok_or(Error::NotFound)?;
        let inode = self.read_inode(found.ino)?;
        if inode.is_dir() {
            return Err(Error::IsDirectory);
        }
        self.erase(directory_ino, &mut directory, name, found)?;
        self.drop_link(found.ino, inode)
    }

    pub fn remove_directory(&self, directory: Ino, name: &str) -> Result<()> {
        let directory_ino = directory as u32;
        let mut directory = self.open_directory(directory)?;
        let found = self
            .find(directory_ino, &directory, name)?
            .ok_or(Error::NotFound)?;
        let inode = self.read_directory(found.ino.into())?;
        if !self.is_empty(found.ino, &inode)? {
            return Err(Error::NotEmpty);
        }
        directory.links = directory.links.saturating_sub(1).max(2);
        self.erase(directory_ino, &mut directory, name, found)?;
        self.drop_link(found.ino, inode)
    }

    /// Moves a file or directory, replacing what has the new name. The caller has
    /// made sure that a directory does not move into itself.
    pub fn rename(&self, from_ino: Ino, from_name: &str, to_ino: Ino, to_name: &str) -> Result<()> {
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
                    (true, true) if !self.is_empty(old_ino, &old)? => return Err(Error::NotEmpty),
                    _ => {}
                }
                // The new name exists at every moment.
                self.redirect(to_ino as u32, &to, to_name, target, moved_ino, kind)?;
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
            .ok_or_else(|| self.damaged(LOST_NAME))?;
        if changes_parent {
            from.links = from.links.saturating_sub(1).max(2);
        }
        self.erase(from_ino as u32, &mut from, from_name, source)?;
        if changes_parent {
            let parent = self
                .find(moved_ino, &moved, "..")?
                .ok_or_else(|| self.damaged("a directory does not know the one above"))?;
            self.redirect(moved_ino, &moved, "..", parent, to_ino as u32, kind)?;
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

    /// Removes one link, and lets the file die with the last one unless it is open. A directory has
    /// no other name.
    fn drop_link(&self, ino: u32, mut inode: Inode) -> Result<()> {
        inode.links = if inode.is_dir() {
            0
        } else {
            inode.links.saturating_sub(1)
        };
        inode.ctime = H::now();
        self.write_inode(ino, &inode)?;
        if inode.links == 0 {
            self.add_nameless(ino);
            self.note_death(ino);
        }
        Ok(())
    }

    fn add_nameless(&self, ino: u32) {
        if self.has_journal {
            self.nameless.lock().push(Nameless { ino, next: None });
        }
    }

    /// Frees some of the space of a file that `next_dead` returned. Returns whether that was the
    /// rest, and nothing of the file is left. After a clean `sync`, the next mount does this.
    pub fn bury(&self, ino: Ino) -> Result<bool> {
        if self.is_closed {
            return Ok(true);
        }
        let ino = ino as u32;
        let mut inode = self.read_inode(ino)?;
        if inode.is_dir() {
            let gone = self.names.lock().forget(ino);
            drop(gone);
        }
        let all = inode.size.div_ceil(self.block_size as u64);
        let keep = match inode.is_file() && self.used_blocks(&inode) > self.step() {
            true => all.saturating_sub(self.step()),
            false => 0,
        };
        if keep > 0 {
            let rest = self.cut(&mut inode, keep)?;
            inode.size = keep * self.block_size as u64;
            self.write_inode(ino, &inode)?;
            self.free(rest)?;
            return Ok(false);
        }
        let (is_dir, is_file) = (inode.is_dir(), inode.is_file());
        let (mut rest, result) = match self.cut(&mut inode, 0) {
            Ok(rest) => (rest, Ok(())),
            Err(err) => (Rest::default(), Err(err)),
        };
        self.nameless.lock().retain(|nameless| nameless.ino != ino);
        // Checking tools take an inode with links for a lost file.
        self.clear_inode(ino)?;
        if is_file {
            self.free(core::mem::take(&mut rest))?;
        } else {
            H::count_space(-((rest.count * self.block_size as u64) as i64));
        }
        let buried = Buried { ino, is_dir, rest };
        self.lives.lock().buried.push(buried);
        if !self.blocks.has_journal() {
            self.free_buried()?;
        }
        result.map(|()| true)
    }

    /// Lets others have the numbers of files that are gone. Nobody may be looking for a file now.
    fn free_buried(&self) -> Result<()> {
        let buried = core::mem::take(&mut self.lives.lock().buried);
        for Buried { ino, is_dir, rest } in buried {
            let result = self
                .give_back(rest)
                .and_then(|_| self.free_inode(ino, is_dir));
            match result {
                // This is noted, and must not keep others from being saved.
                Ok(()) | Err(Error::Damaged) => {}
                Err(err) => return Err(err),
            }
            self.lives.lock().dead.remove(&ino);
        }
        Ok(())
    }

    // Inodes

    /// Block and offset of an inode.
    fn inode_place(&self, ino: u32) -> Result<(u32, usize)> {
        if ino == 0 || ino > self.inodes_count {
            return Err(self.damaged("a name leads to a file that cannot exist"));
        }
        let group = &self.groups[((ino - 1) / self.inodes_per_group) as usize];
        let offset = ((ino - 1) % self.inodes_per_group) as usize * self.inode_size;
        Ok((
            group.inode_table + (offset / self.block_size) as u32,
            offset % self.block_size,
        ))
    }

    /// The same as `read_inode` for one look, without a copy in most cases.
    fn with_inode<T>(&self, ino: u32, look: impl Fn(&Inode) -> Result<T>) -> Result<T> {
        if let Some(inode) = self.inodes.lock().get(ino) {
            return look(inode);
        }
        look(&self.read_inode(ino)?)
    }

    fn read_inode(&self, ino: u32) -> Result<Inode> {
        if let Some(inode) = self.inodes.lock().get(ino) {
            return Ok(inode.clone());
        }
        let (block, offset) = self.inode_place(ino)?;
        self.look(block, |data| {
            let inode = Inode::read(&data[offset..offset + self.inode_size]);
            // Nobody can change the block now.
            self.inodes.lock().put(ino, &inode);
            inode
        })
    }

    fn write_inode(&self, ino: u32, inode: &Inode) -> Result<()> {
        if inode.is_file()
            && inode.size > i32::MAX as u64
            && !self.large_files.swap(true, Ordering::Relaxed)
        {
            self.write_superblock(false)?;
        }
        self.change_inode(ino, |raw| {
            inode.write(raw);
            self.inodes.lock().put(ino, inode);
        })
    }

    /// The same for one that had nothing until now.
    fn write_new_inode(&self, ino: u32, inode: &Inode) -> Result<()> {
        self.clear_inode(ino)?;
        self.write_inode(ino, inode)
    }

    /// Forgets everything about a former file.
    fn clear_inode(&self, ino: u32) -> Result<()> {
        self.change_inode(ino, |raw| {
            raw.fill(0);
            if raw.len() >= INODE_BYTES + usize::from(EXTRA_BYTES) {
                put_u16(raw, INODE_BYTES, EXTRA_BYTES);
            }
            self.inodes.lock().forget(ino);
        })
    }

    fn change_inode(&self, ino: u32, change: impl FnOnce(&mut [u8])) -> Result<()> {
        let (block, offset) = self.inode_place(ino)?;
        self.change(block, |data| {
            change(&mut data[offset..offset + self.inode_size])
        })
    }

    /// Prefers the group of the directory.
    fn allocate_inode(&self, directory: u32, is_dir: bool) -> Result<u32> {
        let start = ((directory - 1) / self.inodes_per_group) as usize;
        for step in 0..self.groups.len() {
            let index = (start + step) % self.groups.len();
            let Count {
                inodes,
                first_inode,
                ..
            } = self.counts.lock().groups[index];
            if inodes == 0 {
                continue;
            }
            let before = index as u32 * self.inodes_per_group;
            let bits = self.inodes_per_group.min(self.inodes_count - before) as usize;
            // The first inodes are reserved, and marked as used.
            let taken = self.change(self.groups[index].inode_bitmap, |bitmap| {
                let range = first_inode.into()..bits;
                let (bit, _) = bits::clear_run([&*bitmap, &[], &[]], range, 1)?;
                bits::set(bitmap, bit, 1, true);
                Some(bit)
            })?;
            let Some(bit) = taken else {
                continue;
            };
            self.counts.lock().change(index, |count| {
                count.inodes = count.inodes.saturating_sub(1);
                count.directories += u16::from(is_dir);
                count.first_inode = count.first_inode.max(bit as u16 + 1);
            });
            return Ok(before + bit as u32 + 1);
        }
        Err(Error::NoSpace)
    }

    fn free_inode(&self, ino: u32, is_dir: bool) -> Result<()> {
        let index = ((ino - 1) / self.inodes_per_group) as usize;
        let bit = ((ino - 1) % self.inodes_per_group) as usize;
        let was_used = self.change(self.groups[index].inode_bitmap, |bitmap| {
            let was_used = bits::is_set(bitmap, bit);
            bits::set(bitmap, bit, 1, false);
            was_used
        })?;
        if !was_used {
            return Err(self.damaged("a file in use was marked as free"));
        }
        self.counts.lock().change(index, |count| {
            count.inodes += 1;
            count.directories = count.directories.saturating_sub(is_dir.into());
            count.first_inode = count.first_inode.min(bit as u16);
        });
        Ok(())
    }

    // Free space

    /// Takes up to `wanted` free blocks that follow each other, near `goal`.
    fn allocate_run(&self, goal: u32, wanted: usize) -> Result<Run> {
        let free = self.counts.lock().blocks;
        if free <= self.reserved.into() && !H::may_use_reserve() {
            return Err(Error::NoSpace);
        }
        let goal = goal - self.first_block;
        let start = (goal / self.blocks_per_group) as usize;
        let count = self.groups.len();
        // The group of the goal comes last again, for the part before the goal.
        for step in 0..=count {
            let index = (start + step) % count;
            if self.counts.lock().groups[index].blocks == 0 {
                continue;
            }
            let from = if step == 0 {
                (goal % self.blocks_per_group) as usize
            } else {
                0
            };
            let bitmap = self.groups[index].block_bitmap;
            let range = from..self.blocks_in_group(index);
            self.check(bitmap, self.block_size)?;
            let taken = self.blocks.take_free(bitmap, index, range, wanted)?;
            let Some((first, taken)) = taken else {
                continue;
            };
            self.counts.lock().change(index, |count| {
                count.blocks = count.blocks.saturating_sub(taken as u16);
            });
            H::count_space((taken * self.block_size) as i64);
            return Ok(Run {
                first: self.group_start(index) + first as u32,
                count: taken,
            });
        }
        Err(Error::NoSpace)
    }

    fn free(&self, rest: Rest) -> Result<()> {
        let freed = self.give_back(rest)?;
        H::count_space(-((freed * self.block_size as u64) as i64));
        Ok(())
    }

    /// Returns how many of the blocks were in use.
    fn give_back(&self, rest: Rest) -> Result<u64> {
        let mut all = 0;
        for run in rest.runs {
            // A damaged file must not free what belongs to the filesystem.
            if !self.holds(run.first, run.count) {
                self.damaged("a file has blocks that do not exist");
            }
            let mut first = u64::from(run.first.max(self.first_block + 1));
            let end = (u64::from(run.first) + run.count as u64).min(self.blocks_count.into());
            while first < end {
                let index = ((first as u32 - self.first_block) / self.blocks_per_group) as usize;
                let start = self.group_start(index);
                let group_end = u64::from(start) + self.blocks_in_group(index) as u64;
                let stop = end.min(group_end);
                let bitmap = self.groups[index].block_bitmap;
                self.check(bitmap, self.block_size)?;
                let range = (first as u32 - start) as usize..(stop as u32 - start) as usize;
                let used = range.len();
                let freed = self.blocks.give_back(bitmap, index, start, range)?;
                if freed != used {
                    self.damaged("blocks in use were marked as free");
                }
                self.counts.lock().change(index, |count| {
                    count.blocks = count.blocks.saturating_add(freed as u16);
                });
                all += freed as u64;
                first = stop;
            }
        }
        Ok(all)
    }

    fn group_start(&self, index: usize) -> u32 {
        self.first_block + index as u32 * self.blocks_per_group
    }

    /// The last group is usually shorter than the others.
    fn blocks_in_group(&self, index: usize) -> usize {
        let left = self.blocks_count - self.group_start(index);
        self.blocks_per_group.min(left) as usize
    }

    /// Writes the counts of the groups that changed.
    fn save_counts(&self) -> Result<()> {
        let Some((first, last)) = self.counts.lock().changed.take() else {
            return Ok(());
        };
        let per_block = self.block_size / DESCRIPTOR;
        for index in first / per_block..=last / per_block {
            let block = self.first_block + 1 + index as u32;
            self.change(block, |table| {
                let counts = self.counts.lock();
                let groups = counts.groups.iter().skip(index * per_block);
                for (descriptor, count) in table.chunks_mut(DESCRIPTOR).zip(groups) {
                    put_u16(descriptor, 12, count.blocks);
                    put_u16(descriptor, 14, count.inodes);
                    put_u16(descriptor, 16, count.directories);
                }
            })?;
        }
        Ok(())
    }

    fn write_superblock(&self, clean: bool) -> Result<()> {
        // A copy of what says where the journal is.
        let journal = match self.has_journal {
            true => Some(self.read_inode(JOURNAL)?),
            false => None,
        };
        let nameless = self.nameless.lock().last().map_or(0, |last| last.ino);
        let (blocks, inodes) = {
            let counts = self.counts.lock();
            (counts.blocks, counts.inodes)
        };
        self.blocks.change(self.first_block, true, |data| {
            let superblock = &mut data[1024 % self.block_size..][..1024];
            put_u32(superblock, 12, blocks as u32);
            put_u32(superblock, 16, inodes as u32);
            put_u32(superblock, 48, (H::now() / NANOS) as u32);
            let state = le_u16(superblock, 58);
            // With a journal, there is never anything wrong that only a check would find.
            let state = if clean || self.has_journal {
                state | STATE_CLEAN
            } else {
                state & !STATE_CLEAN
            };
            let state = match self.is_damaged() {
                true => state | STATE_DAMAGED,
                false => state,
            };
            put_u16(superblock, 58, state);
            if let Some(journal) = journal {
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
                    superblock[253] = 1;
                    for (index, block) in journal.blocks.iter().enumerate() {
                        put_u32(superblock, 268 + index * 4, *block);
                    }
                    put_u32(superblock, 268 + 16 * 4, journal.size as u32);
                }
                put_u32(superblock, 232, nameless);
            }
            if self.large_files.load(Ordering::Relaxed) && le_u32(superblock, 76) >= 1 {
                let features = le_u32(superblock, 100) | RO_COMPAT_LARGE_FILE;
                put_u32(superblock, 100, features);
            }
        })
    }

    // The disk

    /// Whether blocks exist and may belong to a file.
    fn holds(&self, first: u32, count: usize) -> bool {
        first > self.first_block && u64::from(first) + count as u64 <= u64::from(self.blocks_count)
    }

    fn read_blocks(&self, first: u32, output: &mut [u8]) -> Result<()> {
        self.check(first, output.len())?;
        self.blocks.read(first, output)
    }

    /// Shows a block that belongs to the volume itself. `show` must be short, and use no blocks.
    fn look<T>(&self, block: u32, show: impl FnOnce(&[u8]) -> T) -> Result<T> {
        self.check(block, self.block_size)?;
        self.blocks.look(block, show)
    }

    /// Changes such a block. The same holds for `change`.
    fn change<T>(&self, block: u32, change: impl FnOnce(&mut [u8]) -> T) -> Result<T> {
        self.change_any(block, true, change)
    }

    /// The same, also for the contents of files.
    fn change_any<T>(
        &self,
        block: u32,
        is_metadata: bool,
        change: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<T> {
        self.check(block, self.block_size)?;
        self.blocks.change(block, is_metadata, change)
    }

    /// `input` must be kernel memory: a disk controller can read it.
    fn write_blocks(&self, first: u32, input: &[u8], is_metadata: bool) -> Result<()> {
        self.check(first, input.len())?;
        self.blocks.write(first, input, is_metadata)
    }

    fn check(&self, first: u32, len: usize) -> Result<()> {
        match len % self.block_size == 0 && self.holds(first, len / self.block_size) {
            true => Ok(()),
            false => Err(self.damaged("something leads to blocks that do not exist")),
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

/// The entry with a name, and the one before it.
fn record_with(data: &[u8], name: &str) -> Option<(Record, Option<Record>)> {
    let mut previous = None;
    for record in records(data) {
        if record.ino != 0 && record.name(data) == name.as_bytes() {
            return Some((record, previous));
        }
        previous = Some(record);
    }
    None
}

/// Adds an entry to a block, if it has room for that.
fn add_record(data: &mut [u8], needed: usize, ino: u32, name: &str, kind: u8) -> Option<()> {
    let record = records(data).find(|record| names::room_in(record) >= needed)?;
    let used = record.len - names::room_in(&record);
    if used > 0 {
        put_u16(data, record.offset + 4, used as u16);
    }
    put_record(
        data,
        record.offset + used,
        record.len - used,
        ino,
        name,
        kind,
    );
    Some(())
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
