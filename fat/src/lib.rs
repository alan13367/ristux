//! Volumes with FAT12, FAT16, FAT32, or exFAT, as sticks and memory cards have them.
//!
//! The kernel mounts them with this, and programs make and check them. Nothing here knows either:
//! what a volume is on, and what a page is, comes from outside, and so does the time.
//!
//! These systems have no numbers for files. The number of one is the place of its entry in the
//! directory, and it keeps the number until the volume is closed, also if it moves.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

use alloc::{
    collections::BTreeMap,
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::cell::RefCell;

mod check;
mod clusters;
mod directory;
mod disk;
mod make;
mod names;
mod start;
mod times;


pub use check::Report;
use clusters::{Chain, Clusters};
pub use clusters::{Kind, Run};
use directory::{ENTRY, Format, Item, Listing, Node, Places};
use disk::{Stage, Store};
pub use disk::{Disk, PAGE, Page, Progress, Work, waiting_pages};
pub use make::{Wanted, make};
pub use start::{Start, probe};

/// The number of a file on its volume.
pub type Ino = u64;

/// The number of the first directory.
pub const ROOT: Ino = 1;
/// Numbers from here on belong to files whose place is the number of another one.
const EXTRA: Ino = 1 << 60;

/// The most bytes of a file in FAT.
const MOST_BYTES: u64 = u32::MAX as u64;
/// The most entries of a directory in FAT, and the most bytes in exFAT.
const MOST_ENTRIES: u32 = 65_536;
const MOST_NAMES_BYTES: u64 = 256 << 20;
/// So many names are kept in memory, of the directories that were used last.
const MOST_NAMES: usize = 100_000;
const MOST_LISTINGS: usize = 256;
/// How many zeros are written at once.
const ZEROS: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    NotFound,
    NotDirectory,
    IsDirectory,
    NotEmpty,
    Exists,
    /// These volumes cannot have such a name.
    WrongName,
    LongName,
    NoSpace,
    TooLarge,
    /// The bytes before have to be written first, with `fill`.
    Gap,
    NoMemory,
    ReadOnly,
    /// This is another file system, or one with something that is not known here.
    Unknown,
    Damaged,
    Disk,
}

pub type Result<T> = core::result::Result<T, Error>;

/// What is known about a file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Info {
    pub ino: Ino,
    pub is_directory: bool,
    /// The only right that these volumes know.
    pub is_read_only: bool,
    pub size: u64,
    /// What it takes on the disk, in bytes.
    pub room: u64,
    /// Whether it has a name.
    pub has_name: bool,
    /// Nanoseconds since 1970.
    pub created: u64,
    pub modified: u64,
    pub accessed: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stats {
    pub is_exfat: bool,
    pub cluster_bytes: u64,
    pub clusters: u64,
    pub free: u64,
}

fn number(bytes: &[u8]) -> u64 {
    let bytes = bytes.iter().rev();
    bytes.fold(0, |value, byte| value << 8 | u64::from(*byte))
}

fn buffer(len: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| Error::NoMemory)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

/// Writes zeros, where nothing else is worth keeping.
fn zeros<D: Disk, P: Page>(
    store: &mut Store<D, P>,
    stage: Stage,
    place: u64,
    len: u64,
) -> Result<()> {
    const NOTHING: [u8; 512] = [0; 512];
    let mut done = 0;
    while done < len {
        let count = (len - done).min(NOTHING.len() as u64);
        store.write(stage, place + done, &NOTHING[..count as usize], false)?;
        done += count;
    }
    Ok(())
}

/// Where a file is that is not where its number says.
enum Position {
    /// The place of its entry.
    At(u64),
    /// It has no name any more, but somebody still has it open.
    Gone(Node),
}

/// Where the first directory is.
#[derive(Clone, Copy)]
enum Root {
    /// A place and a size, before the clusters.
    Fixed(u64, u64),
    Chain(Chain),
}

pub struct Volume<D, P> {
    store: Store<D, P>,
    clusters: RefCell<Clusters>,
    format: Format,
    start: Start,
    root: Root,
    listings: RefCell<BTreeMap<Ino, Listing>>,
    /// Counts the uses of listings.
    uses: RefCell<u64>,
    positions: RefCell<Positions>,
    /// Files that somebody uses, and how often.
    open: BTreeMap<Ino, usize>,
    /// Files that do not exist any more. The caller empties this.
    deleted: Vec<Ino>,
    is_read_only: bool,
    /// The disk says that the volume is in use.
    is_marked: bool,
    /// It said so before, so somebody should check it.
    was_marked: bool,
}

#[derive(Default)]
struct Positions {
    /// Where files are that have moved, or have a number of their own.
    by_ino: BTreeMap<Ino, Position>,
    by_place: BTreeMap<u64, Ino>,
    last_extra: Ino,
    /// Which directory each directory is in.
    above: BTreeMap<Ino, Ino>,
    /// Entries of exFAT that do not follow each other, by the place of the first one.
    apart: BTreeMap<u64, Vec<u64>>,
}

