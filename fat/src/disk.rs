//! What a volume is on, and the changes that wait for being written.
//!
//! These volumes have no journal. So changes are written in an order in which a volume is never
//! worse than incomplete when somebody pulls the stick out: first contents of files, then the
//! clusters that belong to them, and then the directories that name them. What a file gave back is
//! only free after that. The worst that can happen is that clusters belong to nothing.

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    mem,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use crate::{Error, Result, buffer, clusters::Run};

/// A part of a disk. All places are in bytes from its start.
pub trait Disk {
    fn len(&self) -> u64;
    fn read(&self, place: u64, output: &mut [u8]) -> Result<()>;
    fn write(&self, place: u64, input: &[u8]) -> Result<()>;
    /// Returns when all that was written would survive a loss of power.
    fn flush(&self) -> Result<()>;
}

/// Memory for `PAGE` bytes.
pub trait Page: Sized {
    /// Nothing if there is no memory.
    fn new() -> Option<Self>;
    fn read(&self, start: usize, output: &mut [u8]);
    fn write(&mut self, start: usize, input: &[u8]);
}

pub const PAGE: usize = 4096;

/// How much is written at once.
const MOST: usize = 256 * 1024;
/// Pages for the time when there is no memory, so that a change does not end in the middle.
const RESERVE: usize = 64;
/// Contents of files leave this many of them.
const FOR_NAMES: usize = 32;

/// How many pages wait for being written, on all volumes.
static WAITING: AtomicUsize = AtomicUsize::new(0);

pub fn waiting_pages() -> usize {
    WAITING.load(Ordering::Relaxed)
}

/// The order in which changes are written.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Stage {
    /// The note that the volume is in use.
    Mark,
    /// Clusters that a directory got. Nothing leads there yet.
    New,
    Contents,
    Clusters,
    Names,
}

const STAGES: usize = 5;

struct Changes<P> {
    stages: [BTreeMap<u64, P>; STAGES],
    /// Clusters that nothing has any more, once this is on the disk.
    freed: Vec<Run>,
}

impl<P> Default for Changes<P> {
    fn default() -> Self {
        Self {
            stages: Default::default(),
            freed: Vec::new(),
        }
    }
}

impl<P> Changes<P> {
    fn len(&self) -> usize {
        self.stages.iter().map(BTreeMap::len).sum()
    }

    fn is_empty(&self) -> bool {
        self.len() == 0 && self.freed.is_empty()
    }

    fn page(&self, number: u64) -> Option<&P> {
        self.stages.iter().find_map(|stage| stage.get(&number))
    }
}

impl<P> Drop for Changes<P> {
    fn drop(&mut self) {
        WAITING.fetch_sub(self.len(), Ordering::Relaxed);
    }
}

/// How far a volume was saved, for those who wait for it without having the volume.
#[derive(Default)]
pub struct Progress {
    saved: AtomicU64,
    is_broken: AtomicBool,
}

impl Progress {
    /// Whether the changes up to a number are safe, or an error if they never will be.
    pub fn check(&self, number: u64) -> Option<Result<()>> {
        if self.saved.load(Ordering::Acquire) >= number {
            return Some(Ok(()));
        }
        let is_broken = self.is_broken.load(Ordering::Acquire);
        is_broken.then_some(Err(Error::Disk))
    }
}

/// Where the pages of a volume are. The first cluster begins with a page.
#[derive(Clone, Copy)]
struct Grid {
    /// How many bytes of the first page are before the volume.
    before: u64,
    len: u64,
}

impl Grid {
    fn page(self, place: u64) -> (u64, usize) {
        let place = place + self.before;
        (place / PAGE as u64, (place % PAGE as u64) as usize)
    }

    /// The part of a page that is on the volume: where it is, and where that is in the page.
    fn part(self, number: u64) -> (u64, core::ops::Range<usize>) {
        let start = number * PAGE as u64;
        let skip = self.before.saturating_sub(start) as usize;
        let place = start + skip as u64 - self.before;
        let len = (self.len.saturating_sub(place)).min((PAGE - skip) as u64) as usize;
        (place, skip..skip + len)
    }
}

pub struct Store<D, P> {
    disk: Arc<D>,
    grid: Grid,
    /// No page belongs to two clusters.
    has_large_clusters: bool,
    running: Changes<P>,
    saving: Option<Arc<Changes<P>>>,
    reserve: Vec<P>,
    /// The number of the running changes.
    number: u64,
    progress: Arc<Progress>,
}

