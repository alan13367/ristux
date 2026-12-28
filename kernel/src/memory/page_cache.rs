//! The contents of files in memory.
//!
//! `read`, `write`, and mappings of a file all use the same pages, so they always agree.
//! A page stays until somebody needs the memory. Then the one goes that was not used for
//! the longest time and that no program has mapped. If all are mapped, programs lose them
//! first, and get back what they still use (`process::make_room`). A page that a program changed through
//! a mapping is dirty until it is written to the file. It cannot go before that.
//!
//! Only `fs` adds and removes pages, with the lock of the file system, which it can share, and that of
//! the file. Page faults only look, so they need no more than the spin lock here. It is taken last, just before
//! those of the frames and the heap.

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::ops::Range;

use super::{
    frame_allocator::{self, FRAME_SIZE, Frame, MAX_PHYSICAL_MEMORY},
    page::Page,
    paging::PagingError,
};
use crate::sync::spinlock::SpinLock;

/// Each page takes about 80 bytes of the kernel's heap. With 64 GiB, that is about 1.3 GiB.
const MAX_PAGES: usize = MAX_PHYSICAL_MEMORY / FRAME_SIZE;
const CHUNK: usize = 1024;
/// So many pages are looked at before others may take the lock.
const STEP: usize = 128;
/// So many pages are freed at a time, because more will be needed soon.
const BATCH: usize = 64;
const NONE: u32 = u32::MAX;

/// A file on any of the mounted volumes.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct FileKey {
    /// Never used again for another volume.
    pub volume: u32,
    pub ino: u64,
}

struct Entry {
    /// `None` if this place is free. `newer` then leads to the next free one.
    page: Option<Page>,
    file: FileKey,
    index: u64,
    /// The neighbors in the order of use.
    older: u32,
    newer: u32,
}

/// The places of the pages. They do not move when there are more of them.
struct Entries(Vec<Box<[Entry]>>);

impl core::ops::Index<u32> for Entries {
    type Output = Entry;

    fn index(&self, place: u32) -> &Entry {
        &self.0[place as usize / CHUNK][place as usize % CHUNK]
    }
}

impl core::ops::IndexMut<u32> for Entries {
    fn index_mut(&mut self, place: u32) -> &mut Entry {
        &mut self.0[place as usize / CHUNK][place as usize % CHUNK]
    }
}

struct Cache {
    files: BTreeMap<FileKey, BTreeMap<u64, u32>>,
    dirty: BTreeSet<(FileKey, u64)>,
    entries: Entries,
    count: usize,
    free: u32,
    oldest: u32,
    newest: u32,
}

static CACHE: SpinLock<Cache> = SpinLock::new(Cache::new());

