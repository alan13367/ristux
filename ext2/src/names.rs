//! Remembers all names of the directories that were used last, and where there is room for more.
//! Otherwise the blocks of a directory have to be read to find a name, and all of them to learn
//! that a name is not there.
//!
//! This is only in memory, and is made when somebody looks for a name. What is on the disk is the
//! same as without it.

use alloc::{borrow::Cow, collections::BTreeMap, vec::Vec};

use super::{
    Record,
    recent::{Gone, Recent, Weight},
    record_len, records,
};

/// The most names of all directories together, which take about 25 MiB.
const MOST_NAMES: usize = 256 * 1024;
/// A directory without names counts as this many.
const DIRECTORY: usize = 8;

/// Where a name leads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Found {
    pub ino: u32,
    /// Which block of the directory has it, counted from its start.
    pub index: u32,
}

/// A name with a number made of both of its ends, so that others can mostly be told apart without looking at
/// the name, which is elsewhere in memory. The order has no meaning.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Name<'a> {
    ends: u64,
    whole: Cow<'a, [u8]>,
}

impl<'a> Name<'a> {
    fn new(name: &'a [u8]) -> Self {
        let ends = match (name.first_chunk(), name.last_chunk()) {
            (Some(first), Some(last)) => {
                // Any odd number does, so that the two do not cancel each other out.
                let first = u64::from_le_bytes(*first).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                first ^ u64::from_le_bytes(*last)
            }
            _ => name
                .iter()
                .fold(0, |ends, byte| ends << 8 | u64::from(*byte)),
        };
        Self {
            ends,
            whole: Cow::Borrowed(name),
        }
    }

    fn to_keep(&self) -> Name<'static> {
        Name {
            ends: self.ends,
            whole: Cow::Owned(self.whole.to_vec()),
        }
    }
}

/// All that is in one directory.
#[derive(Default)]
pub(crate) struct Directory {
    names: BTreeMap<Name<'static>, Found>,
    /// The largest entry that fits into each block.
    room: Vec<u16>,
}

impl Weight for Directory {
    fn weight(&self) -> usize {
        self.names.len() + DIRECTORY
    }
}

impl Directory {
    /// Learns what is in a block. Returns false if there is too much to remember.
    pub fn learn(&mut self, index: u32, data: &[u8]) -> bool {
        for record in records(data).filter(|record| record.ino != 0) {
            let ino = record.ino;
            let name = Name::new(record.name(data)).to_keep();
            // If the volume is damaged, there can be others with this name.
            self.names.entry(name).or_insert(Found { ino, index });
        }
        self.note_room(index, largest_room(data)) && self.names.len() <= MOST_NAMES
    }

    fn note_room(&mut self, index: u32, room: usize) -> bool {
        let index = index as usize;
        if index >= self.room.len() {
            let missing = index + 1 - self.room.len();
            if self.room.try_reserve(missing).is_err() {
                return false;
            }
            // Those in between are holes.
            self.room.resize(index + 1, 0);
        }
        self.room[index] = room as u16;
        true
    }
}

pub(crate) struct Names {
    known: Recent<Directory>,
    /// The directories that somebody reads now, and whether they have changed since.
    readers: Vec<(u64, u32, bool)>,
    next: u64,
}

impl Names {
    pub const fn new() -> Self {
        Self {
            known: Recent::new(MOST_NAMES),
            readers: Vec::new(),
            next: 0,
        }
    }

    /// Where a name leads, if it is there. Nothing is known about the directory without the outer
    /// `Option`.
    pub fn find(&mut self, ino: u32, name: &[u8]) -> Option<Option<Found>> {
        let names: &BTreeMap<Name, Found> = &self.known.get(ino)?.names;
        Some(names.get(&Name::new(name)).copied())
    }

    /// Whether a directory has only the entries for itself and the one above.
    pub fn is_empty(&mut self, ino: u32) -> Option<bool> {
        let names = &self.known.get(ino)?.names;
        Some(
            names
                .keys()
                .all(|name| matches!(&*name.whole, b"." | b".." | b"")),
        )
    }

    /// Has to be called before reading a directory, to remember it.
    pub fn begin(&mut self, ino: u32) -> u64 {
        self.next += 1;
        self.readers.push((self.next, ino, false));
        self.next
    }

    /// Remembers what somebody has read, unless it has changed since. The caller drops the result
    /// without the lock.
    pub fn finish(
        &mut self,
        reader: u64,
        directory: Option<Directory>,
    ) -> (Option<Directory>, Option<Gone<Directory>>) {
        let place = self
            .readers
            .iter()
            .position(|(number, ..)| *number == reader);
        let found = place.map(|place| self.readers.swap_remove(place));
        match (found, directory) {
            (Some((_, ino, false)), Some(directory)) => {
                (None, Some(self.known.insert(ino, directory)))
            }
            (_, directory) => (directory, None),
        }
    }

    /// Remembers a new directory.
    #[must_use]
    pub fn remember(&mut self, ino: u32, directory: Directory) -> Gone<Directory> {
        self.note_change(ino);
        self.known.insert(ino, directory)
    }

    #[must_use]
    pub fn forget(&mut self, ino: u32) -> Option<Directory> {
        self.note_change(ino);
        self.known.remove(ino)
    }

    fn note_change(&mut self, ino: u32) {
        for (_, other, has_changed) in &mut self.readers {
            *has_changed |= *other == ino;
        }
    }

    /// The first block with room for an entry. The outer `Option` is empty if the directory is not
    /// known, and the inner one if it has no room.
    pub fn block_with_room(&mut self, ino: u32, needed: usize) -> Option<Option<u32>> {
        let room = &self.known.get(ino)?.room;
        let index = room.iter().position(|room| usize::from(*room) >= needed);
        Some(index.map(|index| index as u32))
    }

    /// A name leads somewhere now, and its block has so much room. Returns what the caller has to
    /// drop.
    #[must_use]
    pub fn put(&mut self, ino: u32, name: &[u8], found: Found, room: usize) -> Option<Directory> {
        self.note_change(ino);
        let known = self.known.get(ino)?;
        known.names.insert(Name::new(name).to_keep(), found);
        let is_kept = known.note_room(found.index, room) && known.names.len() <= MOST_NAMES;
        self.known.grow(1);
        if is_kept {
            None
        } else {
            self.known.remove(ino)
        }
    }

    pub fn remove(&mut self, ino: u32, name: &[u8], index: u32, room: usize) {
        self.note_change(ino);
        if let Some(known) = self.known.get(ino) {
            known.names.remove(&Name::new(name).to_keep());
            known.note_room(index, room);
        }
    }
}

/// How much of an entry is free. One without a file is free as a whole.
pub(crate) fn room_in(record: &Record) -> usize {
    match record.ino {
        0 => record.len,
        _ => record.len - record_len(record.name_len),
    }
}

pub(crate) fn largest_room(data: &[u8]) -> usize {
    records(data)
        .map(|record| room_in(&record))
        .max()
        .unwrap_or(0)
}
