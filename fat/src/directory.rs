//! What is in directories: the entries of FAT with their long names, and those of exFAT.

use alloc::{collections::BTreeMap, string::String, vec, vec::Vec};

use crate::{
    Error, Result, buffer,
    clusters::{Chain, Kind},
    disk::{Disk, Page, Stage, Store},
    names::{self, Short},
    number, times, zeros,
};

/// Every entry has this size, and a long name needs several.
pub const ENTRY: u64 = 32;
const SIZE: usize = ENTRY as usize;
/// The most entries of a name, with exFAT.
const MOST_SLOTS: usize = 21;

const READ_ONLY: u16 = 0x01;
const VOLUME: u16 = 0x08;
pub const DIRECTORY: u16 = 0x10;
const ARCHIVE: u16 = 0x20;
const LONG_NAME: u16 = 0x0f;

/// The first byte of an entry.
const END: u8 = 0;
const FREE: u8 = 0xe5;
/// In the number of the first entry of a long name.
const LAST_PART: u8 = 0x40;
/// Where the letters are in a part of a long name.
const LETTERS: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];

/// The types of entries of exFAT. Without the highest bit, they are free.
const IN_USE: u8 = 0x80;
const FILE: u8 = 0x85;
const STREAM: u8 = 0xc0;
const NAME: u8 = 0xc1;
/// The clusters follow each other, and the table does not know them.
const IS_FIXED: u8 = 2;
/// How many letters an entry has.
const PART: usize = 15;

/// What a volume knows about a file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Node {
    pub attributes: u16,
    pub chain: Chain,
    /// In bytes. A directory has none in FAT, and that of its clusters in exFAT.
    pub size: u64,
    /// Up to here, the contents were written. The rest reads as zeros.
    pub written: u64,
    pub created: u64,
    pub modified: u64,
    pub accessed: u64,
}

impl Node {
    pub fn new(is_directory: bool, now: u64) -> Self {
        Self {
            attributes: if is_directory { DIRECTORY } else { ARCHIVE },
            chain: Chain::EMPTY,
            size: 0,
            written: 0,
            created: now,
            modified: now,
            accessed: now,
        }
    }

    pub fn is_directory(&self) -> bool {
        self.attributes & DIRECTORY != 0
    }

    pub fn is_read_only(&self) -> bool {
        self.attributes & READ_ONLY != 0
    }

    pub fn set_read_only(&mut self, is_read_only: bool) {
        self.attributes = self.attributes & !READ_ONLY | u16::from(is_read_only);
    }

    /// Something in the file has changed.
    pub fn touch(&mut self, now: u64) {
        self.modified = now;
        self.accessed = now;
        if !self.is_directory() {
            self.attributes |= ARCHIVE;
        }
    }
}

/// How the entries of a volume are written.
#[derive(Clone)]
pub struct Format {
    pub kind: Kind,
    /// What the local time is ahead of UTC, in seconds.
    pub ahead: i64,
    /// For each letter of exFAT the large one.
    pub upper: Vec<u16>,
}

impl Format {
    fn is_exfat(&self) -> bool {
        self.kind == Kind::ExFat
    }

    /// Reads the entry of FAT with the short name, or the first two of exFAT.
    fn decode(&self, bytes: &[u8]) -> Node {
        let field = |at: usize, len: usize| number(&bytes[at..at + len]);
        if !self.is_exfat() {
            let time = |at, rest| times::decode(field(at, 4) as u32, rest, self.ahead);
            let high = match self.kind {
                Kind::Fat32 => field(20, 2) << 16,
                _ => 0,
            };
            let size = field(28, 4);
            return Node {
                attributes: u16::from(bytes[11]),
                chain: Chain {
                    first: (high | field(26, 2)) as u32,
                    fixed: None,
                },
                size,
                written: size,
                created: time(14, bytes[13]),
                modified: time(22, 0),
                accessed: times::decode((field(18, 2) as u32) << 16, 0, self.ahead),
            };
        }
        let time = |at, rest: u8, zone: u8| {
            // The distance to UTC in quarters of an hour, with a sign in seven bits.
            let ahead = match zone & 0x80 != 0 {
                true => i64::from((zone << 1) as i8 >> 1) * 900,
                false => self.ahead,
            };
            times::decode(field(at, 4) as u32, rest, ahead)
        };
        let stream = SIZE;
        let size = field(stream + 24, 8);
        Node {
            attributes: field(4, 2) as u16,
            chain: Chain {
                first: field(stream + 20, 4) as u32,
                // The caller knows how many these are.
                fixed: (bytes[stream + 1] & IS_FIXED != 0).then_some(0),
            },
            size,
            written: field(stream + 8, 8).min(size),
            created: time(8, bytes[20], bytes[22]),
            modified: time(12, bytes[21], bytes[23]),
            accessed: time(16, 0, bytes[24]),
        }
    }