impl<D: Disk, P: Page> Store<D, P> {
    /// `start` is a place at which a page begins.
    pub fn new(disk: Arc<D>, start: u64, len: u64, cluster_bytes: u32) -> Self {
        Self {
            disk,
            has_large_clusters: cluster_bytes as usize >= PAGE,
            grid: Grid {
                before: (PAGE as u64 - start % PAGE as u64) % PAGE as u64,
                len,
            },
            running: Changes::default(),
            saving: None,
            reserve: Vec::new(),
            number: 1,
            progress: Arc::default(),
        }
    }

    pub fn is_broken(&self) -> bool {
        self.progress.is_broken.load(Ordering::Relaxed)
    }

    pub fn progress(&self) -> (Arc<Progress>, u64) {
        let last = self.number - u64::from(self.running.is_empty());
        (self.progress.clone(), last)
    }

    pub fn has_changes(&self) -> bool {
        !self.running.is_empty()
    }

    pub fn is_saving(&self) -> bool {
        self.saving.is_some()
    }

    /// Has to come before a change, which must not begin if this gives an error.
    pub fn prepare(&mut self) -> Result<()> {
        while self.reserve.len() < RESERVE {
            match P::new() {
                Some(page) => self.reserve.push(page),
                None if self.reserve.len() >= FOR_NAMES => break,
                None => return Err(Error::NoMemory),
            }
        }
        Ok(())
    }

    pub fn read(&self, place: u64, output: &mut [u8]) -> Result<()> {
        let end = place.checked_add(output.len() as u64);
        if end.is_none_or(|end| end > self.grid.len) {
            return Err(Error::Damaged);
        }
        let sets = || self.saving.iter().map(|saving| &**saving);
        let sets = || sets().chain([&self.running]);
        let (first, skip) = self.grid.page(place);
        if skip + output.len() <= PAGE {
            // The newest one, if any.
            match sets().rev().find_map(|set| set.page(first)) {
                Some(page) => page.read(skip, output),
                None => self.disk.read(place, output)?,
            }
            return Ok(());
        }
        self.disk.read(place, output)?;
        let last = self.grid.page(place + output.len() as u64 - 1).0;
        for set in sets() {
            for stage in &set.stages {
                for (number, page) in stage.range(first..=last) {
                    let start = (number * PAGE as u64).max(place + self.grid.before);
                    let from = (start % PAGE as u64) as usize;
                    let at = (start - place - self.grid.before) as usize;
                    let len = (PAGE - from).min(output.len() - at);
                    page.read(from, &mut output[at..at + len]);
                }
            }
        }
        Ok(())
    }

    /// With `is_new`, what the first page has besides the input is not worth reading.
    pub fn write(&mut self, stage: Stage, place: u64, input: &[u8], is_new: bool) -> Result<()> {
        if self.is_broken() {
            return Err(Error::Disk);
        }
        let end = place.checked_add(input.len() as u64);
        if end.is_none_or(|end| end > self.grid.len) {
            return Err(Error::Damaged);
        }
        let mut done = 0;
        while done < input.len() {
            let (number, skip) = self.grid.page(place + done as u64);
            let part = &input[done..input.len().min(done + PAGE - skip)];
            let is_new = is_new || part.len() == PAGE;
            self.page_for(stage, number, is_new)?.write(skip, part);
            done += part.len();
        }
        Ok(())
    }

    /// The page in the running changes, which may be new there.
    fn page_for(&mut self, stage: Stage, number: u64, is_new: bool) -> Result<&mut P> {
        let mut stages = self.running.stages.iter();
        let old = stages.position(|stage| stage.contains_key(&number));
        let stage = match old {
            // The mark comes first, whatever else is in its page. Otherwise, the later one counts.
            Some(old) if old == Stage::Mark as usize || stage == Stage::Mark => 0,
            // What comes into a new cluster belongs to its first contents.
            Some(old) if old == Stage::New as usize && self.has_large_clusters => old,
            Some(old) => old.max(stage as usize),
            None => stage as usize,
        };
        if old != Some(stage) {
            let page = match old {
                Some(old) => self.running.stages[old].remove(&number),
                None => {
                    let page = self.new_page(stage, number, is_new)?;
                    WAITING.fetch_add(1, Ordering::Relaxed);
                    Some(page)
                }
            };
            if let Some(page) = page {
                self.running.stages[stage].insert(number, page);
            }
        }
        let page = self.running.stages[stage].get_mut(&number);
        page.ok_or(Error::NoMemory)
    }