impl Positions {
    fn ino(&mut self, place: u64) -> Ino {
        if let Some(ino) = self.by_place.get(&place) {
            return *ino;
        }
        let ino = place;
        if !self.by_ino.contains_key(&ino) {
            return ino;
        }
        self.last_extra += 1;
        let ino = EXTRA + self.last_extra;
        self.set(ino, place);
        ino
    }

    fn set(&mut self, ino: Ino, place: u64) {
        self.forget_place(ino);
        self.by_ino.insert(ino, Position::At(place));
        self.by_place.insert(place, ino);
    }

    fn forget_place(&mut self, ino: Ino) {
        if let Some(Position::At(place)) = self.by_ino.get(&ino) {
            self.by_place.remove(place);
        }
    }

    fn forget(&mut self, ino: Ino) {
        self.forget_place(ino);
        self.by_ino.remove(&ino);
        self.above.remove(&ino);
    }
}

impl<D: Disk, P: Page> Volume<D, P> {
    /// Opens a volume. `ahead` is what the local time is ahead of UTC, in seconds.
    pub fn open(disk: Arc<D>, is_read_only: bool, ahead: i64) -> Result<Self> {
        let start = Start::read(&*disk)?;
        let store = Store::new(disk, start.clusters, start.len, start.cluster_bytes);
        let kind = start.kind;
        let mut clusters = Clusters::new(
            kind,
            start.tables.clone(),
            start.count,
            start.cluster_bytes,
            start.clusters,
        );
        let root = match start.root {
            0 => Root::Fixed(start.root_place, start.clusters - start.root_place),
            first => Root::Chain(Chain { first, fixed: None }),
        };
        let mut volume = Self {
            is_marked: false,
            was_marked: false,
            format: Format {
                kind,
                ahead,
                upper: Vec::new(),
            },
            root,
            listings: RefCell::default(),
            uses: RefCell::default(),
            positions: RefCell::default(),
            open: BTreeMap::new(),
            deleted: Vec::new(),
            is_read_only,
            clusters: RefCell::new(Clusters::new(kind, Vec::new(), 0, 1, 0)),
            store,
            start,
        };
        volume.was_marked = volume.start.is_marked(&volume.store)?;
        volume.is_marked = volume.was_marked;
        if kind == Kind::ExFat {
            volume.clusters.replace(clusters);
            let lists = volume.with_listing(ROOT, |listing, _| (listing.bitmap, listing.upper))?;
            let (Some(bitmap), Some(upper)) = lists else {
                return Err(Error::Damaged);
            };
            let bitmap_runs = volume.runs_of(bitmap.0)?;
            let len: u64 = bitmap_runs.iter().map(|run| u64::from(run.count)).sum();
            if len * u64::from(volume.start.cluster_bytes) < bitmap.1 {
                return Err(Error::Damaged);
            }
            volume.format.upper = volume.read_upper(upper)?;
            // The names were compared without the list until now.
            volume.listings.borrow_mut().clear();
            clusters = volume
                .clusters
                .replace(Clusters::new(kind, Vec::new(), 0, 1, 0));
            clusters.bitmap = bitmap_runs;
        }
        clusters.count_free(&volume.store)?;
        volume.clusters.replace(clusters);
        volume.with_listing(ROOT, |_, _| ())?;
        Ok(volume)
    }

    fn runs_of(&self, first: u32) -> Result<Vec<Run>> {
        let chain = Chain { first, fixed: None };
        let mut clusters = self.clusters.borrow_mut();
        let mut runs = Vec::new();
        let mut index = 0;
        while let Some(run) = clusters.find(&self.store, chain, index, u32::MAX)? {
            index += run.count;
            runs.push(run);
        }
        Ok(runs)
    }

    /// Reads which large letters exFAT has for the small ones.
    fn read_upper(&self, (first, size): (u32, u64)) -> Result<Vec<u16>> {
        const LETTERS: usize = 65_536;
        if size == 0 || size > 2 * LETTERS as u64 || size % 2 != 0 {
            return Err(Error::Damaged);
        }
        let mut bytes = buffer(size as usize)?;
        let mut done = 0;
        for run in self.runs_of(first)? {
            let len = u64::from(run.count) * u64::from(self.start.cluster_bytes);
            let part = len.min(size - done);
            let place = self.clusters.borrow().place(run.first);
            self.store
                .read(place, &mut bytes[done as usize..(done + part) as usize])?;
            done += part;
        }
        if done < size {
            return Err(Error::Damaged);
        }
        let mut upper = Vec::new();
        upper
            .try_reserve_exact(LETTERS)
            .map_err(|_| Error::NoMemory)?;
        let mut units = bytes.chunks_exact(2).map(|unit| number(unit) as u16);
        while let Some(unit) = units.next() {
            // This stands for many letters that are their own large ones, if a number follows.
            let count = match unit {
                u16::MAX => units.next(),
                _ => None,
            };
            let start = upper.len();
            match count {
                Some(count) => {
                    let end = (start + usize::from(count)).min(LETTERS);
                    upper.extend((start..end).map(|unit| unit as u16));
                }
                None if start < LETTERS => upper.push(unit),
                None => return Err(Error::Damaged),
            }
        }
        Ok(upper)
    }