    /// Changes what `decode` reads.
    fn encode(&self, node: &Node, bytes: &mut [u8]) {
        let mut put = |at: usize, len: usize, value: u64| {
            bytes[at..at + len].copy_from_slice(&value.to_le_bytes()[..len]);
        };
        let time = |nanos| {
            let (value, rest) = times::encode(nanos, self.ahead);
            (u64::from(value), u64::from(rest))
        };
        let (created, created_rest) = time(node.created);
        let (modified, modified_rest) = time(node.modified);
        let (accessed, _) = time(node.accessed);
        let first = u64::from(node.chain.first);
        if !self.is_exfat() {
            put(11, 1, node.attributes.into());
            put(13, 1, created_rest);
            put(14, 4, created);
            put(18, 2, accessed >> 16);
            put(20, 2, first >> 16);
            put(22, 4, modified);
            put(26, 2, first);
            put(28, 4, if node.is_directory() { 0 } else { node.size });
            return;
        }
        let zone = 0x80 | self.ahead.div_euclid(900) as u64 & 0x7f;
        put(4, 2, node.attributes.into());
        put(8, 4, created);
        put(12, 4, modified);
        put(16, 4, accessed);
        put(20, 1, created_rest);
        put(21, 1, modified_rest);
        put(22, 3, zone | zone << 8 | zone << 16);
        let is_fixed = u8::from(node.chain.fixed.is_some()) * IS_FIXED;
        put(SIZE + 1, 1, u64::from(1 | is_fixed));
        put(SIZE + 8, 8, node.written);
        put(SIZE + 20, 4, first);
        put(SIZE + 24, 8, node.size);
    }

    fn upper(&self, unit: u16) -> u16 {
        self.upper.get(usize::from(unit)).copied().unwrap_or(unit)
    }

    /// The name as it is compared. exFAT has its own list for that.
    fn key(&self, name: &str) -> String {
        if !self.is_exfat() {
            return names::fold(name);
        }
        let units = name.encode_utf16().map(|unit| self.upper(unit));
        let letters = char::decode_utf16(units).map(|it| it.unwrap_or(char::REPLACEMENT_CHARACTER));
        letters.collect()
    }

    fn name_sum(&self, units: &[u16]) -> u16 {
        let bytes = units.iter().flat_map(|unit| self.upper(*unit).to_le_bytes());
        bytes.fold(0u16, |sum, byte| {
            sum.rotate_right(1).wrapping_add(byte.into())
        })
    }
}

/// The sum over all entries of a file of exFAT.
fn set_sum(set: &[u8]) -> u16 {
    let bytes = set.iter().enumerate();
    let bytes = bytes.filter(|(at, _)| !matches!(at, 2 | 3));
    bytes.fold(0u16, |sum, (_, byte)| {
        sum.rotate_right(1).wrapping_add((*byte).into())
    })
}

/// A file or directory in a directory.
#[derive(Clone, Debug)]
pub struct Item {
    pub name: String,
    /// The first of its entries, and how many there are.
    pub slot: u32,
    pub slots: u32,
    /// The place of the entry with the size, which stands for the file.
    pub place: u64,
    pub is_directory: bool,
}

/// All that is known about a directory.
pub struct Listing {
    /// Where the entries are, in bytes.
    parts: Vec<(u64, u64)>,
    /// By their names for comparing.
    items: BTreeMap<String, Item>,
    /// Short names, and what they stand for.
    shorts: BTreeMap<Short, String>,
    /// Entries in the middle that are free: the first ones, and how many.
    gaps: BTreeMap<u32, u32>,
    /// After the last entry.
    end: u32,
    /// When somebody used it last.
    pub used: u64,
    /// The name of the volume, in the first directory.
    pub label: Option<String>,
    /// Where exFAT has its two lists: the first cluster and the size.
    pub bitmap: Option<(u32, u64)>,
    pub upper: Option<(u32, u64)>,
}

