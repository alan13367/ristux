//! The journal of ext3 and ext4. Changes are written there first, and to their places later. When a
//! computer stops in between, only the journal has them.
//!
//! The own systems of Linux copy them to their places then. Here they stay, and whoever reads a
//! block gets the newer one from the journal.

use alloc::{collections::BTreeMap, vec::Vec};

use crate::{Error, Result, buffer, part};

pub const MAGIC: u32 = 0xc03b_3998;

mod kind {
    pub const DESCRIPTOR: u32 = 1;
    pub const COMMIT: u32 = 2;
    pub const FIRST_SUPERBLOCK: u32 = 3;
    pub const SUPERBLOCK: u32 = 4;
    pub const REVOKE: u32 = 5;
}
mod incompat {
    pub const LARGE: u32 = 2;
    pub const CHECKSUM_2: u32 = 8;
    pub const CHECKSUM_3: u32 = 0x10;
    pub const FAST_COMMIT: u32 = 0x20;
    pub const KNOWN: u32 = 0x3f;
}
mod tag {
    /// The block began with the sign of the journal, which was taken out.
    pub const ESCAPED: u32 = 1;
    pub const SAME_VOLUME: u32 = 2;
    pub const LAST: u32 = 8;
}

/// Where the newest contents of blocks are, and whether their first bytes were taken out.
#[derive(Default)]
pub struct Copies(BTreeMap<u64, (u64, bool)>);

impl Copies {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, block: u64) -> Option<(u64, bool)> {
        self.0.get(&block).copied()
    }
}

/// Reads a block of the journal.
type Read<'a> = &'a dyn Fn(u64, &mut [u8]) -> Result<()>;

pub struct Journal<'a> {
    read: Read<'a>,
    block_bytes: usize,
    /// The blocks that are used again and again.
    first: u64,
    end: u64,
    /// The first one that is still needed, or 0 if none is.
    start: u64,
    sequence: u32,
    features: u32,
}

fn word(bytes: &[u8], at: usize) -> Result<u32> {
    let bytes = part(bytes, at, 4)?;
    Ok(bytes
        .iter()
        .fold(0, |value, byte| value << 8 | u32::from(*byte)))
}

/// A block that some transaction has changed.
struct Change {
    block: u64,
    /// In the journal
    place: u64,
    is_escaped: bool,
    sequence: u32,
}

impl<'a> Journal<'a> {
    pub fn open(blocks: u64, block_bytes: u64, read: Read<'a>) -> Result<Self> {
        let block_bytes = block_bytes as usize;
        let mut block = buffer(block_bytes)?;
        read(0, &mut block)?;
        let kind = word(&block, 4)?;
        let is_right = word(&block, 0)? == MAGIC
            && matches!(kind, kind::FIRST_SUPERBLOCK | kind::SUPERBLOCK)
            && word(&block, 12)? as usize == block_bytes;
        if !is_right {
            return Err(Error::Damaged);
        }
        let features = match kind {
            kind::SUPERBLOCK => word(&block, 40)?,
            _ => 0,
        };
        if features & !incompat::KNOWN != 0 {
            return Err(Error::Unsupported);
        }
        // Small changes at the end are only a faster way to write what a later transaction has.
        // Without them, the volume is as it was at the last whole one.
        let fast = match (features & incompat::FAST_COMMIT, word(&block, 84)?) {
            (0, _) => 0,
            (_, 0) => 256,
            (_, count) => count.into(),
        };
        let journal = Self {
            read,
            block_bytes,
            first: word(&block, 20)?.into(),
            end: u64::from(word(&block, 16)?).saturating_sub(fast),
            start: word(&block, 28)?.into(),
            sequence: word(&block, 24)?,
            features,
        };
        let range = journal.first..journal.end;
        let is_right = journal.first > 0
            && journal.end <= blocks
            && (journal.start == 0 || range.contains(&journal.start));
        if is_right {
            Ok(journal)
        } else {
            Err(Error::Damaged)
        }
    }

