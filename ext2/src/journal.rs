//! What a volume has changed, and how that gets to the disk.
//!
//! Changes stay in memory for some seconds, so that a file that is written in small pieces,
//! or soon deleted, costs the disk little. All changes until then are one transaction. First
//! the contents of files go to their places. Then all other blocks, such as directories and
//! bitmaps, go to the journal together, and at the end one that says that they are complete.
//! They go to their own places when the journal is full. If the power fails, the next mount
//! repeats what is complete in the journal, and drops the rest. So a volume never has half of
//! an operation, and no file has blocks with the contents of others.
//!
//! The format is that of ext3 on Linux.
//!
//! Three sets of blocks are newer than the disk. Those of the running transaction change.
//! Those that are being saved do not, so the disk needs no lock for that time. Those that are
//! logged are safe in the journal, but not in their places. Copies of other blocks of the volume
//! itself are kept as well, because most of them are soon needed again.

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    mem,
    ops::Range,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use crate::{
    Place, bits,
    host::{Disk, Error, Host, Page, Result, buffer},
    recent::{Gone, Recent, Weight},
};

const MAGIC: u32 = 0xC03B_3998;
const HEADER: usize = 12;
const DESCRIPTOR: u32 = 1;
const COMMIT: u32 = 2;
const SUPERBLOCK_1: u32 = 3;
const SUPERBLOCK_2: u32 = 4;
const REVOKE: u32 = 5;

/// The only feature that the journal of ext3 has.
const INCOMPAT_REVOKE: u32 = 1;

const TAG: usize = 8;
const UUID: usize = 16;
/// The block began with the magic number, which was replaced by zeros.
const TAG_ESCAPED: u32 = 1;
const TAG_SAME_UUID: u32 = 2;
const TAG_LAST: u32 = 8;

const JOURNAL_SEQUENCE: usize = 24;
const JOURNAL_START: usize = 28;

/// Pages for the time when there is no memory, so that a change of metadata does not end in the
/// middle.
const RESERVE: usize = 64;
/// Contents of files leave this many of them.
const FOR_METADATA: usize = 32;

/// How many blocks are kept that are the same on the disk.
const MOST_KEPT: usize = 8 * 1024;

/// How much is written to the disk at once.
const MAX_WRITE: usize = 256 * 1024;

/// Whether some volume has changes that the thread for saving does not know about.
pub static HAS_CHANGED: AtomicBool = AtomicBool::new(false);
/// How many blocks wait in memory for being saved, on all volumes.
static WAITING: AtomicUsize = AtomicUsize::new(0);

pub fn waiting_blocks() -> usize {
    WAITING.load(Ordering::Relaxed)
}

/// Blocks with their new contents.
struct Set<P>(BTreeMap<u32, P>);

impl<P> Default for Set<P> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

struct Transaction<P> {
    /// What belongs to files.
    contents: Set<P>,
    metadata: Set<P>,
    /// For each group a bitmap of the blocks that were freed. The disk still has files with
    /// them, so they cannot be used again yet.
    freed: BTreeMap<usize, Vec<u8>>,
}

impl<P> Default for Transaction<P> {
    fn default() -> Self {
        Self {
            contents: Set::default(),
            metadata: Set::default(),
            freed: BTreeMap::new(),
        }
    }
}

impl<P> Transaction<P> {
    fn is_empty(&self) -> bool {
        self.contents.0.is_empty() && self.metadata.0.is_empty() && self.freed.is_empty()
    }

    fn len(&self) -> usize {
        self.contents.0.len() + self.metadata.0.len()
    }
}

impl<P> Drop for Transaction<P> {
    fn drop(&mut self) {
        WAITING.fetch_sub(self.len(), Ordering::Relaxed);
    }
}

/// How far a volume was saved, for those who wait for it without having the volume.
#[derive(Default)]
pub struct Progress {
    /// The number of the last transaction that is safe.
    saved: AtomicU64,
    is_broken: AtomicBool,
}