    pub fn label(&self) -> Result<Option<String>> {
        self.with_listing(ROOT, |listing, _| listing.label.clone())
    }

    pub fn start(&self) -> &Start {
        &self.start
    }

    /// Whether the volume was in use when the computer stopped, or a stick was pulled out.
    pub fn was_in_use(&self) -> bool {
        self.was_marked
    }

    pub fn stats(&self) -> Stats {
        let clusters = self.clusters.borrow();
        Stats {
            is_exfat: self.format.kind == Kind::ExFat,
            cluster_bytes: clusters.bytes.into(),
            clusters: clusters.count.into(),
            free: clusters.free().into(),
        }
    }

    // Saving

    /// Has to come before a change, so that memory cannot run out in the middle.
    pub fn prepare(&mut self) -> Result<()> {
        self.store.prepare()
    }

    pub fn progress(&self) -> (Arc<Progress>, u64) {
        self.store.progress()
    }

    pub fn is_saving(&self) -> bool {
        self.store.is_saving()
    }

    /// Whether there may be more room once the changes are saved.
    pub fn has_freed(&self) -> bool {
        self.store.has_freed()
    }

    /// Ends the running changes. The work that this returns must be done, without having the
    /// volume, and then given to `finish_saving`.
    pub fn begin_saving(&mut self) -> Result<Option<Work<D, P>>> {
        if self.is_saving() || !self.store.has_changes() {
            return Ok(None);
        }
        if !self.is_marked {
            self.start.mark(&mut self.store, true)?;
            self.is_marked = true;
        }
        Ok(self.store.begin())
    }

    pub fn finish_saving(&mut self, work: Work<D, P>, result: Result<()>) {
        let freed = self.store.finish(work, result);
        // What there is no memory for stays in the list.
        let _ = self
            .clusters
            .get_mut()
            .make_free(&mut self.store, freed);
    }

    /// Notes that the volume is complete, if nothing waits. This has to be saved like a change.
    pub fn begin_resting(&mut self) -> Result<Option<Work<D, P>>> {
        let is_busy = self.is_saving() || self.store.has_changes();
        if is_busy || !self.is_marked || self.was_marked || self.store.is_broken() {
            return Ok(None);
        }
        let clusters = self.clusters.get_mut();
        self.start
            .put_counts(&mut self.store, clusters.free(), clusters.next())?;
        self.start.mark(&mut self.store, false)?;
        self.is_marked = false;
        Ok(self.store.begin())
    }

    /// Saves everything, and waits for it. The volume is complete after that, and nobody may be
    /// saving it already.
    pub fn save(&mut self) -> Result<()> {
        loop {
            self.prepare()?;
            let work = match self.begin_saving()? {
                Some(work) => Some(work),
                None => self.begin_resting()?,
            };
            let Some(work) = work else {
                break;
            };
            let result = work.run();
            self.finish_saving(work, result);
            result?;
        }
        match self.store.is_broken() {
            true => Err(Error::Disk),
            false => Ok(()),
        }
    }

    // Numbers and places

    fn node(&self, ino: Ino) -> Result<Node> {
        if ino == ROOT {
            let mut node = Node::new(true, 0);
            if let Root::Chain(chain) = self.root {
                node.chain = chain;
            }
            return Ok(node);
        }
        let positions = self.positions.borrow();
        let place = match positions.by_ino.get(&ino) {
            Some(Position::Gone(node)) => return Ok(*node),
            Some(Position::At(place)) => *place,
            None if (ENTRY..EXTRA).contains(&ino) => ino,
            None => return Err(Error::NotFound),
        };
        let places = Places {
            first: place,
            all: positions.apart.get(&place).map(Vec::as_slice),
        };
        let mut node = directory::read_node(&self.store, &self.format, &places)?;
        if node.chain.first == 0 {
            node.chain = Chain::EMPTY;
        } else if node.chain.fixed.is_some() {
            let count = self.clusters.borrow().needed(node.size);
            node.chain.fixed = Some(u32::try_from(count).map_err(|_| Error::Damaged)?);
        }
        Ok(node)
    }

    fn put_node(&mut self, ino: Ino, node: &Node) -> Result<()> {
        if ino == ROOT {
            return Ok(());
        }
        let mut positions = self.positions.borrow_mut();
        let place = match positions.by_ino.get_mut(&ino) {
            Some(Position::Gone(old)) => {
                *old = *node;
                return Ok(());
            }
            Some(Position::At(place)) => *place,
            None => ino,
        };
        let places = Places {
            first: place,
            all: positions.apart.get(&place).map(Vec::as_slice),
        };
        directory::write_node(&mut self.store, &self.format, &places, node)
    }

