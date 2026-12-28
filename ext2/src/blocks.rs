//! The blocks of a volume, as they are now: on the disk, or changed in memory.
//!
//! Several threads can use this at the same time. With a journal, each call sees and changes a
//! block as a whole. Without one, changes need the volume alone, and go to the disk at once.
//!
//! The functions that callers pass run with a spin lock, so they have to be short, and must not use
//! any blocks themselves.

use alloc::{sync::Arc, vec::Vec};
use core::ops::Range;

use crate::{
    Place, bits,
    host::{Error, Host, Lock, Page, Result, buffer},
    journal::{Change, Journal, Progress, Unused, Work},
};

pub(crate) struct Blocks<H: Host> {
    place: Place<H>,
    journal: Option<H::Lock<Journal<H>>>,
}

impl<H: Host> Blocks<H> {
    pub fn new(place: Place<H>) -> Self {
        Self {
            place,
            journal: None,
        }
    }

    pub fn place(&self) -> &Place<H> {
        &self.place
    }

    pub fn set_journal(&mut self, journal: Option<Journal<H>>) {
        self.journal = journal.map(H::Lock::new);
    }

    pub fn has_journal(&self) -> bool {
        self.journal.is_some()
    }

    fn size(&self) -> usize {
        self.place.block_size
    }

    /// Reads a block from the disk.
    fn load(&self, block: u32) -> Result<H::Page> {
        let mut page = H::Page::new().ok_or(Error::NoMemory)?;
        self.place
            .read(block, &mut page.bytes_mut()[..self.size()])?;
        Ok(page)
    }

    /// Shows a block of the volume itself, which stays in memory for a while.
    pub fn look<T>(&self, block: u32, show: impl FnOnce(&[u8]) -> T) -> Result<T> {
        let Some(journal) = &self.journal else {
            let mut data = buffer(self.size())?;
            self.place.read(block, &mut data)?;
            return Ok(show(&data));
        };
        loop {
            if let Some(page) = journal.lock().find(block) {
                return Ok(show(&page.bytes()[..self.size()]));
            }
            let page = self.load(block)?;
            let gone = journal.lock().keep(block, page);
            drop(gone);
        }
    }