impl Progress {
    /// Whether a transaction is safe, or an error if it never will be.
    pub fn check(&self, transaction: u64) -> Option<Result<()>> {
        if self.saved.load(Ordering::Acquire) >= transaction {
            return Some(Ok(()));
        }
        let is_broken = self.is_broken.load(Ordering::Acquire);
        is_broken.then_some(Err(Error::Disk))
    }
}

pub struct Journal<H: Host> {
    place: Place<H>,
    superblock: Vec<u8>,
    /// Where the blocks of the journal are on the volume.
    blocks: Arc<[u32]>,
    /// The first one that is not for the journal itself.
    first: usize,
    /// Where the next transaction starts, and how many blocks before that are in use.
    next: usize,
    used: usize,
    /// The number of the next transaction on the disk.
    sequence: u32,
    /// The number of the running transaction since the volume was mounted.
    number: u64,
    running: Transaction<H::Page>,
    reserve: Vec<H::Page>,
    saving: Option<Arc<Transaction<H::Page>>>,
    logged: Arc<Set<H::Page>>,
    kept: Recent<H::Page>,
    progress: Arc<Progress>,
}

impl<P: Page> Weight for P {
    fn weight(&self) -> usize {
        1
    }
}

impl<H: Host> Journal<H> {
    /// Prepares the journal in some blocks. What is complete in it goes to its place.
    pub fn open(place: &Place<H>, blocks: Vec<u32>) -> Result<Self> {
        let mut superblock = buffer(place.block_size)?;
        let start = *blocks.first().ok_or(Error::Invalid)?;
        place.read(start, &mut superblock)?;
        let len = be_u32(&superblock, 16) as usize;
        let first = be_u32(&superblock, 20) as usize;
        let version = be_u32(&superblock, 4);
        let features = match version {
            SUPERBLOCK_1 => 0,
            _ => be_u32(&superblock, 40) | be_u32(&superblock, 44),
        };
        if be_u32(&superblock, 0) != MAGIC
            || !matches!(version, SUPERBLOCK_1 | SUPERBLOCK_2)
            || be_u32(&superblock, 12) as usize != place.block_size
            || len > blocks.len()
            || first == 0
            || first + 8 > len
        {
            H::say(format_args!("Ext2: the journal is damaged."));
            return Err(Error::Invalid);
        }
        if features & !INCOMPAT_REVOKE != 0 {
            H::say(format_args!("Ext2: the journal has unknown features."));
            return Err(Error::Invalid);
        }
        let mut journal = Self {
            place: place.clone(),
            sequence: be_u32(&superblock, JOURNAL_SEQUENCE),
            superblock,
            blocks: blocks[..len].into(),
            first,
            next: first,
            used: 0,
            number: 1,
            running: Transaction::default(),
            reserve: Vec::new(),
            saving: None,
            logged: Arc::default(),
            kept: Recent::new(MOST_KEPT),
            progress: Arc::default(),
        };
        journal.replay()?;
        Ok(journal)
    }

    /// Makes an empty journal in some blocks.
    pub fn create(place: &Place<H>, blocks: &[u32]) -> Result<()> {
        let mut superblock = buffer(place.block_size)?;
        // What is in the blocks must not look like a transaction of this journal.
        let sequence = (H::now() as u32 >> 4).max(1);
        let fields = [
            (0, MAGIC),
            (4, SUPERBLOCK_2),
            (12, place.block_size as u32),
            (16, blocks.len() as u32),
            (20, 1),
            (JOURNAL_SEQUENCE, sequence),
            (64, 1),
        ];
        for (offset, value) in fields {
            put_be_u32(&mut superblock, offset, value);
        }
        place.write(blocks[0], &superblock)?;
        place.flush()
    }