    /// Calls something with the contents of a directory.
    fn with_listing<T>(
        &self,
        ino: Ino,
        f: impl FnOnce(&mut Listing, &Format) -> T,
    ) -> Result<T> {
        let mut listings = self.listings.borrow_mut();
        let used = {
            let mut uses = self.uses.borrow_mut();
            *uses += 1;
            *uses
        };
        if !listings.contains_key(&ino) {
            let parts = self.parts(ino)?;
            let listing = Listing::read(&self.store, &self.format, parts)?;
            let mut names: usize = listings.values().map(Listing::len).sum();
            names += listing.len();
            while names > MOST_NAMES || listings.len() >= MOST_LISTINGS {
                let oldest = listings.iter().min_by_key(|(_, listing)| listing.used);
                let Some(oldest) = oldest.map(|(ino, _)| *ino) else {
                    break;
                };
                names -= listings.remove(&oldest).map_or(0, |it| it.len());
            }
            listings.insert(ino, listing);
        }
        let listing = listings.get_mut(&ino).ok_or(Error::NoMemory)?;
        listing.used = used;
        Ok(f(listing, &self.format))
    }

    /// Where the entries of a directory are.
    fn parts(&self, ino: Ino) -> Result<Vec<(u64, u64)>> {
        let node = self.node(ino)?;
        if !node.is_directory() {
            return Err(Error::NotDirectory);
        }
        if let (ROOT, Root::Fixed(place, len)) = (ino, self.root) {
            return Ok([(place, len)].into());
        }
        let mut clusters = self.clusters.borrow_mut();
        let mut parts = Vec::new();
        let mut index = 0;
        while let Some(run) = clusters.find(&self.store, node.chain, index, u32::MAX)? {
            index += run.count;
            let len = u64::from(run.count) * u64::from(clusters.bytes);
            parts.push((clusters.place(run.first), len));
            if u64::from(index) * u64::from(clusters.bytes) > 2 * MOST_NAMES_BYTES {
                return Err(Error::Damaged);
            }
        }
        Ok(parts)
    }

    fn item(&self, directory: Ino, name: &str) -> Result<Option<(Item, Ino)>> {
        let found = self.with_listing(directory, |listing, format| {
            let item = listing.find(format, name)?;
            Some((item.clone(), listing.places(item)))
        })?;
        let Some((item, places)) = found else {
            return Ok(None);
        };
        let ino = self.note(directory, &item, places);
        Ok(Some((item, ino)))
    }

    /// Takes note of where a file is, and returns its number.
    fn note(&self, directory: Ino, item: &Item, places: Vec<u64>) -> Ino {
        let mut positions = self.positions.borrow_mut();
        let follows = |(index, place): (usize, &u64)| *place == places[0] + index as u64 * ENTRY;
        if self.format.kind == Kind::ExFat && !places.iter().enumerate().all(follows) {
            positions.apart.insert(item.place, places);
        }
        let ino = positions.ino(item.place);
        if item.is_directory {
            positions.above.insert(ino, directory);
        }
        ino
    }

    // Looking

    pub fn info(&self, ino: Ino) -> Result<Info> {
        let node = self.node(ino)?;
        let mut clusters = self.clusters.borrow_mut();
        let cluster = u64::from(clusters.bytes);
        let (is_directory, room) = match node.is_directory() {
            true => {
                let count = clusters.measure(&self.store, node.chain)?.0;
                (true, u64::from(count) * cluster)
            }
            // The size says it without looking at the table.
            false if node.chain.first == 0 => (false, 0),
            false => (false, clusters.needed(node.size) * cluster),
        };
        let positions = self.positions.borrow();
        Ok(Info {
            ino,
            is_directory,
            is_read_only: node.is_read_only(),
            size: if is_directory { room } else { node.size },
            room,
            has_name: !matches!(positions.by_ino.get(&ino), Some(Position::Gone(_))),
            created: node.created,
            modified: node.modified,
            accessed: node.accessed,
        })
    }

    /// Finds a file in a directory. `..` leads to the one above it.
    pub fn lookup(&self, directory: Ino, name: &str) -> Result<Option<Ino>> {
        match name {
            "." => return Ok(Some(directory)),
            ".." => {
                let above = &self.positions.borrow().above;
                return Ok(Some(above.get(&directory).copied().unwrap_or(ROOT)));
            }
            _ => {}
        }
        Ok(self.item(directory, name)?.map(|(_, ino)| ino))
    }

    /// The names in a directory, with their numbers, and whether they are directories.
    pub fn list(&self, directory: Ino) -> Result<Vec<(String, Ino, bool)>> {
        let items = self.with_listing(directory, |listing, _| {
            let mut items: Vec<(Item, Vec<u64>)> = Vec::new();
            items
                .try_reserve_exact(listing.len())
                .map_err(|_| Error::NoMemory)?;
            items.extend(
                listing
                    .items()
                    .map(|item| (item.clone(), listing.places(item))),
            );
            Ok(items)
        })??;
        let mut items: Vec<_> = items
            .into_iter()
            .map(|(item, places)| (item.slot, self.note(directory, &item, places), item))
            .collect();
        items.sort_by_key(|(slot, ..)| *slot);
        let items = items.into_iter();
        Ok(items
            .map(|(_, ino, item)| (item.name, ino, item.is_directory))
            .collect())
    }

