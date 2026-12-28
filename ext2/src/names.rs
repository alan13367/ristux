//! Remembers in which blocks of large directories which names are, and where there is room for more.
//! Otherwise all blocks before a name have to be read to find it, and all of them to learn that a
//! name is not there.
//!
//! This is only in memory, and is made when somebody looks for a name. What is on the disk is the
//! same as without it.

use alloc::{collections::BTreeSet, vec::Vec};

use super::{Record, record_len, records};

/// Directories with fewer blocks are searched from the start.
pub(super) const MIN_BLOCKS: u64 = 4;
/// The most names of all directories together, which take about 4 MiB.
const MOST_NAMES: usize = 256 * 1024;
const MOST_DIRECTORIES: usize = 32;

/// What is known about one directory. Blocks are counted from its start.
pub(super) struct Directory {
    ino: u32,
    /// A number made from each name, and its block. Different names can have the same number.
    names: BTreeSet<(u32, u32)>,
    /// The largest entry that fits into each block.
    room: Vec<usize>,
}

impl Directory {
    pub(super) fn new(ino: u32) -> Self {
        Self {
            ino,
            names: BTreeSet::new(),
            room: Vec::new(),
        }
    }

    /// Learns what is in a block. Returns false if there are too many names to remember.
    pub(super) fn learn(&mut self, block: u32, data: &[u8]) -> bool {
        let used = records(data).filter(|record| record.ino != 0);
        self.names
            .extend(used.map(|record| (number(record.name(data)), block)));
        self.note_room(block, data) && self.names.len() <= MOST_NAMES
    }

    fn note_room(&mut self, block: u32, data: &[u8]) -> bool {
        let block = block as usize;
        if block >= self.room.len() {
            let missing = block + 1 - self.room.len();
            if self.room.try_reserve(missing).is_err() {
                return false;
            }
            // Those in between are holes.
            self.room.resize(block + 1, 0);
        }
        self.room[block] = largest_room(data);
        true
    }
}

/// The directories that were used last, with the latest one at the end.
#[derive(Default)]
pub(super) struct Names(Vec<Directory>);

impl Names {
    pub(super) const fn new() -> Self {
        Self(Vec::new())
    }

    /// Adds a directory. Returns those that had to go, for the caller to drop without the lock.
    pub(super) fn remember(&mut self, directory: Directory) -> Vec<Directory> {
        let mut gone = Vec::new();
        // Two programs can have looked at the same time.
        gone.extend(self.forget(directory.ino));
        let mut count = directory.names.len();
        let fitting = self.0.iter().rev().take(MOST_DIRECTORIES - 1);
        let kept = fitting
            .take_while(|other| {
                count += other.names.len();
                count <= MOST_NAMES
            })
            .count();
        gone.extend(self.0.drain(..self.0.len() - kept));
        self.0.push(directory);
        gone
    }

    #[must_use]
    pub(super) fn forget(&mut self, ino: u32) -> Option<Directory> {
        let index = self.0.iter().position(|known| known.ino == ino)?;
        Some(self.0.remove(index))
    }

    pub(super) fn knows(&self, ino: u32) -> bool {
        self.0.iter().any(|known| known.ino == ino)
    }

    fn get(&mut self, ino: u32) -> Option<&mut Directory> {
        let index = self.0.iter().rposition(|known| known.ino == ino)?;
        self.0[index..].rotate_left(1);
        self.0.last_mut()
    }

    /// The blocks that can have a name, or nothing if the directory is not known.
    pub(super) fn blocks_with(&mut self, ino: u32, name: &[u8]) -> Option<Vec<u32>> {
        let number = number(name);
        let found = self.get(ino)?.names.range((number, 0)..=(number, u32::MAX));
        Some(found.map(|(_, block)| *block).collect())
    }

    /// The first block with room for an entry. The outer `Option` is empty if the directory is not
    /// known, and the inner one if it has no room.
    pub(super) fn block_with_room(&mut self, ino: u32, needed: usize) -> Option<Option<u32>> {
        let room = &self.get(ino)?.room;
        let block = room.iter().position(|room| *room >= needed);
        Some(block.map(|block| block as u32))
    }

    /// A name is in a block now, whose contents are these. Returns what the caller has to drop.
    #[must_use]
    pub(super) fn added(
        &mut self,
        ino: u32,
        name: &[u8],
        block: u32,
        data: &[u8],
    ) -> Option<Directory> {
        let known = self.get(ino)?;
        known.names.insert((number(name), block));
        let is_kept = known.note_room(block, data) && known.names.len() <= MOST_NAMES;
        if is_kept { None } else { self.forget(ino) }
    }

    /// A name is not in a block any more, whose contents are these.
    pub(super) fn removed(&mut self, ino: u32, name: &[u8], block: u32, data: &[u8]) {
        let Some(known) = self.get(ino) else {
            return;
        };
        let number = number(name);
        let is_like = |record: Record| record.ino != 0 && self::number(record.name(data)) == number;
        if !records(data).any(is_like) {
            known.names.remove(&(number, block));
        }
        known.note_room(block, data);
    }
}

fn number(name: &[u8]) -> u32 {
    name.iter().fold(0x811c_9dc5, |hash: u32, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    })
}

/// How much of an entry is free. One without a file is free as a whole.
pub(super) fn room_in(record: &Record) -> usize {
    match record.ino {
        0 => record.len,
        _ => record.len - record_len(record.name_len),
    }
}

fn largest_room(data: &[u8]) -> usize {
    records(data)
        .map(|record| room_in(&record))
        .max()
        .unwrap_or(0)
}