    fn after(&self, position: usize, count: usize) -> usize {
        let room = self.blocks.len() - self.first;
        self.first + (position - self.first + count) % room
    }

    /// Repeats all complete transactions.
    fn replay(&mut self) -> Result<()> {
        let start = be_u32(&self.superblock, JOURNAL_START) as usize;
        if start == 0 {
            return Ok(());
        }
        if !(self.first..self.blocks.len()).contains(&start) {
            H::say(format_args!("Ext2: the journal is damaged."));
            return Err(Error::Invalid);
        }
        let mut found = Vec::new();
        // A block that was freed later may have other contents now.
        let mut revoked: BTreeMap<u32, u32> = BTreeMap::new();
        let mut sequence = self.sequence;
        let mut position = start;
        let mut read = 0;
        let mut data = buffer(self.place.block_size)?;
        let mut unfinished = (Vec::new(), Vec::new());
        while read < self.blocks.len() - self.first {
            self.place.read(self.blocks[position], &mut data)?;
            if be_u32(&data, 0) != MAGIC || be_u32(&data, 8) != sequence {
                break;
            }
            let mut count = 1;
            match be_u32(&data, 4) {
                DESCRIPTOR => {
                    for (block, flags) in tags(&data) {
                        let from = self.blocks[self.after(position, count)];
                        unfinished.0.push((block, from, flags, sequence));
                        count += 1;
                    }
                }
                REVOKE => {
                    let end = (be_u32(&data, HEADER) as usize).min(data.len());
                    let entries = data.get(HEADER + 4..end).unwrap_or(&[]).chunks_exact(4);
                    unfinished.1.extend(entries.map(|entry| be_u32(entry, 0)));
                }
                COMMIT => {
                    found.append(&mut unfinished.0);
                    for block in unfinished.1.drain(..) {
                        revoked.insert(block, sequence);
                    }
                    sequence = sequence.wrapping_add(1);
                }
                _ => break,
            }
            position = self.after(position, count);
            read += count;
        }
        for (block, from, flags, number) in &found {
            let is_revoked = revoked
                .get(block)
                .is_some_and(|last| last.wrapping_sub(*number) as i32 >= 0);
            if is_revoked {
                continue;
            }
            self.place.read(*from, &mut data)?;
            if flags & TAG_ESCAPED != 0 {
                put_be_u32(&mut data, 0, MAGIC);
            }
            self.place.write(*block, &data)?;
        }
        self.place.flush()?;
        H::say(format_args!(
            "Ext2: not unmounted last time; repeated {} transactions from the journal.",
            sequence.wrapping_sub(self.sequence)
        ));
        // A part of a transaction with this number may be there.
        self.sequence = sequence.wrapping_add(1);
        self.write_superblock(0)
    }

    fn write_superblock(&mut self, start: usize) -> Result<()> {
        put_be_u32(&mut self.superblock, JOURNAL_SEQUENCE, self.sequence);
        put_be_u32(&mut self.superblock, JOURNAL_START, start as u32);
        self.place.write(self.blocks[0], &self.superblock)?;
        self.place.flush()
    }

    pub fn progress(&self) -> Arc<Progress> {
        self.progress.clone()
    }

    /// The number of the last transaction with changes, whether it was saved or not.
    pub fn last_change(&self) -> u64 {
        self.number - u64::from(self.running.is_empty())
    }

    pub fn has_running(&self) -> bool {
        !self.running.is_empty()
    }

    pub fn is_saving(&self) -> bool {
        self.saving.is_some()
    }

    /// Whether there are enough pages for a change of the volume.
    pub fn is_prepared(&self) -> bool {
        self.reserve.len() >= RESERVE
    }

    /// The same if there is no more memory.
    pub fn is_almost_prepared(&self) -> bool {
        self.reserve.len() >= FOR_METADATA
    }

    pub fn add_page(&mut self, page: H::Page) {
        self.reserve.push(page);
    }