impl Cache {
    const fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            dirty: BTreeSet::new(),
            entries: Entries(Vec::new()),
            count: 0,
            free: NONE,
            oldest: NONE,
            newest: NONE,
        }
    }

    fn find(&self, file: FileKey, index: u64) -> Option<u32> {
        self.files.get(&file)?.get(&index).copied()
    }

    /// Takes a page out of the order of use.
    fn unlink(&mut self, place: u32) {
        let Entry { older, newer, .. } = self.entries[place];
        match older {
            NONE => self.oldest = newer,
            older => self.entries[older].newer = newer,
        }
        match newer {
            NONE => self.newest = older,
            newer => self.entries[newer].older = older,
        }
    }

    fn link_as_newest(&mut self, place: u32) {
        let older = self.newest;
        self.entries[place].older = older;
        self.entries[place].newer = NONE;
        match older {
            NONE => self.oldest = place,
            older => self.entries[older].newer = place,
        }
        self.newest = place;
    }

    fn touch(&mut self, place: u32) {
        if self.newest != place {
            self.unlink(place);
            self.link_as_newest(place);
        }
    }

    fn get(&mut self, file: FileKey, index: u64) -> Result<Option<Page>, PagingError> {
        let Some(place) = self.find(file, index) else {
            return Ok(None);
        };
        self.touch(place);
        self.entries[place]
            .page
            .as_ref()
            .map(Page::share)
            .transpose()
    }

    /// A place for one more page.
    fn free_place(&mut self) -> Result<u32, PagingError> {
        if self.free == NONE {
            let first = (self.entries.0.len() * CHUNK) as u32;
            let mut chunk = Vec::new();
            chunk
                .try_reserve_exact(CHUNK)
                .and_then(|()| self.entries.0.try_reserve(1))
                .map_err(|_| PagingError::OutOfFrames)?;
            chunk.extend((1..=CHUNK as u32).map(|next| Entry {
                page: None,
                file: FileKey { volume: 0, ino: 0 },
                index: 0,
                older: NONE,
                newer: if next < CHUNK as u32 {
                    first + next
                } else {
                    NONE
                },
            }));
            self.entries.0.push(chunk.into_boxed_slice());
            self.free = first;
        }
        let place = self.free;
        self.free = self.entries[place].newer;
        Ok(place)
    }

    fn insert(&mut self, file: FileKey, index: u64, page: Page) -> Result<(), PagingError> {
        let place = self.free_place()?;
        let entry = &mut self.entries[place];
        entry.page = Some(page);
        entry.file = file;
        entry.index = index;
        self.link_as_newest(place);
        self.files.entry(file).or_default().insert(index, place);
        self.count += 1;
        Ok(())
    }

    /// Takes the page at a place out. The caller has removed it from `files`.
    fn take(&mut self, place: u32) -> Option<Page> {
        self.unlink(place);
        let entry = &mut self.entries[place];
        let page = entry.page.take();
        entry.newer = self.free;
        self.dirty.remove(&(entry.file, entry.index));
        self.free = place;
        self.count -= 1;
        page
    }

    fn remove(&mut self, file: FileKey, index: u64) -> Option<Page> {
        let pages = self.files.get_mut(&file)?;
        let place = pages.remove(&index)?;
        if pages.is_empty() {
            self.files.remove(&file);
        }
        self.take(place)
    }

    fn dirty_in(&self, file: FileKey, range: Range<u64>) -> impl Iterator<Item = u64> {
        self.dirty
            .range((file, range.start)..(file, range.end.max(range.start)))
            .map(|(_, index)| *index)
    }
}

/// Finds a page, for a caller who then has it, too.
pub fn get(file: FileKey, index: u64) -> Result<Option<Page>, PagingError> {
    CACHE.lock().get(file, index)
}

/// Finds pages that follow each other, as far as they are there.
pub fn get_many(file: FileKey, first: u64, pages: &mut [Option<Page>]) {
    let mut cache = CACHE.lock();
    for (index, page) in (first..).zip(pages) {
        *page = cache.get(file, index).ok().flatten();
    }
}

/// Whether a page is there, and is in this frame.
pub fn has_frame(file: FileKey, index: u64, frame: Frame) -> bool {
    let cache = CACHE.lock();
    cache
        .find(file, index)
        .and_then(|place| cache.entries[place].page.as_ref())
        .is_some_and(|page| page.frame() == frame)
}

/// Whether any page of a file is there.
pub fn has_file(file: FileKey) -> bool {
    CACHE.lock().files.contains_key(&file)
}

/// Calls `f` with a page, if it is there.
fn with_page(file: FileKey, index: u64, f: impl FnOnce(&Page)) -> bool {
    let mut cache = CACHE.lock();
    let Some(place) = cache.find(file, index) else {
        return false;
    };
    cache.touch(place);
    cache.entries[place].page.as_ref().map(f).is_some()
}

/// Copies from a page, if it is there.
pub fn read(file: FileKey, index: u64, offset: usize, output: &mut [u8]) -> bool {
    with_page(file, index, |page| page.read(offset, output))
}

/// Copies to a page, if it is there.
pub fn write(file: FileKey, index: u64, offset: usize, input: &[u8]) -> bool {
    with_page(file, index, |page| page.write(offset, input))
}