    fn after(&self, block: u64) -> u64 {
        match block + 1 {
            next if next >= self.end => self.first,
            next => next,
        }
    }

    /// The block, transaction, and more about each block that follows a descriptor.
    fn tags(&self, block: &[u8]) -> Result<Vec<(u64, bool)>> {
        let has = |feature| self.features & feature != 0;
        let len = match (has(incompat::CHECKSUM_3), has(incompat::LARGE)) {
            (true, _) => 16,
            (_, is_large) => {
                8 + if is_large { 4 } else { 0 } + if has(incompat::CHECKSUM_2) { 2 } else { 0 }
            }
        };
        let mut tags = Vec::new();
        let mut at = 12;
        while at + len <= block.len() {
            let flags = match has(incompat::CHECKSUM_3) {
                true => word(block, at + 4)?,
                false => word(block, at + 4)? & 0xffff,
            };
            let high = match has(incompat::LARGE) {
                true => word(block, at + 8)?,
                false => 0,
            };
            let number = u64::from(word(block, at)?) | u64::from(high) << 32;
            tags.push((number, flags & tag::ESCAPED != 0));
            at += len;
            if flags & tag::SAME_VOLUME == 0 {
                at += 16;
            }
            if flags & tag::LAST != 0 {
                break;
            }
        }
        Ok(tags)
    }

    /// Blocks whose older copies do not count, because they were freed.
    fn revoked(&self, block: &[u8]) -> Result<Vec<u64>> {
        let end = (word(block, 12)? as usize).min(block.len());
        let is_large = self.features & incompat::LARGE != 0;
        let len = if is_large { 8 } else { 4 };
        let numbers = (16..end.saturating_sub(len - 1)).step_by(len);
        numbers
            .map(|at| match is_large {
                true => Ok(u64::from(word(block, at)?) << 32 | u64::from(word(block, at + 4)?)),
                false => Ok(word(block, at)?.into()),
            })
            .collect()
    }

    /// Finds the newest copy of each block. `place` says where a block of the journal is.
    pub fn copies(&self, place: &dyn Fn(u64) -> Result<u64>) -> Result<Copies> {
        let mut changes = Vec::new();
        let mut revoked = BTreeMap::new();
        // Those of a transaction that may have no end.
        let (mut open_changes, mut open_revoked) = (Vec::new(), Vec::new());
        let mut sequence = self.sequence;
        let mut at = self.start;
        let mut left = self.end - self.first;
        let mut block = buffer(self.block_bytes)?;
        while at != 0 && left > 0 {
            (self.read)(at, &mut block)?;
            if word(&block, 0)? != MAGIC || word(&block, 8)? != sequence {
                break;
            }
            at = self.after(at);
            left -= 1;
            match word(&block, 4)? {
                kind::DESCRIPTOR => {
                    for (number, is_escaped) in self.tags(&block)? {
                        open_changes.push(Change {
                            block: number,
                            place: at,
                            is_escaped,
                            sequence,
                        });
                        at = self.after(at);
                        left = left.saturating_sub(1);
                    }
                }
                kind::REVOKE => open_revoked.extend(self.revoked(&block)?),
                kind::COMMIT => {
                    changes.append(&mut open_changes);
                    for number in open_revoked.drain(..) {
                        revoked.insert(number, sequence);
                    }
                    sequence = sequence.wrapping_add(1);
                }
                _ => break,
            }
        }
        let mut copies = BTreeMap::new();
        for change in changes {
            let is_older = |last: &u32| last.wrapping_sub(change.sequence) as i32 >= 0;
            if revoked.get(&change.block).is_some_and(is_older) {
                continue;
            }
            copies.insert(change.block, (place(change.place)?, change.is_escaped));
        }
        // What an earlier transaction has of a block that was freed later is old, too.
        Ok(Copies(copies))
    }
}