    pub fn take_page(&mut self) -> Option<H::Page> {
        self.reserve.pop()
    }

    pub fn is_broken(&self) -> bool {
        self.progress.is_broken.load(Ordering::Relaxed)
    }

    /// A block as it is now, if it is in memory.
    pub fn find(&mut self, block: u32) -> Option<&H::Page> {
        let Self {
            running,
            saving,
            logged,
            kept,
            ..
        } = self;
        // From the newest to the oldest.
        let saving = saving
            .iter()
            .flat_map(|saving| [&saving.metadata, &saving.contents]);
        let mut sets = [&running.metadata, &running.contents]
            .into_iter()
            .chain(saving)
            .chain([&**logged]);
        let changed = sets.find_map(|set| set.0.get(&block));
        changed.or_else(|| kept.get(block).map(|page| &*page))
    }

    /// Keeps a copy of a block of the volume itself as it is on the disk, unless there is another one
    /// by now. The caller drops the result without the lock.
    pub fn keep(&mut self, block: u32, page: H::Page) -> (Option<H::Page>, Option<Gone<H::Page>>) {
        match self.find(block) {
            Some(_) => (Some(page), None),
            None => (None, Some(self.kept.insert(block, page))),
        }
    }

    /// The page of a block in the running transaction. If there is none yet, it gets what the
    /// block has now, or `loaded`, which is what the disk has.
    ///
    /// Contents of files are written before the transaction, and all else belongs to it. A block of
    /// a file that was cut off belongs to it as well, and stays there when more is written to it.
    /// Otherwise the file would lose its end before the new size counts.
    pub fn change(
        &mut self,
        block: u32,
        is_metadata: bool,
        loaded: &mut Option<H::Page>,
    ) -> Result<Change<'_, H::Page>> {
        if self.is_broken() {
            return Err(Error::Disk);
        }
        let is_there = |set: &Set<H::Page>| set.0.contains_key(&block);
        let in_metadata = is_there(&self.running.metadata);
        if !in_metadata && !is_there(&self.running.contents) {
            let page = match (self.find(block).is_some(), loaded.take()) {
                (false, None) => return Ok(Change::NotLoaded),
                (false, Some(page)) => page,
                (true, page) => {
                    let Some(mut page) = page.or_else(|| self.reserve.pop()) else {
                        return Ok(Change::NoPage);
                    };
                    let old = self.find(block).ok_or(Error::Disk)?;
                    page.bytes_mut().copy_from_slice(old.bytes());
                    page
                }
            };
            // That one is not the same as on the disk any more.
            self.reserve.extend(self.kept.remove(block));
            self.put(block, page, is_metadata);
        } else if is_metadata && !in_metadata {
            let page = self.running.contents.0.remove(&block).ok_or(Error::Disk)?;
            self.running.metadata.0.insert(block, page);
        }
        announce::<H>();
        let set = match in_metadata || is_metadata {
            true => &mut self.running.metadata,
            false => &mut self.running.contents,
        };
        set.0.get_mut(&block).map(Change::Page).ok_or(Error::Disk)
    }

    /// The page of a block that is in the running transaction already, as what it has to be.
    pub fn running(&mut self, block: u32, is_metadata: bool) -> Option<&mut H::Page> {
        if self.is_broken() {
            return None;
        }
        let Transaction {
            contents, metadata, ..
        } = &mut self.running;
        metadata.0.get_mut(&block).or_else(|| match is_metadata {
            true => None,
            false => contents.0.get_mut(&block),
        })
    }

    /// Gives a block other contents. Returns the page that it had until now in the running
    /// transaction.
    pub fn replace(
        &mut self,
        block: u32,
        page: H::Page,
        is_metadata: bool,
    ) -> Result<Option<H::Page>> {
        if self.is_broken() {
            return Err(Error::Disk);
        }
        let is_metadata = is_metadata || self.running.metadata.0.contains_key(&block);
        let other = match is_metadata {
            true => &mut self.running.contents,
            false => &mut self.running.metadata,
        };
        let other = other.0.remove(&block);
        WAITING.fetch_sub(usize::from(other.is_some()), Ordering::Relaxed);
        let old = self.put(block, page, is_metadata);
        let kept = self.kept.remove(block);
        announce::<H>();
        Ok(old.or(other).or(kept))
    }

    fn put(&mut self, block: u32, page: H::Page, is_metadata: bool) -> Option<H::Page> {
        let set = match is_metadata {
            true => &mut self.running.metadata,
            false => &mut self.running.contents,
        };
        let old = set.0.insert(block, page);
        WAITING.fetch_add(usize::from(old.is_none()), Ordering::Relaxed);
        old
    }

    /// Finds free blocks of a group that follow each other, and marks them as used. The bitmap has
    /// to be in the running transaction already. Those that were freed, but not on the disk, are
    /// not free yet.
    pub fn take_free(
        &mut self,
        bitmap: u32,
        group: usize,
        bits: Range<usize>,
        wanted: usize,
    ) -> Result<Option<(usize, usize)>> {
        let Self {
            running, saving, ..
        } = self;
        let Transaction {
            metadata, freed, ..
        } = running;
        let bitmap = metadata.0.get_mut(&bitmap).ok_or(Error::Disk)?.bytes_mut();
        let old = saving.as_ref().and_then(|saving| saving.freed.get(&group));
        let new = freed.get(&group);
        let empty: &[u8] = &[];
        let held = [old, new].map(|held| held.map_or(empty, |held| &held[..]));
        let found = bits::clear_run([&*bitmap, held[0], held[1]], bits, wanted);
        if let Some((first, count)) = found {
            bits::set(bitmap, first, count, true);
        }
        Ok(found)
    }

    /// Notes that blocks of a group belong to nothing any more, and returns how many did until
    /// now. The bitmap has to be in the running transaction already, and `empty` has as many zeros.
    pub fn give_back(
        &mut self,
        bitmap: u32,
        group: usize,
        first: usize,
        count: usize,
        empty: &mut Vec<u8>,
    ) -> Result<usize> {
        let Transaction {
            metadata, freed, ..
        } = &mut self.running;
        let bitmap = metadata.0.get_mut(&bitmap).ok_or(Error::Disk)?.bytes_mut();
        let freed = freed.entry(group).or_insert_with(|| mem::take(empty));
        let mut changed = 0;
        for bit in first..first + count {
            if bits::is_set(bitmap, bit) {
                changed += 1;
                bits::set(freed, bit, 1, true);
            }
        }
        bits::set(bitmap, first, count, false);
        Ok(changed)
    }

    /// Removes the page of the first block in a range that has one: nobody needs what is in blocks
    /// that were freed. Returns also where to go on.
    pub fn strip(&mut self, blocks: Range<u32>) -> Option<(u32, H::Page)> {
        for set in [&mut self.running.contents, &mut self.running.metadata] {
            let found = set.0.range(blocks.clone()).next().map(|(block, _)| *block);
            if let Some(block) = found
                && let Some(page) = set.0.remove(&block)
            {
                WAITING.fetch_sub(1, Ordering::Relaxed);
                return Some((blocks.start, page));
            }
        }
        let block = self.kept.next(blocks.start, blocks.end)?;
        Some((blocks.start, self.kept.remove(block)?))
    }

    pub fn has_freed(&self) -> bool {
        let is_saving = |saving: &Arc<Transaction<H::Page>>| !saving.freed.is_empty();
        !self.running.freed.is_empty() || self.saving.as_ref().is_some_and(is_saving)
    }

    /// Ends the running transaction, and returns the work that makes it safe. There is only
    /// one at a time.
    pub fn begin(&mut self) -> Option<Work<H>> {
        if self.is_saving() || self.running.is_empty() {
            return None;
        }
        let transaction = Arc::new(mem::take(&mut self.running));
        self.number += 1;
        self.saving = Some(transaction.clone());
        let room = self.blocks.len() - self.first;
        let blocks = transaction.metadata.0.len();
        let needed = blocks + blocks.div_ceil(tags_per_block(self.place.block_size)) + 1;
        let fits = needed <= room;
        // What the journal has must not be repeated once a file has the block.
        let is_reused = |block| transaction.contents.0.contains_key(block);
        let empties = !self.logged.0.is_empty()
            && (needed > room - self.used || self.logged.0.keys().any(is_reused));
        if empties {
            (self.next, self.used) = (self.first, 0);
        }
        let positions = match fits {
            true => (0..needed).map(|i| self.after(self.next, i)).collect(),
            false => Vec::new(),
        };
        Some(self.work(Some(transaction), empties, positions))
    }

    /// Returns the work that puts everything from the journal in its place.
    pub fn empty(&mut self) -> Option<Work<H>> {
        if self.is_saving() || self.logged.0.is_empty() {
            return None;
        }
        // Nobody may start something else meanwhile.
        self.saving = Some(Arc::default());
        (self.next, self.used) = (self.first, 0);
        Some(self.work(None, true, Vec::new()))
    }

    fn work(
        &self,
        transaction: Option<Arc<Transaction<H::Page>>>,
        empties: bool,
        positions: Vec<usize>,
    ) -> Work<H> {
        let mut superblock = self.superblock.clone();
        let start = positions.first().map_or(0, |first| *first as u32);
        put_be_u32(&mut superblock, JOURNAL_SEQUENCE, self.sequence);
        put_be_u32(&mut superblock, JOURNAL_START, start);
        Work {
            place: self.place.clone(),
            superblock_place: self.blocks[0],
            // It changes only when the first transaction in it is another one.
            superblock: (empties || self.used == 0).then_some(superblock),
            sequence: self.sequence,
            logged: empties.then(|| self.logged.clone()),
            blocks: positions.iter().map(|at| self.blocks[*at]).collect(),
            transaction,
        }
    }

    /// Takes note of the result of some work.
    /// The caller drops what this returns when nobody waits for the volume.
    pub fn finish(&mut self, work: Work<H>, result: Result<()>) -> Option<Unused<H>> {
        let saving = self.saving.take();
        if let Err(err) = result {
            let reason = match err {
                Error::ReadOnly => "read-only filesystem",
                Error::NoMemory => "out of memory",
                _ => "input/output error",
            };
            H::say(format_args!(
                "Ext2: cannot save changes: {reason}. Nothing more is written."
            ));
            self.progress.is_broken.store(true, Ordering::Release);
            return None;
        }
        drop(saving);
        let old = work.logged.is_some().then(|| mem::take(&mut self.logged));
        let Work {
            transaction,
            blocks,
            logged,
            superblock,
            ..
        } = work;
        drop(logged);
        // What is in its place now is the same as on the disk, except for blocks that have got
        // something else in the meantime.
        let mut old = old.and_then(Arc::into_inner).unwrap_or_default();
        let saved = transaction.as_deref().into_iter();
        for newer in saved.chain([&self.running]) {
            for block in newer.contents.0.keys().chain(newer.metadata.0.keys()) {
                old.0.remove(block);
            }
        }
        let forgotten = (!old.0.is_empty()).then(|| self.kept.adopt(old.0));
        if let Some(superblock) = superblock {
            self.superblock = superblock;
        }
        let mut unused = Unused {
            _kept: forgotten,
            _contents: None,
        };
        let Some(transaction) = transaction else {
            return Some(unused);
        };
        if !blocks.is_empty() {
            self.next = self.after(self.next, blocks.len());
            self.used += blocks.len();
            self.sequence = self.sequence.wrapping_add(1);
            let transaction = Arc::into_inner(transaction);
            let logged = Arc::get_mut(&mut self.logged);
            let (mut transaction, logged) = transaction
                .zip(logged)
                .expect("somebody still saves this transaction");
            WAITING.fetch_sub(transaction.metadata.0.len(), Ordering::Relaxed);
            logged.0.append(&mut transaction.metadata.0);
            unused._contents = Some(transaction);
        }
        self.progress
            .saved
            .store(self.number - 1, Ordering::Release);
        Some(unused)
    }
}

