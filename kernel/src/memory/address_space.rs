//! The memory that a program sees.
//!
//! It consists of regions, which say what a program may do where, and what is there. The
//! page tables say which pages exist already. A page is added when it is first used.

use alloc::{sync::Arc, vec::Vec};
use core::{mem, ops::Range, ptr};

use super::{
    frame_allocator::{self, FRAME_SIZE, Frame},
    paging::{self, PageFlags, PageTable, PagingError},
    refcount,
};
use crate::sync::spinlock::SpinLock;

/// Programs can use the addresses from here to `USER_END`.
const USER_START: usize = 0x4000_0000;
/// The last page is left out, because some CPUs get confused when a program makes a
/// system call right at the end of its half of the address space.
pub const USER_END: usize = 0x7fff_ffff_f000;
/// The heap grows from here. Programs are linked to addresses below it.
pub const USER_HEAP_START: usize = 0x7000_0000;
/// Where mappings go for which the program does not choose the address.
const MMAP_START: usize = 0x1000_0000_0000;
const MMAP_END: usize = USER_STACK_BOTTOM - STACK_GAP;
pub const USER_STACK_TOP: usize = USER_END;
pub const USER_STACK_BOTTOM: usize = USER_STACK_TOP - 16 * 1024 * 1024;
/// Nothing is put directly below the stack, so that a stack that is too deep ends in an
/// error and not in other data.
const STACK_GAP: usize = 1024 * 1024;

/// As many as on Linux.
const MAX_REGIONS: usize = 65530;
/// So many pages are removed before the other CPUs are told.
const BATCH: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserProtection {
    None,
    ReadOnly,
    ReadExecute,
    ReadWrite,
}

impl UserProtection {
    pub const fn allows_write(self) -> bool {
        matches!(self, Self::ReadWrite)
    }

    const fn allows(self, access: UserAccess) -> bool {
        match access {
            UserAccess::Read => !matches!(self, Self::None),
            UserAccess::Write => matches!(self, Self::ReadWrite),
            UserAccess::Execute => matches!(self, Self::ReadExecute),
        }
    }