/// A name that is being put together from its entries.
#[derive(Default)]
struct Pieces {
    units: Vec<u16>,
    start: u32,
    /// How many parts are still missing.
    left: u8,
    sum: u8,
}

/// The entries of a file of exFAT that is being read.
#[derive(Default)]
struct Set {
    bytes: Vec<u8>,
    start: u32,
    len: usize,
}

impl Listing {
    pub fn read<D: Disk, P: Page>(
        store: &Store<D, P>,
        format: &Format,
        parts: Vec<(u64, u64)>,
    ) -> Result<Self> {
        const CHUNK: u64 = 64 * 1024;
        let mut listing = Self {
            parts,
            items: BTreeMap::new(),
            shorts: BTreeMap::new(),
            gaps: BTreeMap::new(),
            end: 0,
            used: 0,
            label: None,
            bitmap: None,
            upper: None,
        };
        let largest = listing.parts.iter().map(|(_, len)| *len).max();
        let mut bytes = buffer(largest.unwrap_or(0).min(CHUNK) as usize)?;
        let mut pieces = Pieces::default();
        let mut set = Set::default();
        let mut slot = 0;
        'all: for (start, len) in listing.parts.clone() {
            let mut done = 0;
            while done < len {
                let count = (len - done).min(CHUNK) as usize;
                store.read(start + done, &mut bytes[..count])?;
                for (index, entry) in bytes[..count].chunks_exact(SIZE).enumerate() {
                    if entry[0] == END {
                        break 'all;
                    }
                    let place = start + done + index as u64 * ENTRY;
                    match format.is_exfat() {
                        true => listing.take_exfat(format, slot, place, entry, &mut set),
                        false => listing.take_fat(format, slot, place, entry, &mut pieces),
                    }
                    slot += 1;
                }
                done += count as u64;
            }
        }
        listing.end = slot;
        Ok(listing)
    }

    fn add_gap(&mut self, slot: u32, slots: u32) {
        let (mut slot, mut slots) = (slot, slots);
        if let Some((before, count)) = self.gaps.range(..slot).next_back() {
            let (before, count) = (*before, *count);
            if before + count == slot {
                self.gaps.remove(&before);
                (slot, slots) = (before, slots + count);
            }
        }
        if let Some(count) = self.gaps.remove(&(slot + slots)) {
            slots += count;
        }
        self.gaps.insert(slot, slots);
    }

    fn take_fat(
        &mut self,
        format: &Format,
        slot: u32,
        place: u64,
        entry: &[u8],
        pieces: &mut Pieces,
    ) {
        if entry[0] == FREE {
            *pieces = Pieces::default();
            return self.add_gap(slot, 1);
        }
        let attributes = u16::from(entry[11]);
        if attributes & 0x3f == LONG_NAME {
            let part = entry[0] & !LAST_PART;
            if entry[0] & LAST_PART != 0 {
                *pieces = Pieces {
                    units: vec![0; usize::from(part) * LETTERS.len()],
                    start: slot,
                    left: part,
                    sum: entry[13],
                };
            }
            if part == 0 || part != pieces.left || entry[13] != pieces.sum {
                *pieces = Pieces::default();
                return;
            }
            pieces.left -= 1;
            let start = usize::from(pieces.left) * LETTERS.len();
            for (index, at) in LETTERS.iter().enumerate() {
                pieces.units[start + index] = number(&entry[*at..at + 2]) as u16;
            }
            return;
        }
        let pieces = core::mem::take(pieces);
        let Some(short) = entry.first_chunk::<11>() else {
            return;
        };
        if attributes & VOLUME != 0 {
            self.label = names::short_text(short, 0).or(self.label.take());
            return;
        }
        // The directory itself, and the one above it.
        if entry[0] == b'.' {
            return;
        }
        let is_whole = pieces.left == 0 && pieces.sum == names::short_sum(short);
        let long = names::text(&pieces.units).filter(|_| is_whole);
        let (start, name) = match long {
            Some(name) => (pieces.start, name),
            None => match names::short_text(short, entry[12]) {
                Some(name) => (slot, name),
                None => return,
            },
        };
        let key = format.key(&name);
        self.shorts.insert(*short, key.clone());
        // The first one counts if a damaged volume has two.
        self.items.entry(key).or_insert(Item {
            name,
            slot: start,
            slots: slot - start + 1,
            place,
            is_directory: attributes & DIRECTORY != 0,
        });
    }

    fn take_exfat(
        &mut self,
        format: &Format,
        slot: u32,
        place: u64,
        entry: &[u8],
        set: &mut Set,
    ) {
        let field = |at: usize, len: usize| number(&entry[at..at + len]);
        let kind = entry[0];
        let is_part = kind & 0x40 != 0;
        if kind & IN_USE == 0 {
            *set = Set::default();
            return self.add_gap(slot, 1);
        }
        match kind {
            FILE => {
                *set = Set {
                    bytes: Vec::new(),
                    start: slot,
                    len: (usize::from(entry[1]) + 1) * SIZE,
                };
                set.bytes.extend(place.to_le_bytes());
            }
            _ if is_part && !set.bytes.is_empty() => {}
            _ => {
                *set = Set::default();
                match kind {
                    0x81 => self.bitmap = Some((field(20, 4) as u32, field(24, 8))),
                    0x82 => self.upper = Some((field(20, 4) as u32, field(24, 8))),
                    0x83 => {
                        let units: Vec<u16> = entry[2..24]
                            .chunks_exact(2)
                            .map(|unit| number(unit) as u16)
                            .take(usize::from(entry[1]))
                            .collect();
                        self.label = names::text(&units);
                    }
                    _ => {}
                }
                return;
            }
        }
        set.bytes.extend(entry);
        // The place of the first entry is before all of them.
        if set.bytes.len() < 8 + set.len {
            return;
        }
        let set = core::mem::take(set);
        let (place, bytes) = set.bytes.split_at(8);
        let is_whole = bytes.len() >= 3 * SIZE
            && bytes[SIZE] == STREAM
            && u64::from(set_sum(bytes)) == number(&bytes[2..4]);
        if !is_whole {
            return;
        }
        let parts = bytes[2 * SIZE..].chunks_exact(SIZE);
        let parts = parts.filter(|part| part[0] == NAME);
        let units: Vec<u16> = parts
            .flat_map(|part| part[2..].chunks_exact(2))
            .map(|unit| number(unit) as u16)
            .take(usize::from(bytes[SIZE + 3]))
            .collect();
        let Some(name) = names::text(&units) else {
            return;
        };
        self.items.entry(format.key(&name)).or_insert(Item {
            name,
            slot: set.start,
            slots: (bytes.len() / SIZE) as u32,
            place: number(place),
            is_directory: number(&bytes[4..6]) as u16 & DIRECTORY != 0,
        });
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn items(&self) -> impl Iterator<Item = &Item> {
        self.items.values()
    }

    /// Finds a file by its long or its short name.
    pub fn find(&self, format: &Format, name: &str) -> Option<&Item> {
        let name = names::trim(name);
        let found = self.items.get(&format.key(name));
        found.or_else(|| {
            let short = names::exact_short(&name.to_ascii_uppercase())?;
            self.items.get(self.shorts.get(&short)?)
        })
    }

    /// The place of an entry.
    fn place(&self, slot: u32) -> Option<u64> {
        let mut rest = u64::from(slot) * ENTRY;
        for (start, len) in &self.parts {
            if rest < *len {
                return Some(start + rest);
            }
            rest -= len;
        }
        None
    }

    /// The places of all entries of a file.
    pub fn places(&self, item: &Item) -> Vec<u64> {
        let slots = item.slot..item.slot + item.slots;
        slots.filter_map(|slot| self.place(slot)).collect()
    }

    /// How many entries have room without more clusters.
    pub fn capacity(&self) -> u32 {
        let bytes: u64 = self.parts.iter().map(|(_, len)| len).sum();
        (bytes / ENTRY) as u32
    }

    /// Whether so many more entries that follow each other have room.
    pub fn has_room(&self, slots: u32) -> bool {
        self.gaps.values().any(|count| *count >= slots) || self.end + slots <= self.capacity()
    }

    pub fn add_part(&mut self, start: u64, len: u64) {
        match self.parts.last_mut() {
            Some((last, old)) if *last + *old == start => *old += len,
            _ => self.parts.push((start, len)),
        }
    }

    /// Writes the entries of a file, for which there is room.
    pub fn insert<D: Disk, P: Page>(
        &mut self,
        store: &mut Store<D, P>,
        format: &Format,
        name: &str,
        node: &Node,
    ) -> Result<Item> {
        let (entries, short) = self.entries(format, name, node)?;
        let slots = (entries.len() / SIZE) as u32;
        let gap = self.gaps.iter().find(|(_, count)| **count >= slots);
        let slot = match gap.map(|(start, count)| (*start, *count)) {
            Some((start, count)) => {
                self.gaps.remove(&start);
                if count > slots {
                    self.gaps.insert(start + slots, count - slots);
                }
                start
            }
            None if self.end + slots <= self.capacity() => {
                self.clear_after(store, self.end + slots)?;
                self.end += slots;
                self.end - slots
            }
            None => return Err(Error::NoSpace),
        };
        let item = Item {
            name: names::trim(name).into(),
            slot,
            slots,
            place: self
                .place(match format.is_exfat() {
                    true => slot,
                    false => slot + slots - 1,
                })
                .ok_or(Error::Damaged)?,
            is_directory: node.is_directory(),
        };
        for (place, entry) in self.places(&item).into_iter().zip(entries.chunks(SIZE)) {
            store.write(Stage::Names, place, entry, false)?;
        }
        let key = format.key(&item.name);
        if let Some(short) = short {
            self.shorts.insert(short, key.clone());
        }
        self.items.insert(key, item.clone());
        Ok(item)
    }

    /// Makes sure that nothing comes after the last entry. After a loss of power, old entries can
    /// be there, which would come back to life.
    fn clear_after<D: Disk, P: Page>(&self, store: &mut Store<D, P>, slot: u32) -> Result<()> {
        let mut first = [END];
        if let Some(place) = self.place(slot) {
            store.read(place, &mut first)?;
        }
        if first[0] == END {
            return Ok(());
        }
        let mut before = u64::from(slot) * ENTRY;
        for (start, len) in &self.parts {
            let skip = before.min(*len);
            zeros(store, Stage::Names, start + skip, len - skip)?;
            before -= skip;
        }
        Ok(())
    }

    /// How many entries a name needs.
    pub fn slots(&self, format: &Format, name: &str) -> Result<u32> {
        let units = names::units(name)?.len();
        let slots = match format.is_exfat() {
            true => 2 + units.div_ceil(PART),
            false if names::exact_short(names::trim(name)).is_some() => 1,
            false => 1 + units.div_ceil(LETTERS.len()),
        };
        Ok(slots as u32)
    }

    fn entries(
        &self,
        format: &Format,
        name: &str,
        node: &Node,
    ) -> Result<(Vec<u8>, Option<Short>)> {
        let units = names::units(name)?;
        let mut entries = Vec::with_capacity(MOST_SLOTS * SIZE);
        if format.is_exfat() {
            entries.resize(2 * SIZE, 0);
            entries[0] = FILE;
            entries[1] = 1 + units.len().div_ceil(PART) as u8;
            entries[SIZE] = STREAM;
            entries[SIZE + 3] = units.len() as u8;
            let sum = format.name_sum(&units);
            entries[SIZE + 4..SIZE + 6].copy_from_slice(&sum.to_le_bytes());
            for part in units.chunks(PART) {
                entries.extend([NAME, 0]);
                entries.extend(part.iter().flat_map(|unit| unit.to_le_bytes()));
                entries.resize(entries.len().next_multiple_of(SIZE), 0);
            }
            format.encode(node, &mut entries);
            let sum = set_sum(&entries);
            entries[2..4].copy_from_slice(&sum.to_le_bytes());
            return Ok((entries, None));
        }
        let name = names::trim(name);
        let is_taken = |short: &Short| self.shorts.contains_key(short);
        let exact = names::exact_short(name);
        let short = match exact {
            Some(short) => short,
            None => names::make_short(name, is_taken)?,
        };
        if exact.is_none() {
            let sum = names::short_sum(&short);
            let parts = units.chunks(LETTERS.len()).enumerate();
            let count = parts.len();
            for (index, part) in parts.rev() {
                let mut entry = [0; SIZE];
                let last = if index + 1 == count { LAST_PART } else { 0 };
                entry[0] = index as u8 + 1 | last;
                entry[11] = LONG_NAME as u8;
                entry[13] = sum;
                // A zero ends the name, and the rest is filled.
                let units = part.iter().copied().chain([0]);
                let units = units.chain(core::iter::repeat(0xffff));
                for (at, unit) in LETTERS.iter().zip(units) {
                    entry[*at..at + 2].copy_from_slice(&unit.to_le_bytes());
                }
                entries.extend(entry);
            }
        }
        let mut entry = [0; SIZE];
        entry[..11].copy_from_slice(&short);
        format.encode(node, &mut entry);
        entries.extend(entry);
        Ok((entries, Some(short)))
    }

    /// Frees the entries of a file.
    pub fn erase<D: Disk, P: Page>(
        &mut self,
        store: &mut Store<D, P>,
        format: &Format,
        item: &Item,
    ) -> Result<()> {
        for place in self.places(item) {
            let mut first = [0];
            store.read(place, &mut first)?;
            first[0] = match format.is_exfat() {
                true => first[0] & !IN_USE,
                false => FREE,
            };
            store.write(Stage::Names, place, &first, false)?;
        }
        let key = format.key(&item.name);
        self.items.remove(&key);
        self.shorts.retain(|_, other| *other != key);
        self.add_gap(item.slot, item.slots);
        Ok(())
    }
}