pub enum Change<'a, P> {
    Page(&'a mut P),
    /// The block has to be read from the disk first.
    NotLoaded,
    /// There is no page for it.
    NoPage,
}

/// Tells the thread for saving about the first change.
fn announce<H: Host>() {
    if !HAS_CHANGED.swap(true, Ordering::Relaxed) {
        H::wake_saver();
    }
}

/// Memory that the volume does not need any more.
pub struct Unused<H: Host> {
    _kept: Option<Gone<H::Page>>,
    _contents: Option<Transaction<H::Page>>,
}

/// What has to be written so that a transaction is safe.
pub struct Work<H: Host> {
    place: Place<H>,
    superblock_place: u32,
    superblock: Option<Vec<u8>>,
    sequence: u32,
    /// What has to leave the journal first.
    logged: Option<Arc<Set<H::Page>>>,
    transaction: Option<Arc<Transaction<H::Page>>>,
    /// Where the transaction goes. Empty if it is larger than the journal.
    blocks: Vec<u32>,
}

impl<H: Host> Work<H> {
    /// Needs no lock, because nothing of this changes.
    pub fn run(&self) -> Result<()> {
        let mut writer = Writer::new(&self.place)?;
        if let Some(logged) = &self.logged {
            writer.write_all(logged)?;
            self.place.flush()?;
        }
        if let Some(superblock) = &self.superblock {
            self.place.write(self.superblock_place, superblock)?;
        }
        if self.logged.is_some() {
            self.place.flush()?;
        }
        let Some(transaction) = &self.transaction else {
            return Ok(());
        };
        writer.write_all(&transaction.contents)?;
        if self.blocks.is_empty() {
            // It cannot be done at once. This order at least never leads to contents of others.
            self.place.flush()?;
            writer.write_all(&transaction.metadata)?;
            return self.place.flush();
        }
        let commit = self.log(&mut writer, &transaction.metadata)?;
        self.place.flush()?;
        let mut data = buffer(self.place.block_size)?;
        self.put_header(&mut data, COMMIT);
        let now = H::now();
        data[48..56].copy_from_slice(&(now / super::NANOS).to_be_bytes());
        put_be_u32(&mut data, 56, (now % super::NANOS) as u32);
        self.place.write(commit, &data)?;
        self.place.flush()
    }