    /// `is_own` says that nobody else would notice a change.
    fn page_flags(self, is_own: bool) -> PageFlags {
        match self {
            Self::None => PageFlags::user_no_access(),
            Self::ReadExecute => PageFlags::user_readable(true),
            Self::ReadWrite if is_own => PageFlags::user_writable(),
            Self::ReadOnly | Self::ReadWrite => PageFlags::user_readable(false),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserAccess {
    Read,
    Write,
    Execute,
}

/// Memory that several programs can use at the same time.
pub struct SharedMemory {
    /// Physical addresses. 0 stands for a page that nobody has used yet.
    pages: SpinLock<Vec<usize>>,
}

impl SharedMemory {
    pub fn new(len: usize) -> Result<Arc<Self>, PagingError> {
        let count = len.div_ceil(FRAME_SIZE);
        let mut pages = Vec::new();
        pages
            .try_reserve_exact(count)
            .map_err(|_| PagingError::OutOfFrames)?;
        pages.resize(count, 0);
        Ok(Arc::new(Self {
            pages: SpinLock::new(pages),
        }))
    }

    /// A page for one more user, who has to release it.
    fn page(&self, index: usize) -> Result<Frame, PagingError> {
        let mut spare = None;
        loop {
            {
                let mut pages = self.pages.lock();
                let page = pages.get_mut(index).ok_or(PagingError::NotMapped)?;
                if *page == 0
                    && let Some(Frame { start }) = spare.take()
                {
                    *page = start;
                }
                if *page != 0 {
                    let frame = Frame { start: *page };
                    share_frame(frame)?;
                    drop(pages);
                    // Somebody else was faster.
                    if let Some(spare) = spare {
                        release_frame(spare);
                    }
                    return Ok(frame);
                }
            }
            spare = Some(new_frame()?);
        }
    }
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        for start in mem::take(&mut *self.pages.lock()) {
            if start != 0 {
                release_frame(Frame { start });
            }
        }
    }
}

/// What is behind a region.
#[derive(Clone)]
pub enum Backing {
    /// Pages of this program alone. After `fork`, both programs have the same pages until
    /// one of them writes.
    Private,
    /// A part of memory that other programs can have too, from this position on.
    Shared(Arc<SharedMemory>, usize),
}

impl Backing {
    /// What is behind an address that is `distance` further.
    fn after(&self, distance: usize) -> Self {
        match self {
            Self::Private => Self::Private,
            Self::Shared(memory, offset) => Self::Shared(memory.clone(), offset + distance),
        }
    }

    fn is_shared(&self) -> bool {
        matches!(self, Self::Shared(..))
    }

    /// Whether `next` continues this one after `len` bytes.
    fn goes_on(&self, len: usize, next: &Self) -> bool {
        match (self, next) {
            (Self::Private, Self::Private) => true,
            (Self::Shared(memory, offset), Self::Shared(next, next_offset)) => {
                Arc::ptr_eq(memory, next) && offset + len == *next_offset
            }
            _ => false,
        }
    }
}

#[derive(Clone)]
struct Region {
    start: usize,
    end: usize,
    protection: UserProtection,
    backing: Backing,
}

impl Region {
    fn joins(&self, next: &Self) -> bool {
        self.end == next.start
            && self.protection == next.protection
            && self.backing.goes_on(self.end - self.start, &next.backing)
    }
}

pub struct AddressSpace {
    p4_frame: Frame,
    p4: *mut PageTable,
    /// Sorted by address. They do not overlap.
    regions: Vec<Region>,
    pub heap_break: usize,
}

// SAFETY: the pointer leads to page tables that belong to this address space alone.
unsafe impl Send for AddressSpace {}

/// Whether all of a range is in the part of the address space that programs use.
pub fn is_user_range(addr: usize, len: usize) -> bool {
    addr >= USER_START && addr.checked_add(len).is_some_and(|end| end <= USER_END)
}

/// The pages in which a range lies.
fn pages(addr: usize, len: usize) -> Result<Range<usize>, PagingError> {
    if !is_user_range(addr, len) {
        return Err(PagingError::NotMapped);
    }
    let start = paging::align_down(addr, FRAME_SIZE);
    // Cannot overflow, because `USER_END` is a multiple of the page size.
    Ok(start..paging::align_up(addr + len, FRAME_SIZE))
}

impl AddressSpace {
    pub fn new() -> Result<Self, PagingError> {
        // SAFETY: the physical map is there.
        let p4_frame = unsafe { paging::create_p4_table()? };
        Ok(Self {
            p4_frame,
            p4: paging::phys_to_virt(p4_frame.start) as *mut PageTable,
            regions: Vec::new(),
            heap_break: USER_HEAP_START,
        })
    }

    pub fn p4_phys(&self) -> usize {
        self.p4_frame.start
    }

    /// Frees everything. It must not be in use on any CPU.
    pub fn destroy(mut self) {
        self.clear(USER_START..USER_END);
        // The last users of shared memory free it here.
        self.regions = Vec::new();
        // SAFETY: nobody uses the tables, and `clear` has emptied them.
        unsafe { paging::free_user_page_tables(self.p4) };
        frame_allocator::free_frame(self.p4_frame);
    }

    // Regions

    /// The number of the first region that ends after an address.
    fn first_after(&self, addr: usize) -> usize {
        self.regions.partition_point(|region| region.end <= addr)
    }

    fn region_at(&self, addr: usize) -> Option<&Region> {
        self.regions
            .get(self.first_after(addr))
            .filter(|region| region.start <= addr)
    }

    fn is_free(&self, range: &Range<usize>) -> bool {
        self.regions
            .get(self.first_after(range.start))
            .is_none_or(|region| region.start >= range.end)
    }

    fn reserve_regions(&mut self, count: usize) -> Result<(), PagingError> {
        if self.regions.len() + count > MAX_REGIONS {
            return Err(PagingError::OutOfFrames);
        }
        self.regions
            .try_reserve(count)
            .map_err(|_| PagingError::OutOfFrames)
    }

    /// Makes a region begin at an address, if there is one. The caller has reserved room.
    fn split(&mut self, addr: usize) {
        let index = self.first_after(addr);
        let Some(region) = self.regions.get_mut(index) else {
            return;
        };
        if region.start < addr {
            let mut second = region.clone();
            second.start = addr;
            second.backing = region.backing.after(addr - region.start);
            region.end = addr;
            self.regions.insert(index + 1, second);
        }
    }

    /// Splits regions so that some cover exactly this range, apart from gaps. Returns
    /// their numbers. The caller has reserved room for two.
    fn isolate(&mut self, range: &Range<usize>) -> Range<usize> {
        self.split(range.start);
        self.split(range.end);
        let first = self.first_after(range.start);
        first
            ..self
                .regions
                .partition_point(|region| region.start < range.end)
    }

    /// Joins the regions with these numbers and their neighbors where nothing differs.
    fn join(&mut self, numbers: Range<usize>) {
        let first = numbers.start.saturating_sub(1);
        for index in (first..numbers.end).rev() {
            if let [region, next, ..] = &self.regions[index.min(self.regions.len())..]
                && region.joins(next)
            {
                self.regions[index].end = next.end;
                self.regions.remove(index + 1);
            }
        }
    }

    /// Adds a region where nothing is. The caller has reserved room.
    fn insert(&mut self, range: Range<usize>, protection: UserProtection, backing: Backing) {
        let index = self.first_after(range.start);
        self.regions.insert(
            index,
            Region {
                start: range.start,
                end: range.end,
                protection,
                backing,
            },
        );
        self.join(index..index + 1);
    }

    /// The first gap that is large enough.
    fn find_gap(&self, len: usize) -> Option<usize> {
        let mut start = MMAP_START;
        for region in &self.regions[self.first_after(MMAP_START)..] {
            if region.start.saturating_sub(start) >= len {
                break;
            }
            start = region.end;
        }
        (start.checked_add(len)? <= MMAP_END).then_some(start)
    }

    /// Whether a program may ask for so much at once. Asking for more than there is, is
    /// allowed, because programs do not use everything. But not if it can never work.
    fn check_amount(
        len: usize,
        protection: UserProtection,
        backing: &Backing,
    ) -> Result<(), PagingError> {
        let needs_memory = protection.allows_write() && !backing.is_shared();
        if needs_memory && len / FRAME_SIZE > frame_allocator::stats().total_frames {
            return Err(PagingError::OutOfFrames);
        }
        Ok(())
    }

    /// Adds a region, at the address of the hint if that is free.
    pub fn map(
        &mut self,
        hint: usize,
        len: usize,
        protection: UserProtection,
        backing: Backing,
    ) -> Result<usize, PagingError> {
        let len = checked_len(len)?;
        Self::check_amount(len, protection, &backing)?;
        self.reserve_regions(1)?;
        let hint = paging::align_down(hint, FRAME_SIZE);
        let start = if is_user_range(hint, len) && self.is_free(&(hint..hint + len)) {
            hint
        } else {
            self.find_gap(len).ok_or(PagingError::OutOfFrames)?
        };
        self.insert(start..start + len, protection, backing);
        Ok(start)
    }

    /// Adds a region in place of everything that is there.
    pub fn map_fixed(
        &mut self,
        addr: usize,
        len: usize,
        protection: UserProtection,
        backing: Backing,
    ) -> Result<(), PagingError> {
        let len = checked_len(len)?;
        if addr % FRAME_SIZE != 0 {
            return Err(PagingError::NotMapped);
        }
        let range = pages(addr, len)?;
        Self::check_amount(len, protection, &backing)?;
        self.reserve_regions(3)?;
        self.remove(range.clone());
        self.insert(range, protection, backing);
        Ok(())
    }

    /// Adds a region, or fails if something is there.
    pub fn map_new(
        &mut self,
        range: Range<usize>,
        protection: UserProtection,
    ) -> Result<(), PagingError> {
        let range = pages(range.start, range.len())?;
        if !self.is_free(&range) {
            return Err(PagingError::AlreadyMapped);
        }
        self.reserve_regions(1)?;
        self.insert(range, protection, Backing::Private);
        Ok(())
    }

    pub fn unmap(&mut self, addr: usize, len: usize) -> Result<(), PagingError> {
        let range = pages(addr, len)?;
        self.reserve_regions(2)?;
        self.remove(range);
        Ok(())
    }

    /// The caller has reserved room for two regions.
    fn remove(&mut self, range: Range<usize>) {
        let removed = self.isolate(&range);
        if removed.is_empty() {
            return;
        }
        self.clear(range);
        self.regions.drain(removed);
    }

    pub fn protect(
        &mut self,
        addr: usize,
        len: usize,
        protection: UserProtection,
    ) -> Result<(), PagingError> {
        let range = pages(addr, len)?;
        if !self.is_covered(&range) {
            return Err(PagingError::NotMapped);
        }
        self.reserve_regions(2)?;
        let changed = self.isolate(&range);
        for index in changed.clone() {
            let region = &mut self.regions[index];
            region.protection = protection;
            let is_shared = region.backing.is_shared();
            // SAFETY: the tables belong to this address space.
            unsafe {
                paging::for_each_page(self.p4, region.start..region.end, |virt, entry| {
                    let frame = paging::frame_of(*entry);
                    let is_own = is_shared || refcount::get(frame.start) <= 1;
                    *entry = protection.page_flags(is_own).entry(frame);
                    paging::flush(virt);
                    true
                });
            }
        }
        self.flush_others();
        self.join(changed);
        Ok(())
    }

    /// Whether there is no gap in a range.
    fn is_covered(&self, range: &Range<usize>) -> bool {
        let mut end = range.start;
        for region in &self.regions[self.first_after(range.start)..] {
            if end >= range.end || region.start > end {
                break;
            }
            end = region.end;
        }
        end >= range.end
    }

    /// Moves the end of the heap.
    pub fn set_heap_break(&mut self, new_break: usize) -> Result<(), PagingError> {
        if !(USER_HEAP_START..MMAP_START).contains(&new_break) {
            return Err(PagingError::NotMapped);
        }
        let old_end = paging::align_up(self.heap_break, FRAME_SIZE);
        let new_end = paging::align_up(new_break, FRAME_SIZE);
        self.reserve_regions(2)?;
        if new_end < old_end {
            self.remove(new_end..old_end);
        } else if new_end > old_end {
            let protection = UserProtection::ReadWrite;
            Self::check_amount(new_end - USER_HEAP_START, protection, &Backing::Private)?;
            if !self.is_free(&(old_end..new_end)) {
                return Err(PagingError::OutOfFrames);
            }
            self.insert(old_end..new_end, protection, Backing::Private);
        }
        self.heap_break = new_break;
        Ok(())
    }

    // Pages

    /// Makes the other CPUs that run this program forget what has changed.
    fn flush_others(&self) {
        crate::sched::flush_others(self.p4_phys());
    }

    /// Removes all pages of a range.
    fn clear(&mut self, range: Range<usize>) {
        let mut position = range.start;
        while position < range.end {
            let mut frames = [Frame { start: 0 }; BATCH];
            let mut count = 0;
            // SAFETY: the tables belong to this address space.
            position = unsafe {
                paging::for_each_page(self.p4, position..range.end, |virt, entry| {
                    frames[count] = paging::frame_of(mem::take(entry));
                    count += 1;
                    paging::flush(virt);
                    count < BATCH
                })
            };
            if count > 0 {
                // Other CPUs could still write to the pages before this.
                self.flush_others();
            }
            for frame in &frames[..count] {
                release_frame(*frame);
            }
        }
    }

    /// The entry of an existing page.
    fn entry(&self, page: usize) -> Option<&'static mut u64> {
        // SAFETY: the tables belong to this address space.
        unsafe { paging::get_pte_mut(self.p4, page) }.filter(|entry| paging::is_present(**entry))
    }

    /// Adds a page that does not exist yet.
    fn add_page(&mut self, page: usize) -> Result<(), PagingError> {
        let region = self.region_at(page).ok_or(PagingError::NotMapped)?;
        let frame = match &region.backing {
            Backing::Private => new_frame()?,
            Backing::Shared(memory, offset) => {
                memory.page((offset + page - region.start) / FRAME_SIZE)?
            }
        };
        let flags = region.protection.page_flags(true);
        // SAFETY: the frame belongs to this address space now, and the page is unused.
        let result = unsafe { paging::map_page_at(self.p4, page, frame.start, flags) };
        if result.is_err() {
            release_frame(frame);
        }
        result
    }

    /// Gives this program its own copy of a page, if it does not have the only one.
    fn make_own(&mut self, page: usize) -> Result<(), PagingError> {
        let entry = self.entry(page).ok_or(PagingError::NotMapped)?;
        let old = paging::frame_of(*entry);
        let flags = UserProtection::ReadWrite.page_flags(true);
        if refcount::get(old.start) <= 1 {
            *entry = flags.entry(old);
            paging::flush(page);
            self.flush_others();
            return Ok(());
        }
        let new = frame_allocator::allocate_frame().ok_or(PagingError::OutOfFrames)?;
        // SAFETY: both are whole frames, and nobody else knows the new one.
        unsafe {
            ptr::copy_nonoverlapping(kernel_pointer(old), kernel_pointer(new), FRAME_SIZE);
        }
        *entry = flags.entry(new);
        paging::flush(page);
        self.flush_others();
        // Only now can no thread read the old page any more, which its other user may
        // write from here on. If that one copies it at the same time, nobody needs it.
        release_frame(old);
        Ok(())
    }

    /// Makes memory usable in one way: adds pages that were not used yet, and gives
    /// this program its own copy of a page before it is written.
    pub fn prepare(
        &mut self,
        addr: usize,
        len: usize,
        access: UserAccess,
    ) -> Result<(), PagingError> {
        for page in pages(addr, len)?.step_by(FRAME_SIZE) {
            let region = self.region_at(page).ok_or(PagingError::NotMapped)?;
            if !region.protection.allows(access) {
                return Err(PagingError::NotMapped);
            }
            match self.entry(page) {
                None => self.add_page(page)?,
                Some(entry) if access == UserAccess::Write && !paging::is_writable(*entry) => {
                    self.make_own(page)?;
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// A copy for a new process. Both use the same pages until one of them writes.
    pub fn copy(&mut self) -> Result<Self, PagingError> {
        let mut copy = Self::new()?;
        let result = self.copy_to(&mut copy);
        // The copy cannot run yet, so telling the others once is enough. If something
        // failed, the pages stay read-only until the next write.
        self.flush_others();
        match result {
            Ok(()) => Ok(copy),
            Err(err) => {
                copy.destroy();
                Err(err)
            }
        }
    }

    fn copy_to(&self, copy: &mut Self) -> Result<(), PagingError> {
        copy.heap_break = self.heap_break;
        copy.reserve_regions(self.regions.len())?;
        for region in &self.regions {
            copy.regions.push(region.clone());
            let is_shared = region.backing.is_shared();
            let mut result = Ok(());
            // SAFETY: the tables belong to these two address spaces.
            unsafe {
                paging::for_each_page(self.p4, region.start..region.end, |virt, entry| {
                    let frame = paging::frame_of(*entry);
                    result = share_frame(frame);
                    if result.is_err() {
                        return false;
                    }
                    let flags = region.protection.page_flags(is_shared);
                    if !is_shared && paging::is_writable(*entry) {
                        *entry = flags.entry(frame);
                        paging::flush(virt);
                    }
                    result = paging::map_page_at(copy.p4, virt, frame.start, flags);
                    if result.is_err() {
                        release_frame(frame);
                    }
                    result.is_ok()
                });
            }
            result?;
        }
        Ok(())
    }

    /// Writes to this address space, also when another one is active.
    pub fn write(&mut self, addr: usize, bytes: &[u8]) -> Result<(), PagingError> {
        self.prepare(addr, bytes.len(), UserAccess::Write)?;
        let mut done = 0;
        while done < bytes.len() {
            let (target, len) = self.kernel_address(addr + done)?;
            let len = len.min(bytes.len() - done);
            // SAFETY: the frame belongs to this address space, and `len` ends in it.
            unsafe { ptr::copy_nonoverlapping(bytes[done..].as_ptr(), target, len) };
            done += len;
        }
        Ok(())
    }

    /// Reads from this address space, also when another one is active.
    pub fn read(&mut self, addr: usize, output: &mut [u8]) -> Result<(), PagingError> {
        self.prepare(addr, output.len(), UserAccess::Read)?;
        let mut done = 0;
        while done < output.len() {
            let (source, len) = self.kernel_address(addr + done)?;
            let len = len.min(output.len() - done);
            // SAFETY: as in `write`.
            unsafe { ptr::copy_nonoverlapping(source, output[done..].as_mut_ptr(), len) };
            done += len;
        }
        Ok(())
    }

    /// Where the kernel finds an address of this program, and how many bytes follow
    /// in the same page.
    fn kernel_address(&self, addr: usize) -> Result<(*mut u8, usize), PagingError> {
        let offset = addr % FRAME_SIZE;
        let entry = self.entry(addr - offset).ok_or(PagingError::NotMapped)?;
        let page = kernel_pointer(paging::frame_of(*entry));
        Ok((page.wrapping_add(offset), FRAME_SIZE - offset))
    }

    /// The physical address, if other programs can have the same memory.
    pub fn shared_address(&self, addr: usize) -> Option<usize> {
        let region = self.region_at(addr)?;
        let offset = addr % FRAME_SIZE;
        let entry = self.entry(addr - offset)?;
        (region.backing.is_shared()).then(|| paging::frame_of(*entry).start + offset)
    }
}

/// The length of a region in whole pages. It cannot be empty.
fn checked_len(len: usize) -> Result<usize, PagingError> {
    if len == 0 {
        return Err(PagingError::NotMapped);
    }
    paging::checked_align_up(len, FRAME_SIZE).ok_or(PagingError::OutOfFrames)
}

fn kernel_pointer(frame: Frame) -> *mut u8 {
    paging::phys_to_virt(frame.start) as *mut u8
}

/// A frame full of zeros.
fn new_frame() -> Result<Frame, PagingError> {
    let frame = frame_allocator::allocate_frame().ok_or(PagingError::OutOfFrames)?;
    // SAFETY: nobody else knows this frame.
    unsafe { kernel_pointer(frame).write_bytes(0, FRAME_SIZE) };
    Ok(frame)
}

fn share_frame(frame: Frame) -> Result<(), PagingError> {
    refcount::try_increment(frame.start).map_err(|err| match err {
        refcount::RefcountError::Overflow => PagingError::RefcountOverflow,
        refcount::RefcountError::OutOfMemory | refcount::RefcountError::UntrackedFrame => {
            PagingError::RefcountUnavailable
        }
    })
}

/// Drops one reference to a frame and frees it with the last one.
fn release_frame(frame: Frame) {
    if refcount::decrement(frame.start) == 0 {
        frame_allocator::free_frame(frame);
    }
}

pub fn self_test() {
    let free_before = frame_allocator::stats().free_frames;
    test_regions();
    test_pages();
    test_copies();
    // The tables of the reference counts can grow by pages of the heap, not by frames.
    assert_eq!(
        frame_allocator::stats().free_frames,
        free_before,
        "address spaces lose memory"
    );
    crate::println!("Address space self-test passed: regions, protection, copies.");
}

fn read_number(space: &mut AddressSpace, addr: usize) -> Result<u64, PagingError> {
    let mut bytes = [0; 8];
    space.read(addr, &mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn write_number(space: &mut AddressSpace, addr: usize, number: u64) -> Result<(), PagingError> {
    space.write(addr, &number.to_le_bytes())
}

/// Changes regions at random, and compares them with a simple list of pages.
fn test_regions() {
    const PAGES: usize = 24;
    const BASE: usize = 0x5000_0000;
    let kinds = [
        UserProtection::None,
        UserProtection::ReadOnly,
        UserProtection::ReadWrite,
    ];
    let mut space = AddressSpace::new().expect("no address space");
    let mut model = [None; PAGES];
    let mut random = 0x2545_f491_4f6c_dd1d_u64;
    for _ in 0..3000 {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let first = random as usize % PAGES;
        let count = 1 + (random >> 8) as usize % (PAGES - first);
        let kind = kinds[(random >> 16) as usize % kinds.len()];
        let (addr, len) = (BASE + first * FRAME_SIZE, count * FRAME_SIZE);
        let part = &mut model[first..first + count];
        match (random >> 24) % 3 {
            0 => {
                space
                    .map_fixed(addr, len, kind, Backing::Private)
                    .expect("mapping failed");
                part.fill(Some(kind));
            }
            1 => {
                space.unmap(addr, len).expect("unmapping failed");
                part.fill(None);
            }
            _ => {
                let is_covered = part.iter().all(Option::is_some);
                assert_eq!(space.protect(addr, len, kind).is_ok(), is_covered);
                if is_covered {
                    part.fill(Some(kind));
                }
            }
        }
        let _ = space.prepare(addr, 1, UserAccess::Write);
        for (index, expected) in model.iter().enumerate() {
            let page = BASE + index * FRAME_SIZE;
            let found = space.region_at(page).map(|region| region.protection);
            assert_eq!(found, *expected, "wrong region");
            assert!(expected.is_some() || space.entry(page).is_none());
        }
        let borders = space.regions.windows(2);
        assert!(
            borders
                .into_iter()
                .all(|pair| pair[0].end <= pair[1].start && !pair[0].joins(&pair[1])),
            "regions overlap or should be one"
        );
    }
    space.destroy();
}

fn test_pages() {
    let mut space = AddressSpace::new().expect("no address space");
    for (addr, len) in [
        (USER_START - FRAME_SIZE, 1),
        (USER_END, 1),
        (USER_END - 1, 2),
    ] {
        assert!(space.prepare(addr, len, UserAccess::Read).is_err());
        assert!(!is_user_range(addr, len));
    }
    let rw = UserProtection::ReadWrite;
    // Much more than there is memory, but nobody has to have it.
    let huge = space
        .map(0, 1 << 45, UserProtection::None, Backing::Private)
        .expect("a huge mapping");
    let after = space.map(0, 1, rw, Backing::Private).expect("a mapping");
    assert_eq!(after, huge + (1 << 45), "not the first gap");
    assert!(space.map(0, 1 << 45, rw, Backing::Private).is_err());
    space.unmap(huge, 1 << 45).expect("unmapping failed");
    assert_eq!(space.map(0, 1, rw, Backing::Private).ok(), Some(huge));

    // Pages keep what is in them when the rights change.
    write_number(&mut space, huge, 0xaaa1).expect("writing failed");
    let flags = |space: &AddressSpace| space.entry(huge).map(|entry| *entry & !paging::ADDR_MASK);
    let writable = flags(&space);
    for (kind, can_write) in [
        (UserProtection::ReadOnly, false),
        (UserProtection::ReadExecute, false),
        (rw, true),
    ] {
        space.protect(huge, 1, kind).expect("protecting failed");
        assert_eq!(space.prepare(huge, 1, UserAccess::Write).is_ok(), can_write);
        assert_eq!(read_number(&mut space, huge), Ok(0xaaa1));
        let can_run = flags(&space).is_some_and(|flags| flags & paging::NX_FLAG == 0);
        assert!(!paging::nx_enabled() || can_run == (kind == UserProtection::ReadExecute));
    }
    assert_eq!(flags(&space), writable);
    space
        .protect(huge, 1, UserProtection::None)
        .expect("protecting failed");
    assert!(read_number(&mut space, huge).is_err());

    space
        .set_heap_break(USER_HEAP_START + 5000)
        .expect("a heap");
    write_number(&mut space, USER_HEAP_START + 8000, 1).expect("writing to the heap");
    assert!(
        space
            .prepare(USER_HEAP_START + 8192, 1, UserAccess::Read)
            .is_err()
    );
    space
        .set_heap_break(USER_HEAP_START + 1)
        .expect("a small heap");
    space
        .set_heap_break(USER_HEAP_START + 8192)
        .expect("a heap");
    assert_eq!(read_number(&mut space, USER_HEAP_START + 8000), Ok(0));
    space.destroy();
}

fn test_copies() {
    let mut first = AddressSpace::new().expect("no address space");
    let rw = UserProtection::ReadWrite;
    let own = first.map(0, 8192, rw, Backing::Private).expect("a mapping");
    let memory = SharedMemory::new(8192).expect("shared memory");
    let shared = first
        .map(0, 8192, rw, Backing::Shared(memory, 0))
        .expect("a shared mapping");
    for addr in [own, shared] {
        write_number(&mut first, addr, 1).expect("writing failed");
    }

    // An error on the way leaves the first one as it was.
    let frame = first.entry(own).map(|entry| paging::frame_of(*entry).start);
    let frame = frame.expect("no page");
    refcount::set(frame, u16::MAX);
    assert_eq!(first.copy().err(), Some(PagingError::RefcountOverflow));
    refcount::set(frame, 1);
    write_number(&mut first, own, 1).expect("writing after an error");

    let mut second = first.copy().expect("copying failed");
    for addr in [own, shared, shared + FRAME_SIZE] {
        write_number(&mut second, addr, 2).expect("writing failed");
    }
    assert_eq!(read_number(&mut first, own), Ok(1), "not a copy");
    assert_eq!(read_number(&mut first, shared), Ok(2), "not shared");
    assert_eq!(read_number(&mut first, shared + FRAME_SIZE), Ok(2));
    assert!(first.shared_address(own).is_none());
    assert!(first.shared_address(shared + 4) == second.shared_address(shared + 4));
    first.destroy();
    assert_eq!(read_number(&mut second, own), Ok(2));
    assert_eq!(read_number(&mut second, shared), Ok(2));
    second.destroy();
}
