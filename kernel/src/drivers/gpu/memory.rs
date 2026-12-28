//! Where the engines find memory: the one table that the kernel and the screen use, and a table for
//! each program, so that none can reach what belongs to another.

use alloc::{boxed::Box, vec::Vec};
use core::ptr;

use crate::{
    memory::{
        block::Block,
        frame_allocator::FRAME_SIZE,
        page::{Page, kernel_pointer},
        paging::PagingError,
    },
    sync::spinlock::SpinLock,
};

const PRESENT: u64 = 1 << 0;
const WRITABLE: u64 = 1 << 1;
/// The bits of the number for how a page is cached
const KIND: [u64; 3] = [1 << 3, 1 << 4, 1 << 7];
const ENTRIES: usize = 512;
const LEVELS: u32 = 4;

/// The table for the kernel and the screen, where the engines find contexts and pictures.
pub struct CommonTable {
    entries: usize,
    /// What makes the screen notice changes
    flush: usize,
    free: SpinLock<Vec<(u32, u32)>>,
}

impl CommonTable {
    /// Where the table is after the start of the registers.
    pub const PLACE: usize = 0x80_0000;
    pub const SIZE: usize = 0x80_0000;
    /// The firmware and the driver of the screen have their pictures before this.
    const START: u32 = 512 << 20;
    /// Firmware for the GPU could need what is behind this.
    const END: u32 = 0xfee0_0000;

    /// Both addresses have to stay mapped for ever.
    pub fn new(entries: usize, flush: usize) -> Self {
        Self {
            entries,
            flush,
            free: SpinLock::new(alloc::vec![(Self::START, Self::END - Self::START)]),
        }
    }

    /// Adds memory, and returns its address for the engines.
    pub fn add(&self, frames: impl ExactSizeIterator<Item = usize>, align: u32) -> Option<u32> {
        let len = u32::try_from(frames.len() * FRAME_SIZE).ok()?;
        // An empty page follows, because the screen reads a bit too far.
        let start = self.take(len.checked_add(FRAME_SIZE as u32)?, align)?;
        for (index, frame) in frames.enumerate() {
            self.set(start as usize / FRAME_SIZE + index, frame as u64 | PRESENT);
        }
        self.flush();
        Some(start)
    }

    pub fn remove(&self, start: u32, len: usize) {
        for index in 0..len.div_ceil(FRAME_SIZE) {
            self.set(start as usize / FRAME_SIZE + index, 0);
        }
        self.flush();
        let len = (len.next_multiple_of(FRAME_SIZE) + FRAME_SIZE) as u32;
        let mut free = self.free.lock();
        let at = free.partition_point(|&(other, _)| other < start);
        free.insert(at, (start, len));
        for index in [at + 1, at] {
            if index == 0 || index >= free.len() {
                continue;
            }
            let (before, size) = free[index - 1];
            if before + size == free[index].0 {
                free[index - 1].1 += free[index].1;
                free.remove(index);
            }
        }
    }

    fn take(&self, len: u32, align: u32) -> Option<u32> {
        let mut free = self.free.lock();
        let (index, start) = free
            .iter()
            .enumerate()
            .find_map(|(index, &(start, size))| {
                let aligned = start.checked_next_multiple_of(align)?;
                (aligned.checked_add(len)? <= start + size).then_some((index, aligned))
            })?;
        let (first, size) = free.remove(index);
        let end = start + len;
        if end < first + size {
            free.insert(index, (end, first + size - end));
        }
        if start > first {
            free.insert(index, (first, start - first));
        }
        Some(start)
    }

    fn set(&self, index: usize, entry: u64) {
        assert!(index < Self::SIZE / 8);
        // SAFETY: the table is mapped, and the index is inside.
        unsafe { ptr::write_volatile((self.entries as *mut u64).add(index), entry) };
    }

    fn flush(&self) {
        // SAFETY: this register is mapped, and has no other effect.
        unsafe {
            ptr::write_volatile(self.flush as *mut u32, 1);
            ptr::read_volatile(self.flush as *const u32);
        }
    }
}

/// Memory in one piece for the kernel and the engines.
pub struct CommonBlock {
    pub block: Block,
    pub address: u32,
    table: &'static CommonTable,
}

impl CommonBlock {
    pub fn new(table: &'static CommonTable, len: usize) -> Option<Self> {
        let block = Block::new(len)?;
        let start = block.physical() as usize;
        let frames = (0..block.len() / FRAME_SIZE).map(|index| start + index * FRAME_SIZE);
        let address = table.add(frames, FRAME_SIZE as u32)?;
        Some(Self {
            block,
            address,
            table,
        })
    }

    pub fn write(&self, at: usize, value: u32) {
        self.block.write(at, &value.to_le_bytes());
    }

    pub fn read(&self, at: usize) -> u32 {
        let mut bytes = [0; 4];
        self.block.read(at, &mut bytes);
        u32::from_le_bytes(bytes)
    }
}

impl Drop for CommonBlock {
    fn drop(&mut self) {
        self.table.remove(self.address, self.block.len());
    }
}