    fn put_header(&self, data: &mut [u8], kind: u32) {
        data.fill(0);
        put_be_u32(data, 0, MAGIC);
        put_be_u32(data, 4, kind);
        put_be_u32(data, 8, self.sequence);
    }

    /// Writes blocks to the journal, and returns where the last block of all belongs.
    fn log(&self, writer: &mut Writer<H>, metadata: &Set<H::Page>) -> Result<u32> {
        let size = self.place.block_size;
        let mut places = self.blocks.iter().copied();
        let mut next = || places.next().ok_or(Error::Disk);
        let mut left = metadata.0.len();
        let mut entries = metadata.0.iter();
        let mut data = buffer(size)?;
        while left > 0 {
            let count = left.min(tags_per_block(size));
            left -= count;
            self.put_header(&mut data, DESCRIPTOR);
            let mut offset = HEADER;
            for (index, (block, page)) in entries.clone().take(count).enumerate() {
                let mut flags = 0;
                if starts_with_magic(page) {
                    flags |= TAG_ESCAPED;
                }
                if index > 0 {
                    flags |= TAG_SAME_UUID;
                }
                if index == count - 1 {
                    flags |= TAG_LAST;
                }
                put_be_u32(&mut data, offset, *block);
                put_be_u32(&mut data, offset + 4, flags);
                offset += TAG + if index == 0 { UUID } else { 0 };
            }
            writer.write(next()?, |output| output.copy_from_slice(&data))?;
            for (_, page) in entries.by_ref().take(count) {
                writer.write(next()?, |output| {
                    output.copy_from_slice(&page.bytes()[..size]);
                    if starts_with_magic(page) {
                        output[..4].fill(0);
                    }
                })?;
            }
        }
        writer.finish()?;
        next()
    }
}