/// Fills a range of bytes with zeros, where pages are there. The range can be far larger
/// than the memory.
pub fn clear(file: FileKey, bytes: Range<u64>) {
    const PAGE: u64 = FRAME_SIZE as u64;

    let mut pages = bytes.start / PAGE..bytes.end.div_ceil(PAGE);
    while !pages.is_empty() {
        // Few at a time, because interrupts are off meanwhile.
        let cache = CACHE.lock();
        let Some(places) = cache.files.get(&file) else {
            return;
        };
        let mut count = 0;
        for (&index, &place) in places.range(pages.clone()).take(STEP) {
            count += 1;
            pages.start = index + 1;
            if let Some(page) = &cache.entries[place].page {
                let start = bytes.start.saturating_sub(index * PAGE);
                let end = PAGE.min(bytes.end - index * PAGE);
                page.clear(start as usize, (end - start) as usize);
            }
        }
        if count < STEP {
            return;
        }
    }
}

pub fn contains(file: FileKey, index: u64) -> bool {
    CACHE.lock().find(file, index).is_some()
}

/// Adds a page that is not there yet.
/// If somebody else was faster, that page stays. Returns the one that is there.
pub fn insert(file: FileKey, index: u64, page: Page) -> Result<Page, PagingError> {
    if CACHE.lock().count >= MAX_PAGES && reclaim(BATCH) == 0 {
        return Err(PagingError::OutOfFrames);
    }
    let mut cache = CACHE.lock();
    if let Some(known) = cache.get(file, index)? {
        return Ok(known);
    }
    let own = page.share()?;
    cache.insert(file, index, page)?;
    Ok(own)
}

/// Remembers that a page has to be written to its file. Returns false if it is not there.
pub fn mark_dirty(file: FileKey, index: u64) -> bool {
    let mut cache = CACHE.lock();
    let is_there = cache.find(file, index).is_some();
    if is_there {
        cache.dirty.insert((file, index));
    }
    is_there
}

pub fn mark_clean(file: FileKey, index: u64) {
    CACHE.lock().dirty.remove(&(file, index));
}

/// The first dirty page of a range.
pub fn next_dirty(file: FileKey, range: Range<u64>) -> Option<u64> {
    CACHE.lock().dirty_in(file, range).next()
}

/// The first file after `last` that has dirty pages.
pub fn next_dirty_file(last: Option<FileKey>) -> Option<FileKey> {
    let cache = CACHE.lock();
    let mut after = match last {
        Some(file) => cache.dirty.range((file, u64::MAX)..),
        None => cache.dirty.range(..),
    };
    after.next().map(|(file, _)| *file)
}

/// Forgets the pages of a file from a number on, also if they are dirty.
pub fn remove_from(file: FileKey, first: u64) {
    loop {
        // Few at a time, because interrupts are off meanwhile.
        let mut removed = [const { None }; STEP];
        let mut cache = CACHE.lock();
        for slot in &mut removed {
            let last = cache
                .files
                .get(&file)
                .and_then(|pages| pages.range(first..).next_back());
            let Some((&index, _)) = last else {
                return;
            };
            *slot = cache.remove(file, index);
        }
    }
}

/// Forgets everything about a volume that is no longer there.
pub fn remove_volume(volume: u32) {
    loop {
        let start = FileKey { volume, ino: 0 };
        let next = CACHE
            .lock()
            .files
            .range(start..)
            .next()
            .map(|(file, _)| *file)
            .filter(|file| file.volume == volume);
        match next {
            Some(file) => remove_from(file, 0),
            None => return,
        }
    }
}