    fn new_page(&mut self, stage: usize, number: u64, is_new: bool) -> Result<P> {
        let mut bytes = buffer(PAGE)?;
        if !is_new {
            let (place, part) = self.grid.part(number);
            self.read(place, &mut bytes[part])?;
        }
        let left = match stage == Stage::Contents as usize {
            true => FOR_NAMES,
            false => 0,
        };
        let page = P::new();
        let page = page.or_else(|| match self.reserve.len() > left {
            true => self.reserve.pop(),
            false => None,
        });
        let mut page = page.ok_or(Error::NoMemory)?;
        page.write(0, &bytes);
        Ok(page)
    }

    /// Notes that nothing has some clusters any more.
    pub fn free(&mut self, run: Run) {
        self.running.freed.push(run);
    }

    /// Whether clusters wait until they can be used again.
    pub fn has_freed(&self) -> bool {
        let is_saving = |saving: &Arc<Changes<P>>| !saving.freed.is_empty();
        !self.running.freed.is_empty() || self.saving.as_ref().is_some_and(is_saving)
    }

    /// Ends the running changes, and returns the work that makes them safe. There is only one at a
    /// time.
    pub fn begin(&mut self) -> Option<Work<D, P>> {
        if self.is_saving() || self.running.is_empty() || self.is_broken() {
            return None;
        }
        let changes = Arc::new(mem::take(&mut self.running));
        self.number += 1;
        self.saving = Some(changes.clone());
        Some(Work {
            disk: self.disk.clone(),
            grid: self.grid,
            changes,
        })
    }

    /// Takes note of the result, and returns what is free now.
    pub fn finish(&mut self, work: Work<D, P>, result: Result<()>) -> Vec<Run> {
        self.saving = None;
        if result.is_err() {
            self.progress.is_broken.store(true, Ordering::Release);
            return Vec::new();
        }
        self.progress
            .saved
            .store(self.number - 1, Ordering::Release);
        let changes = Arc::into_inner(work.changes);
        changes.map_or(Vec::new(), |mut changes| mem::take(&mut changes.freed))
    }
}

/// What has to be written so that some changes are safe.
pub struct Work<D, P> {
    disk: Arc<D>,
    grid: Grid,
    changes: Arc<Changes<P>>,
}

impl<D: Disk, P: Page> Work<D, P> {
    /// Needs nothing else, because none of this changes.
    pub fn run(&self) -> Result<()> {
        self.run_partly(STAGES)
    }

    /// Ends after some of the stages, for tests that cut the power.
    pub fn run_partly(&self, stages: usize) -> Result<()> {
        let mut bytes = Vec::new();
        // With little memory, it takes longer.
        if bytes.try_reserve_exact(MOST).is_err() {
            bytes
                .try_reserve_exact(PAGE)
                .map_err(|_| Error::NoMemory)?;
        }
        for (index, stage) in self.changes.stages.iter().enumerate().take(stages) {
            if stage.is_empty() {
                continue;
            }
            self.write(stage, &mut bytes)?;
            // Contents have to be there before the clusters, whatever the disk does first. Those of
            // directories are flushed together with those of files.
            let is_followed = index == Stage::New as usize
                && !self.changes.stages[Stage::Contents as usize].is_empty();
            if !is_followed {
                self.disk.flush()?;
            }
        }
        Ok(())
    }

    fn write(&self, pages: &BTreeMap<u64, P>, bytes: &mut Vec<u8>) -> Result<()> {
        let mut start = 0;
        bytes.clear();
        for (number, page) in pages {
            let (place, part) = self.grid.part(*number);
            let is_next = start + bytes.len() as u64 == place;
            if !bytes.is_empty() && (!is_next || bytes.len() + part.len() > bytes.capacity()) {
                self.disk.write(start, bytes)?;
                bytes.clear();
            }
            if bytes.is_empty() {
                start = place;
            }
            let old = bytes.len();
            bytes.resize(old + part.len(), 0);
            page.read(part.start, &mut bytes[old..]);
        }
        match bytes.is_empty() {
            true => Ok(()),
            false => self.disk.write(start, bytes),
        }
    }
}