/// Writes blocks that follow each other at once.
struct Writer<'a, H: Host> {
    place: &'a Place<H>,
    data: Vec<u8>,
    first: u32,
}

impl<'a, H: Host> Writer<'a, H> {
    fn new(place: &'a Place<H>) -> Result<Self> {
        let mut data = Vec::new();
        data.try_reserve_exact(MAX_WRITE)
            .map_err(|_| Error::NoMemory)?;
        Ok(Self {
            place,
            data,
            first: 0,
        })
    }

    fn write(&mut self, block: u32, fill: impl FnOnce(&mut [u8])) -> Result<()> {
        let size = self.place.block_size;
        if self.first as usize + self.data.len() / size != block as usize
            || self.data.len() + size > MAX_WRITE
        {
            self.finish()?;
        }
        if self.data.is_empty() {
            self.first = block;
        }
        let start = self.data.len();
        self.data.resize(start + size, 0);
        fill(&mut self.data[start..]);
        Ok(())
    }

    fn write_all(&mut self, blocks: &Set<H::Page>) -> Result<()> {
        for (block, page) in &blocks.0 {
            self.write(*block, |output| {
                output.copy_from_slice(&page.bytes()[..output.len()]);
            })?;
        }
        self.finish()
    }

    fn finish(&mut self) -> Result<()> {
        if !self.data.is_empty() {
            self.place.write(self.first, &self.data)?;
            self.data.clear();
        }
        Ok(())
    }
}