/// Frees memory by forgetting pages that nobody uses now, the oldest first. Returns how
/// many went.
pub fn reclaim(wanted: usize) -> usize {
    let mut freed = 0;
    // Each page gets one chance to go.
    let mut left = CACHE.lock().count;
    while freed < wanted && left > 0 {
        let mut cache = CACHE.lock();
        for _ in 0..STEP {
            let place = cache.oldest;
            if place == NONE {
                // Other CPUs have freed the rest meanwhile.
                return freed;
            }
            if left == 0 || freed == wanted {
                break;
            }
            left -= 1;
            let entry = &cache.entries[place];
            let (file, index) = (entry.file, entry.index);
            let is_unused = entry.page.as_ref().is_some_and(Page::is_only_one);
            if is_unused && !cache.dirty.contains(&(file, index)) {
                drop(cache.remove(file, index));
                freed += 1;
            } else {
                cache.touch(place);
            }
        }
    }
    freed
}

#[derive(Clone, Copy)]
pub struct Stats {
    pub pages: usize,
    pub dirty: usize,
}

pub fn stats() -> Stats {
    let cache = CACHE.lock();
    Stats {
        pages: cache.count,
        dirty: cache.dirty.len(),
    }
}

/// Whether changed pages fill so much of the memory that they should be written before
/// there are more.
pub fn has_too_many_dirty() -> bool {
    let Stats { pages, dirty } = stats();
    dirty > BATCH && dirty > frame_allocator::stats().free_frames + pages - dirty
}

pub fn self_test() {
    const PAGES: u64 = 40;
    let file = |ino| FileKey {
        volume: u32::MAX,
        ino,
    };
    let get = |ino, index| get(file(ino), index).expect("cannot share a page");
    let number = |page: &Page| {
        let mut bytes = [0; 8];
        page.read(8, &mut bytes);
        u64::from_le_bytes(bytes)
    };
    let free_before = frame_allocator::stats().free_frames;

    for ino in 1..=2 {
        for index in 0..PAGES {
            let page = Page::new().expect("no page");
            page.write(8, &(ino * 1000 + index).to_le_bytes());
            insert(file(ino), index, page).expect("cannot insert a page");
        }
    }
    assert_eq!(stats().pages, 2 * PAGES as usize);
    for index in 0..PAGES {
        assert_eq!(get(2, index).as_ref().map(number), Some(2000 + index));
    }
    assert!(get(1, PAGES).is_none() && get(3, 0).is_none());

    // Used, dirty, and mapped pages stay longer than others.
    let mapped = get(1, 1).expect("lost a page");
    assert!(mark_dirty(file(1), 2) && !mark_dirty(file(1), PAGES));
    drop(get(1, 3));
    assert_eq!(reclaim(PAGES as usize - 3), PAGES as usize - 3);
    let left = (0..PAGES).filter(|index| contains(file(1), *index));
    assert!(left.eq([1, 2, 3]), "the wrong pages were freed");
    assert_eq!(number(&mapped), 1001);
    clear(file(1), 4096 + 9..4096 + 11);
    assert_eq!(number(&mapped), 1001 % 256);
    clear(file(1), 5000..u64::MAX);
    assert_eq!(get(1, 3).as_ref().map(number), Some(0));
    assert_eq!(number(&mapped), 1001 % 256);
    assert_eq!(reclaim(usize::MAX), PAGES as usize + 1);
    assert!(contains(file(1), 1) && contains(file(1), 2) && !contains(file(2), 0));

    assert_eq!(next_dirty_file(None), Some(file(1)));
    assert_eq!(next_dirty_file(Some(file(1))), None);
    assert_eq!(next_dirty(file(1), 0..PAGES), Some(2));
    assert_eq!(next_dirty(file(1), 3..PAGES), None);
    mark_clean(file(1), 2);
    assert_eq!(next_dirty(file(1), 0..PAGES), None);
    remove_from(file(1), 2);
    assert!(contains(file(1), 1) && !contains(file(1), 2));
    remove_volume(u32::MAX);
    assert_eq!(stats().pages, 0);
    drop(mapped);
    assert_eq!(
        frame_allocator::stats().free_frames,
        free_before,
        "the page cache loses memory"
    );
    assert_eq!(FRAME_SIZE, 4096);
    crate::println!("Page cache self-test passed: order of use, dirty and mapped pages.");
}