/// The places of the entries of a file. In most cases, they follow each other.
pub struct Places<'a> {
    pub first: u64,
    /// All of them, otherwise.
    pub all: Option<&'a [u64]>,
}

impl Places<'_> {
    fn get(&self, index: usize) -> Result<u64> {
        match self.all {
            Some(all) => all.get(index).copied().ok_or(Error::Damaged),
            None => Ok(self.first + index as u64 * ENTRY),
        }
    }
}

pub fn read_node<D: Disk, P: Page>(
    store: &Store<D, P>,
    format: &Format,
    places: &Places,
) -> Result<Node> {
    let mut bytes = [0; 2 * SIZE];
    let count = if format.is_exfat() { 2 } else { 1 };
    for (index, entry) in bytes.chunks_exact_mut(SIZE).enumerate().take(count) {
        store.read(places.get(index)?, entry)?;
    }
    Ok(format.decode(&bytes))
}

pub fn write_node<D: Disk, P: Page>(
    store: &mut Store<D, P>,
    format: &Format,
    places: &Places,
    node: &Node,
) -> Result<()> {
    if !format.is_exfat() {
        let mut entry = [0; SIZE];
        store.read(places.first, &mut entry)?;
        format.encode(node, &mut entry);
        return store.write(Stage::Names, places.first, &entry, false);
    }
    // The sum is over all entries.
    let mut first = [0; SIZE];
    store.read(places.first, &mut first)?;
    let count = (usize::from(first[1]) + 1).max(2);
    let mut set = buffer(count * SIZE)?;
    set[..SIZE].copy_from_slice(&first);
    for index in 1..count {
        let entry = &mut set[index * SIZE..][..SIZE];
        store.read(places.get(index)?, entry)?;
    }
    format.encode(node, &mut set);
    let sum = set_sum(&set);
    set[2..4].copy_from_slice(&sum.to_le_bytes());
    for (index, entry) in set.chunks_exact(SIZE).enumerate().take(2) {
        store.write(Stage::Names, places.get(index)?, entry, false)?;
    }
    Ok(())
}

/// The entries with which a directory of FAT begins: itself, and the one above it.
pub fn write_dots<D: Disk, P: Page>(
    store: &mut Store<D, P>,
    format: &Format,
    place: u64,
    (own, above): (u32, u32),
    node: &Node,
) -> Result<()> {
    for (index, (name, first)) in [(b".          ", own), (b"..         ", above)]
        .into_iter()
        .enumerate()
    {
        let mut entry = [0; SIZE];
        entry[..11].copy_from_slice(name);
        let node = Node {
            chain: Chain { first, fixed: None },
            ..*node
        };
        format.encode(&node, &mut entry);
        store.write(Stage::Names, place + index as u64 * ENTRY, &entry, false)?;
    }
    Ok(())
}