    fn file(&self, ino: Ino) -> Result<Node> {
        let node = self.node(ino)?;
        match node.is_directory() {
            true => Err(Error::IsDirectory),
            false => Ok(node),
        }
    }

    pub fn read(&self, ino: Ino, offset: u64, output: &mut [u8]) -> Result<usize> {
        let node = self.file(ino)?;
        let left = node.size.saturating_sub(offset);
        let len = output
            .len()
            .min(usize::try_from(left).unwrap_or(usize::MAX));
        let written = node.written.saturating_sub(offset).min(len as u64) as usize;
        output[written..len].fill(0);
        let mut clusters = self.clusters.borrow_mut();
        let cluster = u64::from(clusters.bytes);
        let mut done = 0;
        while done < written {
            let at = offset + done as u64;
            let index = u32::try_from(at / cluster).map_err(|_| Error::Damaged)?;
            let skip = at % cluster;
            let wanted = (skip + (written - done) as u64).div_ceil(cluster);
            let most = u32::try_from(wanted).unwrap_or(u32::MAX);
            let run = clusters.find(&self.store, node.chain, index, most)?;
            let run = run.ok_or(Error::Damaged)?;
            let count = (u64::from(run.count) * cluster - skip).min((written - done) as u64);
            let place = clusters.place(run.first) + skip;
            self.store
                .read(place, &mut output[done..done + count as usize])?;
            done += count as usize;
        }
        Ok(len)
    }

    // Changing

    /// Whether something can change. A volume with damage must not get more of it.
    fn check_can_change(&self) -> Result<()> {
        match self.is_read_only {
            true => Err(Error::ReadOnly),
            false if self.store.is_broken() => Err(Error::Disk),
            false => Ok(()),
        }
    }