/// What an address of a program leads to.
#[derive(Clone, Copy)]
pub enum Target {
    Frame {
        address: usize,
        kind: u8,
        is_writable: bool,
    },
    /// Reads zeros, and forgets what is written.
    Nothing,
}

/// A page of a table, and those below it.
struct Table {
    page: Page,
    below: Option<Box<[Option<Box<Table>>]>>,
}

impl Table {
    fn new(level: u32, fill: u64) -> Result<Self, PagingError> {
        let below = if level > 0 {
            let mut below = Vec::new();
            below
                .try_reserve_exact(ENTRIES)
                .map_err(|_| PagingError::OutOfFrames)?;
            below.resize_with(ENTRIES, || None);
            Some(below.into_boxed_slice())
        } else {
            None
        };
        let table = Self {
            page: Page::new()?,
            below,
        };
        if fill != 0 {
            (0..ENTRIES).for_each(|index| table.set(index, fill));
        }
        Ok(table)
    }

    fn set(&self, index: usize, entry: u64) {
        assert!(index < ENTRIES);
        // SAFETY: the page belongs to the table, and the index is inside. An engine can read it
        // at the same time, and sees the old or the new entry.
        unsafe {
            let entries = kernel_pointer(self.page.frame()).cast::<u64>();
            ptr::write_volatile(entries.add(index), entry);
        }
    }
}

/// The memory that the engines see when they work for one program.
pub struct Tables {
    root: Table,
    /// What an unused entry of each level contains. If the program wants that, it leads to an empty
    /// page, and otherwise nowhere, which stops the program's work.
    unused: [u64; LEVELS as usize],
    /// The empty page, and the tables that lead to it.
    _empty: Vec<Page>,
}

impl Tables {
    pub fn new(has_empty_page: bool) -> Result<Self, PagingError> {
        let mut unused = [0; LEVELS as usize];
        let mut empty = Vec::new();
        if has_empty_page {
            let mut next = Page::new()?;
            for entry in &mut unused {
                *entry = next.frame().start as u64 | PRESENT | WRITABLE;
                let table = Page::new()?;
                (0..ENTRIES).for_each(|index| table.write(index * 8, &entry.to_le_bytes()));
                empty.push(core::mem::replace(&mut next, table));
            }
        }
        Ok(Self {
            root: Table::new(LEVELS - 1, unused[LEVELS as usize - 1])?,
            unused,
            _empty: empty,
        })
    }

    /// For the contexts.
    pub fn root(&self) -> u64 {
        self.root.page.frame().start as u64
    }

    /// Makes the pages from an address on lead to targets.
    pub fn set(
        &mut self,
        start: u64,
        targets: impl Iterator<Item = Target>,
    ) -> Result<(), PagingError> {
        let mut targets = targets.peekable();
        let mut address = start;
        while targets.peek().is_some() {
            let table = self.lowest(address, true)?.ok_or(PagingError::NotMapped)?;
            let first = index(address, 0);
            for (entry, target) in (first..ENTRIES).zip(&mut targets) {
                table.set(entry, target.entry());
                address += FRAME_SIZE as u64;
            }
        }
        Ok(())
    }

    /// Removes what is there. The engines can remember it until they are told.
    pub fn clear(&mut self, start: u64, end: u64) {
        let unused = self.unused[0];
        let mut address = start;
        while address < end {
            let next = (address | 0x1f_ffff) + 1;
            if let Ok(Some(table)) = self.lowest(address, false) {
                let count = ((next.min(end) - address) as usize).div_ceil(FRAME_SIZE);
                let first = index(address, 0);
                (first..first + count).for_each(|entry| table.set(entry, unused));
            }
            address = next;
        }
    }

    fn lowest(&mut self, address: u64, make: bool) -> Result<Option<&mut Table>, PagingError> {
        let unused = self.unused;
        let mut table = &mut self.root;
        for level in (0..LEVELS - 1).rev() {
            let at = index(address, level + 1);
            let below = table.below.as_mut().ok_or(PagingError::NotMapped)?;
            if below[at].is_none() {
                if !make {
                    return Ok(None);
                }
                let new = Table::new(level, unused[level as usize])?;
                let entry = new.page.frame().start as u64 | PRESENT | WRITABLE;
                below[at] = Some(Box::new(new));
                table.set(at, entry);
            }
            let below = table.below.as_mut().ok_or(PagingError::NotMapped)?;
            table = below[at].as_mut().ok_or(PagingError::NotMapped)?;
        }
        Ok(Some(table))
    }
}

impl Target {
    fn entry(self) -> u64 {
        /// Reads zeros, without memory behind it.
        const NOTHING: u64 = 1 << 9;
        match self {
            Self::Frame {
                address,
                kind,
                is_writable,
            } => {
                let kinds = KIND.iter().enumerate();
                let kind = kinds
                    .filter(|(bit, _)| kind >> bit & 1 != 0)
                    .map(|(_, flag)| flag)
                    .sum::<u64>();
                let writable = if is_writable { WRITABLE } else { 0 };
                address as u64 | kind | writable | PRESENT
            }
            Self::Nothing => NOTHING | PRESENT | WRITABLE,
        }
    }
}

fn index(address: u64, level: u32) -> usize {
    (address >> (12 + 9 * level)) as usize % ENTRIES
}