    /// Changes a block in place. What is `is_metadata` belongs to the volume itself, and everything
    /// else is the contents of files.
    pub fn change<T>(
        &self,
        block: u32,
        is_metadata: bool,
        change: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<T> {
        let Some(journal) = &self.journal else {
            let mut data = buffer(self.size())?;
            self.place.read(block, &mut data)?;
            let result = change(&mut data);
            self.place.write(block, &data)?;
            return Ok(result);
        };
        let mut loaded = None;
        loop {
            let needs_page = match journal.lock().change(block, is_metadata, &mut loaded)? {
                Change::Page(page) => return Ok(change(&mut page.bytes_mut()[..self.size()])),
                Change::NoPage => true,
                Change::NotLoaded => false,
            };
            if needs_page {
                let page = H::Page::new().ok_or(Error::NoMemory)?;
                journal.lock().add_page(page);
            } else {
                loaded = Some(self.load(block)?);
            }
        }
    }

    /// Reads blocks of files that follow each other.
    pub fn read(&self, first: u32, output: &mut [u8]) -> Result<()> {
        let Some(journal) = &self.journal else {
            return self.place.read(first, output);
        };
        let size = self.size();
        // Those from this one on are only on the disk.
        let mut missing: Option<usize> = None;
        let count = output.len() / size;
        for index in 0..=count {
            if index < count {
                let mut journal = journal.lock();
                let Some(page) = journal.find(first + index as u32) else {
                    missing.get_or_insert(index);
                    continue;
                };
                output[index * size..][..size].copy_from_slice(&page.bytes()[..size]);
            }
            if let Some(start) = missing.take() {
                let output = &mut output[start * size..index * size];
                self.place.read(first + start as u32, output)?;
            }
        }
        Ok(())
    }

    /// Gives blocks that follow each other new contents. `input` must be kernel memory: a disk
    /// controller can read it.
    pub fn write(&self, first: u32, input: &[u8], is_metadata: bool) -> Result<()> {
        let Some(journal) = &self.journal else {
            return self.place.write(first, input);
        };
        for (block, input) in (first..).zip(input.chunks(self.size())) {
            if let Some(page) = journal.lock().running(block, is_metadata) {
                page.bytes_mut()[..input.len()].copy_from_slice(input);
                continue;
            }
            let page = H::Page::new().or_else(|| match is_metadata {
                true => journal.lock().take_page(),
                false => None,
            });
            let mut page = page.ok_or(Error::NoMemory)?;
            page.bytes_mut()[..input.len()].copy_from_slice(input);
            let old = journal.lock().replace(block, page, is_metadata);
            drop(old?);
        }
        Ok(())
    }

    /// Finds free blocks of a group that follow each other, and marks them as used.
    pub fn take_free(
        &self,
        bitmap: u32,
        group: usize,
        range: Range<usize>,
        wanted: usize,
    ) -> Result<Option<(usize, usize)>> {
        let Some(journal) = &self.journal else {
            return self.change(bitmap, true, |bitmap| {
                let found = bits::clear_run([bitmap, &[], &[]], range, wanted);
                if let Some((first, count)) = found {
                    bits::set(bitmap, first, count, true);
                }
                found
            });
        };
        self.change(bitmap, true, |_| ())?;
        journal.lock().take_free(bitmap, group, range, wanted)
    }

    /// Notes that some blocks of a group belong to nothing any more, and returns how many did until
    /// now. They are not used again before that is safe. `start` is the first block of the group.
    pub fn give_back(
        &self,
        bitmap: u32,
        group: usize,
        start: u32,
        range: Range<usize>,
    ) -> Result<usize> {
        let (first, count) = (range.start, range.len());
        let Some(journal) = &self.journal else {
            return self.change(bitmap, true, |bitmap| {
                let changed = count - range.filter(|bit| !bits::is_set(bitmap, *bit)).count();
                bits::set(bitmap, first, count, false);
                changed
            });
        };
        self.change(bitmap, true, |_| ())?;
        let mut empty = buffer(self.size())?;
        let changed = journal
            .lock()
            .give_back(bitmap, group, first, count, &mut empty)?;
        let mut from = start + first as u32;
        let end = from + count as u32;
        loop {
            let stripped = journal.lock().strip(from..end);
            let Some((next, page)) = stripped else {
                return Ok(changed);
            };
            drop(page);
            from = next;
        }
    }

    // The journal

    /// Has to be called before a change, so that memory cannot run out in the middle.
    pub fn prepare(&self) -> Result<()> {
        let Some(journal) = &self.journal else {
            return Ok(());
        };
        while !journal.lock().is_prepared() {
            match H::Page::new() {
                Some(page) => journal.lock().add_page(page),
                None if journal.lock().is_almost_prepared() => break,
                None => return Err(Error::NoMemory),
            }
        }
        Ok(())
    }

    pub fn progress(&self) -> Option<(Arc<Progress>, u64)> {
        let journal = self.journal.as_ref()?.lock();
        Some((journal.progress(), journal.last_change()))
    }

    pub fn is_saving(&self) -> bool {
        let journal = self.journal.as_ref();
        journal.is_some_and(|journal| journal.lock().is_saving())
    }

    pub fn can_begin(&self) -> bool {
        self.journal.as_ref().is_some_and(|journal| {
            let journal = journal.lock();
            journal.has_running() && !journal.is_saving()
        })
    }

    pub fn has_freed(&self) -> bool {
        let journal = self.journal.as_ref();
        journal.is_some_and(|journal| journal.lock().has_freed())
    }

    pub fn begin(&mut self) -> Option<Work<H>> {
        self.journal.as_mut()?.get_mut().begin()
    }

    pub fn empty(&mut self) -> Option<Work<H>> {
        self.journal.as_mut()?.get_mut().empty()
    }

    pub fn finish(&mut self, work: Work<H>, result: Result<()>) -> Option<Unused<H>> {
        self.journal.as_mut()?.get_mut().finish(work, result)
    }

    /// The pointers in a block.
    pub fn pointers(&self, block: u32) -> Result<Vec<u32>> {
        let mut pointers = Vec::new();
        pointers
            .try_reserve_exact(self.size() / 4)
            .map_err(|_| Error::NoMemory)?;
        self.look(block, |data| {
            let all = data.chunks_exact(4);
            pointers.extend(all.map(|bytes| super::le_u32(bytes, 0)));
        })?;
        Ok(pointers)
    }
}