    /// Runs a change. After one that found damage, no more are possible.
    fn change<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.check_can_change()?;
        let result = f(self);
        if matches!(result, Err(Error::Damaged)) {
            self.is_read_only = true;
        }
        result
    }

    /// Returns how much was written, which is less than asked for if the disk is full. Gives
    /// `Gap` if something before is missing.
    pub fn write(&mut self, ino: Ino, offset: u64, input: &[u8], now: u64) -> Result<usize> {
        self.change(|volume| {
            let mut node = volume.file(ino)?;
            if offset > node.written {
                return Err(Error::Gap);
            }
            let result = volume.put_contents(&mut node, offset, input.len() as u64, Some(input));
            node.touch(now);
            // Clusters can have been added even if it failed.
            volume.put_node(ino, &node)?;
            result.map(|count| count as usize)
        })
    }

    /// Writes zeros after what was written until now, but not many at once. Returns how far it
    /// got. The file is as large as that then, or larger.
    pub fn fill(&mut self, ino: Ino, end: u64, now: u64) -> Result<u64> {
        self.change(|volume| {
            let mut node = volume.file(ino)?;
            if node.written >= end {
                return Ok(node.written);
            }
            let start = node.written;
            let len = (end - start).min(ZEROS);
            let result = volume.put_contents(&mut node, start, len, None);
            node.touch(now);
            volume.put_node(ino, &node)?;
            result.map(|_| node.written)
        })
    }

    /// Writes some bytes, or zeros. Changes the node in memory only.
    fn put_contents(
        &mut self,
        node: &mut Node,
        offset: u64,
        len: u64,
        input: Option<&[u8]>,
    ) -> Result<u64> {
        let end = offset.checked_add(len).ok_or(Error::TooLarge)?;
        if self.format.kind != Kind::ExFat && end > MOST_BYTES {
            return Err(Error::TooLarge);
        }
        let mut done = 0;
        while done < len {
            match self.put_part(node, offset + done, len - done, input.map(|it| &it[done as usize..]))
            {
                Ok(count) => {
                    done += count;
                    node.written = node.written.max(offset + done);
                    node.size = node.size.max(node.written);
                }
                Err(err) if done == 0 => return Err(err),
                Err(_) => break,
            }
        }
        Ok(done)
    }

    /// Writes as much as goes to clusters that follow each other.
    fn put_part(
        &mut self,
        node: &mut Node,
        offset: u64,
        len: u64,
        input: Option<&[u8]>,
    ) -> Result<u64> {
        let clusters = self.clusters.get_mut();
        let cluster = u64::from(clusters.bytes);
        let index = u32::try_from(offset / cluster).map_err(|_| Error::TooLarge)?;
        let skip = offset % cluster;
        let wanted = u32::try_from((skip + len).div_ceil(cluster)).unwrap_or(u32::MAX);
        let run = match clusters.find(&self.store, node.chain, index, wanted)? {
            Some(run) => run,
            None => {
                let (count, _) = clusters.measure(&self.store, node.chain)?;
                if count != index {
                    return Err(Error::Damaged);
                }
                clusters.extend(&mut self.store, &mut node.chain, wanted)?
            }
        };
        let count = (u64::from(run.count) * cluster - skip).min(len);
        let place = clusters.place(run.first) + skip;
        // With large clusters, a page belongs to one file, and what follows is not read.
        let page = PAGE as u64;
        let is_new = |at: u64| cluster >= page && at / page * page >= node.written;
        match input {
            Some(input) => {
                // The first page can have older contents, unlike the others after the end.
                let first = (page - offset % page).min(count);
                let (start, rest) = input[..count as usize].split_at(first as usize);
                self.store
                    .write(Stage::Contents, place, start, is_new(offset))?;
                let after = offset + first;
                self.store
                    .write(Stage::Contents, place + first, rest, is_new(after))?;
            }
            None => {
                const NOTHING: [u8; 512] = [0; 512];
                let mut done = 0;
                while done < count {
                    let part = (count - done).min(NOTHING.len() as u64);
                    let nothing = &NOTHING[..part as usize];
                    let is_new = is_new(offset + done);
                    self.store
                        .write(Stage::Contents, place + done, nothing, is_new)?;
                    done += part;
                }
            }
        }
        Ok(count)
    }

    /// Cuts a file off, or makes it longer. In FAT, `fill` has to do the latter if it is much.
    pub fn set_size(&mut self, ino: Ino, size: u64, now: u64) -> Result<()> {
        self.change(|volume| {
            let mut node = volume.file(ino)?;
            if size > node.size {
                let is_exfat = volume.format.kind == Kind::ExFat;
                if !is_exfat && size > MOST_BYTES {
                    return Err(Error::TooLarge);
                }
                if !is_exfat && size - node.size > ZEROS {
                    return Err(Error::Gap);
                }
                let result = match is_exfat {
                    true => volume.reserve(&mut node, size),
                    false => {
                        let start = node.written;
                        let len = size - start;
                        let done = volume.put_contents(&mut node, start, len, None);
                        done.and_then(|done| match done == len {
                            true => Ok(()),
                            false => Err(Error::NoSpace),
                        })
                    }
                };
                node.touch(now);
                volume.put_node(ino, &node)?;
                return result;
            }
            let clusters = volume.clusters.get_mut();
            let count = clusters.needed(size);
            let old = node.chain;
            clusters.cut(&mut volume.store, &mut node.chain, count as u32)?;
            debug_assert!(count > 0 || node.chain == Chain::EMPTY || old == node.chain);
            node.size = size;
            node.written = node.written.min(size);
            node.touch(now);
            volume.put_node(ino, &node)
        })
    }

    /// Gives a file of exFAT the clusters for a size.
    fn reserve(&mut self, node: &mut Node, size: u64) -> Result<()> {
        let clusters = self.clusters.get_mut();
        let needed = clusters.needed(size);
        let (mut count, _) = clusters.measure(&self.store, node.chain)?;
        let missing = needed.saturating_sub(count.into());
        if missing > clusters.free().into() {
            return Err(Error::NoSpace);
        }
        let cluster = u64::from(clusters.bytes);
        while u64::from(count) < needed {
            let most = (needed - u64::from(count)) as u32;
            let run = clusters.extend(&mut self.store, &mut node.chain, most)?;
            count += run.count;
            node.size = node.size.max((u64::from(count) * cluster).min(size));
        }
        node.size = size;
        Ok(())
    }

    pub fn set_read_only(&mut self, ino: Ino, is_read_only: bool) -> Result<()> {
        self.change(|volume| {
            let mut node = volume.node(ino)?;
            node.set_read_only(is_read_only);
            volume.put_node(ino, &node)
        })
    }

    pub fn set_times(
        &mut self,
        ino: Ino,
        accessed: Option<u64>,
        modified: Option<u64>,
    ) -> Result<()> {
        self.change(|volume| {
            let mut node = volume.node(ino)?;
            node.accessed = accessed.unwrap_or(node.accessed);
            node.modified = modified.unwrap_or(node.modified);
            volume.put_node(ino, &node)
        })
    }

    // Names

    /// Makes sure that a name has room in a directory.
    fn make_room(&mut self, directory: Ino, name: &str) -> Result<()> {
        let (has_room, capacity, slots) = self.with_listing(directory, |listing, format| {
            let slots = listing.slots(format, name)?;
            Ok((listing.has_room(slots), listing.capacity(), slots))
        })??;
        if has_room {
            return Ok(());
        }
        let is_exfat = self.format.kind == Kind::ExFat;
        let most = match is_exfat {
            true => (MOST_NAMES_BYTES / ENTRY) as u32,
            false => MOST_ENTRIES,
        };
        let is_fixed = directory == ROOT && matches!(self.root, Root::Fixed(..));
        if is_fixed || capacity + slots > most {
            return Err(Error::NoSpace);
        }
        // Small clusters can be too small for a long name.
        let mut added = 0;
        while added < slots {
            let mut node = self.node(directory)?;
            let clusters = self.clusters.get_mut();
            let run = clusters.extend(&mut self.store, &mut node.chain, 1)?;
            clusters.clear(&mut self.store, run.first)?;
            let (place, len) = (clusters.place(run.first), u64::from(clusters.bytes));
            if is_exfat {
                node.size += len;
                node.written = node.size;
            }
            match directory {
                ROOT => self.root = Root::Chain(node.chain),
                _ => self.put_node(directory, &node)?,
            }
            self.with_listing(directory, |listing, _| listing.add_part(place, len))?;
            added += (len / ENTRY) as u32;
        }
        Ok(())
    }

    /// Writes the entries of a file, for which there is room, and returns their place.
    fn add(&mut self, directory: Ino, name: &str, node: &Node) -> Result<(Item, Vec<u64>)> {
        let listings = self.listings.get_mut();
        let listing = listings.get_mut(&directory).ok_or(Error::NoMemory)?;
        let item = listing.insert(&mut self.store, &self.format, name, node)?;
        let places = listing.places(&item);
        Ok((item, places))
    }

    /// Removes the entries of a file.
    fn erase(&mut self, directory: Ino, item: &Item) -> Result<()> {
        self.with_listing(directory, |_, _| ())?;
        let listings = self.listings.get_mut();
        let listing = listings.get_mut(&directory).ok_or(Error::NoMemory)?;
        listing.erase(&mut self.store, &self.format, item)?;
        self.positions.get_mut().apart.remove(&item.place);
        Ok(())
    }

    /// The directory has changed.
    fn touch(&mut self, directory: Ino, now: u64) -> Result<()> {
        if directory == ROOT {
            return Ok(());
        }
        let mut node = self.node(directory)?;
        node.touch(now);
        self.put_node(directory, &node)
    }

    pub fn create(
        &mut self,
        directory: Ino,
        name: &str,
        is_directory: bool,
        now: u64,
    ) -> Result<Ino> {
        self.change(|volume| {
            if volume.item(directory, name)?.is_some() {
                return Err(Error::Exists);
            }
            if !volume.info(directory)?.has_name {
                return Err(Error::NotFound);
            }
            volume.make_room(directory, name)?;
            let mut node = Node::new(is_directory, now);
            if is_directory {
                volume.make_directory(directory, &mut node)?;
            }
            let (item, places) = match volume.add(directory, name, &node) {
                Ok(added) => added,
                Err(err) => {
                    let clusters = volume.clusters.get_mut();
                    let _ = clusters.cut(&mut volume.store, &mut node.chain, 0);
                    return Err(err);
                }
            };
            volume.touch(directory, now)?;
            Ok(volume.note(directory, &item, places))
        })
    }

    /// Gives a new directory its first cluster.
    fn make_directory(&mut self, above: Ino, node: &mut Node) -> Result<()> {
        let above = self.first_cluster(above)?;
        let clusters = self.clusters.get_mut();
        let run = clusters.extend(&mut self.store, &mut node.chain, 1)?;
        clusters.clear(&mut self.store, run.first)?;
        match self.format.kind {
            Kind::ExFat => {
                node.size = clusters.bytes.into();
                node.written = node.size;
                Ok(())
            }
            _ => {
                let place = clusters.place(run.first);
                let firsts = (run.first, above);
                directory::write_dots(&mut self.store, &self.format, place, firsts, node)
            }
        }
    }

    /// The first cluster as the entry `..` has it, which is 0 for the first directory.
    fn first_cluster(&self, directory: Ino) -> Result<u32> {
        match directory {
            ROOT => Ok(0),
            _ => Ok(self.node(directory)?.chain.first),
        }
    }

    pub fn unlink(&mut self, directory: Ino, name: &str, now: u64) -> Result<()> {
        self.change(|volume| {
            let (item, ino) = volume.item(directory, name)?.ok_or(Error::NotFound)?;
            if item.is_directory {
                return Err(Error::IsDirectory);
            }
            volume.remove(directory, &item, ino, now)
        })
    }

    pub fn remove_directory(&mut self, directory: Ino, name: &str, now: u64) -> Result<()> {
        self.change(|volume| {
            let (item, ino) = volume.item(directory, name)?.ok_or(Error::NotFound)?;
            volume.check_empty(&item, ino)?;
            volume.remove(directory, &item, ino, now)
        })
    }

    fn check_empty(&self, item: &Item, ino: Ino) -> Result<()> {
        if !item.is_directory {
            return Err(Error::NotDirectory);
        }
        match self.with_listing(ino, |listing, _| listing.len())? {
            0 => Ok(()),
            _ => Err(Error::NotEmpty),
        }
    }

    fn remove(&mut self, directory: Ino, item: &Item, ino: Ino, now: u64) -> Result<()> {
        let node = self.node(ino)?;
        self.erase(directory, item)?;
        self.listings.get_mut().remove(&ino);
        let positions = self.positions.get_mut();
        if self.open.contains_key(&ino) {
            positions.forget_place(ino);
            positions.by_ino.insert(ino, Position::Gone(node));
        } else {
            positions.forget(ino);
            self.destroy(ino, node)?;
        }
        self.touch(directory, now)
    }

    fn destroy(&mut self, ino: Ino, mut node: Node) -> Result<()> {
        self.deleted.push(ino);
        let clusters = self.clusters.get_mut();
        clusters.cut(&mut self.store, &mut node.chain, 0)
    }

    /// Gives a file another name or place, and removes what was there. The caller has made sure
    /// that a directory does not move into itself.
    pub fn rename(&mut self, from: (Ino, &str), to: (Ino, &str), now: u64) -> Result<()> {
        self.change(|volume| {
            let (source, ino) = volume.item(from.0, from.1)?.ok_or(Error::NotFound)?;
            let target = volume.item(to.0, to.1)?;
            // Another way to write the same name.
            let is_same = target.as_ref().is_some_and(|(_, other)| *other == ino);
            if is_same && source.name == names::trim(to.1) {
                return Ok(());
            }
            if let Some((item, other)) = &target
                && !is_same
            {
                match (source.is_directory, item.is_directory) {
                    (true, false) => return Err(Error::NotDirectory),
                    (false, true) => return Err(Error::IsDirectory),
                    (true, true) => volume.check_empty(item, *other)?,
                    (false, false) => {}
                }
            }
            if !volume.info(to.0)?.has_name {
                return Err(Error::NotFound);
            }
            volume.make_room(to.0, to.1)?;
            let node = volume.node(ino)?;
            if let Some((item, other)) = &target
                && !is_same
            {
                volume.remove(to.0, item, *other, now)?;
            }
            volume.erase(from.0, &source)?;
            // Making room for the one can have closed the other.
            volume.with_listing(to.0, |_, _| ())?;
            let (item, places) = volume.add(to.0, to.1, &node)?;
            volume.positions.get_mut().set(ino, item.place);
            volume.note(to.0, &item, places);
            if source.is_directory && from.0 != to.0 && volume.format.kind != Kind::ExFat {
                volume.put_above(&node, to.0)?;
            }
            volume.touch(from.0, now)?;
            volume.touch(to.0, now)
        })
    }

    /// The entry `..` of a directory of FAT, and its place.
    fn dots(&self, chain: &Chain) -> Result<(u64, [u8; ENTRY as usize])> {
        let place = self.clusters.borrow().place(chain.first) + ENTRY;
        let mut entry = [0; ENTRY as usize];
        self.store.read(place, &mut entry)?;
        Ok((place, entry))
    }

    fn has_dots(&self, chain: &Chain) -> Result<bool> {
        Ok(&self.dots(chain)?.1[..11] == b"..         ")
    }

    /// The first cluster of the directory above another one, as that says it.
    fn above_of(&self, chain: &Chain) -> Result<u32> {
        let (_, entry) = self.dots(chain)?;
        let high = match self.format.kind {
            Kind::Fat32 => number(&entry[20..22]) << 16,
            _ => 0,
        };
        Ok((high | number(&entry[26..28])) as u32)
    }

    /// Changes the entry `..` of a directory.
    fn put_above(&mut self, node: &Node, above: Ino) -> Result<()> {
        let first = self.first_cluster(above)?;
        if !self.has_dots(&node.chain)? {
            return Err(Error::Damaged);
        }
        let (place, mut entry) = self.dots(&node.chain)?;
        entry[20..22].copy_from_slice(&((first >> 16) as u16).to_le_bytes());
        entry[26..28].copy_from_slice(&(first as u16).to_le_bytes());
        self.store.write(Stage::Names, place, &entry, false)
    }

    // Open files

    /// Keeps a file until `release`, also if its name is removed.
    pub fn retain(&mut self, ino: Ino) {
        *self.open.entry(ino).or_insert(0) += 1;
    }

    pub fn release(&mut self, ino: Ino) -> Result<()> {
        let Some(count) = self.open.get_mut(&ino) else {
            return Ok(());
        };
        *count -= 1;
        if *count > 0 {
            return Ok(());
        }
        self.open.remove(&ino);
        let positions = self.positions.get_mut();
        if let Some(Position::Gone(node)) = positions.by_ino.get(&ino) {
            let node = *node;
            positions.forget(ino);
            self.destroy(ino, node)?;
        }
        Ok(())
    }

    pub fn is_in_use(&self) -> bool {
        !self.open.is_empty()
    }

    /// The files that were deleted since the last call.
    pub fn take_deleted(&mut self) -> Vec<Ino> {
        core::mem::take(&mut self.deleted)
    }
}