impl<H: Host> Place<H> {
    pub fn read(&self, first: u32, output: &mut [u8]) -> Result<()> {
        self.disk.read(self.sector(first), output)
    }

    /// `input` must be kernel memory: a disk controller reads it.
    pub fn write(&self, first: u32, input: &[u8]) -> Result<()> {
        self.disk.write(self.sector(first), input)
    }

    pub fn flush(&self) -> Result<()> {
        self.disk.flush()
    }

    fn sector(&self, block: u32) -> u64 {
        self.start_sector + u64::from(block) * (self.block_size as u64 / 512)
    }
}

fn tags_per_block(block_size: usize) -> usize {
    (block_size - HEADER - UUID) / TAG
}

/// The blocks that a descriptor names, with their flags.
fn tags(data: &[u8]) -> impl Iterator<Item = (u32, u32)> {
    let mut offset = HEADER;
    let mut is_last = false;
    core::iter::from_fn(move || {
        if is_last || offset + TAG > data.len() {
            return None;
        }
        // Newer versions keep a checksum in the upper half.
        let (block, flags) = (be_u32(data, offset), be_u32(data, offset + 4) & 0xffff);
        is_last = flags & TAG_LAST != 0;
        offset += TAG + if flags & TAG_SAME_UUID == 0 { UUID } else { 0 };
        Some((block, flags))
    })
}

fn starts_with_magic(page: &impl Page) -> bool {
    page.bytes()[..4] == MAGIC.to_be_bytes()
}

fn be_u32(bytes: &[u8], offset: usize) -> u32 {
    let mut value = [0; 4];
    value.copy_from_slice(&bytes[offset..offset + 4]);
    u32::from_be_bytes(value)
}

fn put_be_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}
