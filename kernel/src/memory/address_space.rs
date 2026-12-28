//! The memory that a program sees.
//!
//! It consists of regions, which say what a program may do where, and what is there. The
//! page tables say which pages exist already. A page is added when it is first used.

use alloc::{sync::Arc, vec::Vec};
use core::{mem, ops::Range, ptr};

use super::{
    frame_allocator::{self, FRAME_SIZE, Frame},
    page::{Page, kernel_pointer},
    page_cache::{self, FileKey},
    paging::{self, PageFlags, PageTable, PagingError},
    refcount,
};
use crate::{fs::MappedFile, security::sandbox::Place, sync::spinlock::SpinLock, time};

/// Programs can use the addresses from here to `USER_END`. As on Linux, those before it stay
/// empty, so that wrong pointers do not lead anywhere.
const USER_START: usize = 0x1_0000;
/// The last page is left out, because some CPUs get confused when a program makes a
/// system call right at the end of its half of the address space.
pub const USER_END: usize = 0x7fff_ffff_f000;
/// The heap grows from here, or from the end of a program that is larger.
const USER_HEAP_START: usize = 0x7000_0000;
/// Where mappings go for which the program does not choose the address.
pub const MMAP_START: usize = 0x1000_0000_0000;
const MMAP_END: usize = USER_END - MOST_ABOVE_STACK - MAX_STACK - STACK_GAP;
/// How much is above the stack at most, so that its address cannot be guessed.
const MOST_ABOVE_STACK: usize = 16 << 30;
/// How far mappings begin after `MMAP_START` at most, and a program that can be anywhere after its
/// first possible address.
const MOST_BEFORE_MAPPINGS: usize = 1 << 40;
/// How far the heap is from the program at most.
const MOST_BEFORE_HEAP: usize = 32 << 20;
pub const MAX_STACK: usize = 1024 * 1024 * 1024;
/// Nothing is put directly below the stack, so that a stack that is too deep ends in an
/// error and not in other data.
const STACK_GAP: usize = 1024 * 1024;

/// As many as on Linux.
const MAX_REGIONS: usize = 65530;
/// So many pages are removed before the other CPUs are told.
const BATCH: usize = 64;
/// When a page of a file is used, those around it that are in memory are added as well,
/// because programs usually need them next.
const NEIGHBORS: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserProtection {
    None,
    ReadOnly,
    ReadExecute,
    ReadWrite,
    /// Only for programs that write their own code while they run, and were made for Linux.
    Everything,
}

impl UserProtection {
    pub const fn allows_write(self) -> bool {
        matches!(self, Self::ReadWrite | Self::Everything)
    }

    pub const fn allows_execute(self) -> bool {
        matches!(self, Self::ReadExecute | Self::Everything)
    }

    const fn allows(self, access: UserAccess) -> bool {
        match access {
            UserAccess::Read => !matches!(self, Self::None),
            UserAccess::Write => self.allows_write(),
            UserAccess::Execute => self.allows_execute(),
        }
    }

    /// `is_own` says that nobody else would notice a change.
    fn page_flags(self, is_own: bool) -> PageFlags {
        match self {
            Self::None => PageFlags::user_no_access(),
            _ if is_own && self.allows_write() => PageFlags::user_writable(self.allows_execute()),
            _ => PageFlags::user_readable(self.allows_execute()),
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
    /// `None` stands for a page that nobody has used yet.
    pages: SpinLock<Vec<Option<Page>>>,
    is_uncached: bool,
}

impl SharedMemory {
    pub fn new(len: usize) -> Result<Arc<Self>, PagingError> {
        let count = len.div_ceil(FRAME_SIZE);
        let mut pages = Vec::new();
        pages
            .try_reserve_exact(count)
            .map_err(|_| PagingError::OutOfFrames)?;
        pages.resize_with(count, || None);
        Ok(Arc::new(Self {
            pages: SpinLock::new(pages),
            is_uncached: false,
        }))
    }

    /// Memory for a device, which cannot wait for pages: all of them are there. If the device does
    /// not look into the caches, programs write around them, too.
    pub fn for_device(
        len: usize,
        is_uncached: bool,
        sandbox: Place,
    ) -> Result<Arc<Self>, PagingError> {
        let count = len.div_ceil(FRAME_SIZE);
        let mut pages = Vec::new();
        pages
            .try_reserve_exact(count)
            .map_err(|_| PagingError::OutOfFrames)?;
        for _ in 0..count {
            let page = Page::new()?.assign(sandbox);
            if is_uncached {
                // The zeros are still in the caches.
                paging::flush_from_caches(page.frame());
            }
            pages.push(Some(page));
        }
        Ok(Arc::new(Self {
            pages: SpinLock::new(pages),
            is_uncached,
        }))
    }

    /// The addresses of pages for a device. They stay as long as this memory.
    pub fn frames(&self, first: usize, count: usize) -> Result<Vec<usize>, PagingError> {
        let mut frames = Vec::new();
        frames
            .try_reserve_exact(count)
            .map_err(|_| PagingError::OutOfFrames)?;
        let pages = self.pages.lock();
        let end = first.checked_add(count).ok_or(PagingError::NotMapped)?;
        for page in pages.get(first..end).ok_or(PagingError::NotMapped)? {
            let page = page.as_ref().ok_or(PagingError::NotMapped)?;
            frames.push(page.frame().start);
        }
        Ok(frames)
    }

    pub fn len(&self) -> usize {
        self.pages.lock().len() * FRAME_SIZE
    }

    /// Whether programs write around the caches.
    pub fn is_uncached(&self) -> bool {
        self.is_uncached
    }

    /// Makes the pages that nobody has used yet, for a device.
    pub fn fill(&self, sandbox: Place) -> Result<(), PagingError> {
        let count = self.pages.lock().len();
        (0..count).try_for_each(|index| self.page(index, sandbox).map(drop))
    }

    /// Memory of pages that others have, too.
    pub fn of(pages: Vec<Page>) -> Arc<Self> {
        Arc::new(Self {
            pages: SpinLock::new(pages.into_iter().map(Some).collect()),
            is_uncached: false,
        })
    }

    /// Reads whole numbers from a position that can be divided by 4. Pages that nobody has used
    /// yet are zero. Programs may write at the same time.
    pub fn read(&self, mut offset: usize, mut output: &mut [u32]) {
        while !output.is_empty() {
            let count = output.len().min((FRAME_SIZE - offset % FRAME_SIZE) / 4);
            let (part, rest) = output.split_at_mut(count);
            let page = {
                let pages = self.pages.lock();
                let page = pages.get(offset / FRAME_SIZE).and_then(Option::as_ref);
                page.and_then(|page| page.share().ok())
            };
            match page {
                // SAFETY: the part of the page is as long as `part`, and `page` keeps it.
                Some(page) => unsafe {
                    let source = kernel_pointer(page.frame()).add(offset % FRAME_SIZE);
                    core::ptr::copy_nonoverlapping(source.cast(), part.as_mut_ptr(), count);
                },
                None => part.fill(0),
            }
            offset += count * 4;
            output = rest;
        }
    }

    /// A page for one more user.
    fn page(&self, index: usize, sandbox: Place) -> Result<Page, PagingError> {
        let find = |new: Option<Page>| {
            let mut pages = self.pages.lock();
            let page = pages.get_mut(index).ok_or(PagingError::NotMapped)?;
            // Somebody else can have been faster.
            if page.is_none() {
                *page = new;
            }
            page.as_ref().map(Page::share).transpose()
        };
        match find(None)? {
            Some(page) => Ok(page),
            None => find(Some(Page::new()?.assign(sandbox)))?.ok_or(PagingError::OutOfFrames),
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
    /// A part of a file, from this position on. The program changes the file itself, or
    /// gets its own copy of a page when it writes.
    File {
        file: Arc<MappedFile>,
        offset: usize,
        is_shared: bool,
    },
}

impl Backing {
    /// What is behind an address that is `distance` further.
    fn after(&self, distance: usize) -> Self {
        let mut after = self.clone();
        match &mut after {
            Self::Private => {}
            Self::Shared(_, offset) | Self::File { offset, .. } => *offset += distance,
        }
        after
    }

    fn is_shared(&self) -> bool {
        matches!(
            self,
            Self::Shared(..)
                | Self::File {
                    is_shared: true,
                    ..
                }
        )
    }

    /// Whether a page may be writable from the start. The first write to a page of a
    /// shared file must be noticed.
    fn is_own(&self, frame: Frame) -> bool {
        match self {
            Self::Shared(..) => true,
            Self::File {
                is_shared: true, ..
            } => false,
            Self::Private | Self::File { .. } => refcount::get(frame.start) <= 1,
        }
    }

    /// Whether `next` continues this one after `len` bytes.
    fn goes_on(&self, len: usize, next: &Self) -> bool {
        match (self, next) {
            (Self::Private, Self::Private) => true,
            (Self::Shared(memory, offset), Self::Shared(next, next_offset)) => {
                Arc::ptr_eq(memory, next) && offset + len == *next_offset
            }
            (
                Self::File {
                    file,
                    offset,
                    is_shared,
                },
                Self::File {
                    file: next,
                    offset: next_offset,
                    is_shared: next_is_shared,
                },
            ) => {
                Arc::ptr_eq(file, next)
                    && offset + len == *next_offset
                    && is_shared == next_is_shared
            }
            _ => false,
        }
    }
}

/// A page of a file that is not in memory. Reading it can take long, so whoever has
/// locked the address space must unlock it, load the page, and try again.
pub struct Needed {
    /// Everything before this address is ready.
    pub addr: usize,
    pub file: Arc<MappedFile>,
    pub index: u64,
}

/// A part of a file in pages, and the file.
pub type FilePart = (Arc<MappedFile>, Range<u64>);

#[derive(Clone)]
pub struct Region {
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

    /// The file behind a part of this region, and which of its pages.
    fn file_part(&self, range: &Range<usize>) -> Option<FilePart> {
        let Backing::File { file, offset, .. } = &self.backing else {
            return None;
        };
        let index = |addr: usize| ((offset + addr - self.start) / FRAME_SIZE) as u64;
        let (start, end) = (range.start.max(self.start), range.end.min(self.end));
        (start < end).then(|| (Arc::clone(file), index(start)..index(end)))
    }

    /// The file, if changes of this region belong to it, and which of its pages.
    pub fn shared_file(&self) -> Option<FilePart> {
        let range = self.start..self.end;
        self.backing
            .is_shared()
            .then(|| self.file_part(&range))
            .flatten()
    }

    /// Whether it is memory that belongs to the program alone and can be changed.
    fn is_data(&self) -> bool {
        self.protection.allows_write() && !self.backing.is_shared()
    }

    /// The addresses where some pages of a file are.
    fn place_of(&self, pages: &Range<u64>) -> Range<usize> {
        let Backing::File { offset, .. } = self.backing else {
            return self.start..self.start;
        };
        let place = |index: u64| {
            let position = usize::try_from(index)
                .unwrap_or(usize::MAX)
                .saturating_mul(FRAME_SIZE);
            position
                .saturating_sub(offset)
                .saturating_add(self.start)
                .min(self.end)
        };
        place(pages.start)..place(pages.end)
    }
}

/// Where a mapping goes that cannot grow where it is.
#[derive(Clone, Copy)]
pub enum Target {
    Stay,
    Anywhere,
    /// There in any case. Nothing may be there.
    Exactly(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemapError {
    /// The range is not in one mapping.
    NoMapping,
    Paging(PagingError),
}

impl From<PagingError> for RemapError {
    fn from(err: PagingError) -> Self {
        Self::Paging(err)
    }
}

/// How much a program may have, in bytes. Its first stack does not count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryLimits {
    pub all: usize,
    /// Memory that belongs to the program alone and can be changed.
    pub data: usize,
}

impl MemoryLimits {
    pub const NONE: Self = Self {
        all: usize::MAX,
        data: usize::MAX,
    };
}

/// Sizes in pages.
#[derive(Clone, Copy, Default)]
pub struct Sizes {
    pub all: usize,
    pub resident: usize,
    pub code: usize,
    pub data: usize,
    pub stack: usize,
}

/// A region, for `/proc`. Closing the file takes the lock of the file system.
pub struct Mapping {
    pub range: Range<usize>,
    pub protection: UserProtection,
    pub offset: usize,
    pub is_shared: bool,
    pub file: Option<Arc<MappedFile>>,
    pub is_heap: bool,
    pub is_stack: bool,
    /// What it is, if the kernel has put it there.
    pub name: Option<&'static str>,
}

pub struct AddressSpace {
    p4_frame: Frame,
    p4: *mut PageTable,
    /// Sorted by address. They do not overlap.
    regions: Vec<Region>,
    heap_start: usize,
    pub heap_break: usize,
    /// Where the first stack begins, which ends at `stack_top`.
    stack_start: usize,
    stack_top: usize,
    /// Mappings without an address go into the first gap after this.
    mappings_start: usize,
    /// Where the two pages are with which programs read the clock.
    clock: usize,
    /// Whether addresses are chosen so that nobody can guess them.
    is_random: bool,
    pub limits: MemoryLimits,
    /// The sandbox for which new pages count.
    pub sandbox: Place,
    /// Whether memory can be writable and executable at the same time.
    pub allows_new_code: bool,
    /// How many pages it has now, also those that others have too.
    resident: usize,
    /// What was behind regions that are gone. Closing a file takes the lock of the file
    /// system, so the owner drops this when the address space is unlocked again.
    removed: Vec<Backing>,
}

// SAFETY: the pointer leads to page tables that belong to this address space alone.
unsafe impl Send for AddressSpace {}

/// Whether all of a range is in the part of the address space that programs use.
pub fn is_user_range(addr: usize, len: usize) -> bool {
    addr >= USER_START && addr.checked_add(len).is_some_and(|end| end <= USER_END)
}

/// A random number of pages, in bytes, that is less than `most`, which is a power of two.
fn random_distance(most: usize) -> usize {
    let mut bytes = [0; size_of::<usize>()];
    crate::entropy::fill_random(&mut bytes);
    usize::from_ne_bytes(bytes) % most & !(FRAME_SIZE - 1)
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
            heap_start: USER_HEAP_START,
            heap_break: USER_HEAP_START,
            stack_top: USER_END,
            stack_start: USER_END,
            mappings_start: MMAP_START,
            clock: USER_END,
            is_random: false,
            limits: MemoryLimits::NONE,
            sandbox: 0,
            allows_new_code: false,
            resident: 0,
            removed: Vec::new(),
        })
    }

    /// Puts everything that comes later at addresses that nobody can guess.
    pub fn randomize(&mut self) {
        self.is_random = true;
        self.stack_top -= random_distance(MOST_ABOVE_STACK);
        self.stack_start = self.stack_top;
        self.mappings_start += random_distance(MOST_BEFORE_MAPPINGS);
    }

    /// Where a program that can be anywhere goes, if `first` is the first possible address.
    pub fn program_base(&self, first: usize) -> usize {
        match self.is_random {
            true => first + random_distance(MOST_BEFORE_MAPPINGS),
            false => first,
        }
    }

    pub fn p4_phys(&self) -> usize {
        self.p4_frame.start
    }

    pub fn resident_pages(&self) -> usize {
        self.resident
    }

    /// What `/proc` says about the memory.
    pub fn sizes(&self) -> Sizes {
        let mut sizes = Sizes {
            resident: self.resident,
            ..Sizes::default()
        };
        for region in &self.regions {
            let pages = (region.end - region.start) / FRAME_SIZE;
            sizes.all += pages;
            if region.end > self.stack_start {
                sizes.stack += pages;
            } else if region.protection.allows(UserAccess::Execute) {
                sizes.code += pages;
            } else if region.protection.allows_write() {
                sizes.data += pages;
            }
        }
        sizes
    }

    pub fn mappings(&self) -> Vec<Mapping> {
        let mapping = |region: &Region| {
            let (file, offset, is_shared) = match &region.backing {
                Backing::Private => (None, 0, false),
                Backing::Shared(_, offset) => (None, *offset, true),
                Backing::File {
                    file,
                    offset,
                    is_shared,
                } => (Some(Arc::clone(file)), *offset, *is_shared),
            };
            Mapping {
                range: region.start..region.end,
                protection: region.protection,
                offset,
                is_shared,
                file,
                is_heap: region.start == self.heap_start,
                is_stack: region.end > self.stack_start,
                name: match region.start.wrapping_sub(self.clock) {
                    0 => Some("[vvar]"),
                    FRAME_SIZE => Some("[vdso]"),
                    _ => None,
                },
            }
        };
        self.regions.iter().map(mapping).collect()
    }

    /// How many pages of a range are in memory, and how many of them were changed.
    pub fn used_pages(&self, range: Range<usize>) -> (usize, usize) {
        let (mut present, mut changed) = (0, 0);
        // SAFETY: the tables belong to this address space, and are only read.
        unsafe {
            paging::for_each_page(self.p4, range, |_, entry| {
                present += 1;
                changed += usize::from(paging::is_dirty(*entry));
                true
            });
        }
        (present, changed)
    }

    /// Removes all regions, for the end of the program.
    pub fn remove_all(&mut self) -> Vec<Region> {
        self.clear(USER_START..USER_END);
        mem::take(&mut self.regions)
    }

    /// Frees everything. It must not be in use on any CPU, nor any lock be held.
    pub fn destroy(mut self) {
        // The last users of files close them here.
        drop(self.remove_all());
        // SAFETY: nobody uses the tables, and `clear` has emptied them.
        unsafe { paging::free_user_page_tables(self.p4) };
        frame_allocator::free_frame(self.p4_frame);
    }

    // Regions

    /// The number of the first region that ends after an address.
    fn first_after(&self, addr: usize) -> usize {
        self.regions.partition_point(|region| region.end <= addr)
    }

    pub fn is_mapped(&self, addr: usize) -> bool {
        self.region_at(addr).is_some()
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

    pub fn take_removed(&mut self) -> Vec<Backing> {
        mem::take(&mut self.removed)
    }

    /// Makes room for removing a range, which can split two regions.
    fn reserve_removal(&mut self, added: usize) -> Result<(), PagingError> {
        self.reserve_regions(2 + added)?;
        self.removed
            .try_reserve(self.regions.len() + 2)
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
    pub fn find_gap(&self, len: usize) -> Option<usize> {
        let mut start = self.mappings_start;
        for region in &self.regions[self.first_after(start)..] {
            if region.start.saturating_sub(start) >= len {
                break;
            }
            start = region.end;
        }
        (start.checked_add(len)? <= MMAP_END).then_some(start)
    }

    /// Whether a program may ask for so much at once. Asking for more than there is, is
    /// allowed, because programs do not use everything. But not if it can never work, or
    /// is over a limit. What is in the range now will be replaced.
    fn check_amount(
        &self,
        range: Range<usize>,
        protection: UserProtection,
        backing: &Backing,
    ) -> Result<(), PagingError> {
        let is_data = protection.allows_write() && !backing.is_shared();
        if is_data && range.len() / FRAME_SIZE > frame_allocator::stats().total_frames {
            return Err(PagingError::OutOfFrames);
        }
        let added = range.end.min(self.stack_start).saturating_sub(range.start);
        let fits = |limit: usize, counts: fn(&Region) -> bool| {
            // Counting takes time, and hardly any program has a limit.
            if limit == usize::MAX || added == 0 {
                return true;
            }
            let present = self.amount(0..self.stack_start, counts);
            present - self.amount(range.clone(), counts) + added <= limit
        };
        if fits(self.limits.all, |_| true) && (!is_data || fits(self.limits.data, Region::is_data))
        {
            Ok(())
        } else {
            Err(PagingError::OutOfFrames)
        }
    }

    /// Bytes of certain regions in a range, without the first stack.
    fn amount(&self, range: Range<usize>, counts: impl Fn(&Region) -> bool) -> usize {
        let end = range.end.min(self.stack_start);
        self.regions[self.first_after(range.start)..]
            .iter()
            .take_while(|region| region.start < end)
            .filter(|region| counts(region))
            .map(|region| {
                let start = region.start.max(range.start);
                region.end.min(end).saturating_sub(start)
            })
            .sum()
    }

    /// Adds the first stack.
    pub fn map_stack(&mut self, len: usize) -> Result<(), PagingError> {
        let start = self.stack_top - len;
        self.stack_start = start;
        self.map_new(
            start..self.stack_top,
            UserProtection::ReadWrite,
            Backing::Private,
        )
    }

    /// Where the first stack may begin to grow: at its end, or a bit before, so that the place
    /// within a page cannot be guessed either.
    pub fn first_stack_pointer(&self) -> usize {
        match self.is_random {
            true => self.stack_top - random_distance(FRAME_SIZE * 256) / 256,
            false => self.stack_top,
        }
    }

    /// Lets the heap begin after a program that ends here.
    pub fn start_heap_after(&mut self, end: usize) {
        self.heap_start = USER_HEAP_START.max(paging::align_up(end, FRAME_SIZE));
        if self.is_random {
            self.heap_start += random_distance(MOST_BEFORE_HEAP);
        }
        self.heap_break = self.heap_start;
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
        self.reserve_regions(1)?;
        let hint = paging::align_down(hint, FRAME_SIZE);
        let start = if is_user_range(hint, len) && self.is_free(&(hint..hint + len)) {
            hint
        } else {
            self.find_gap(len).ok_or(PagingError::OutOfFrames)?
        };
        self.check_amount(start..start + len, protection, &backing)?;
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
        self.check_amount(range.clone(), protection, &backing)?;
        self.reserve_removal(1)?;
        self.remove(range.clone());
        self.insert(range, protection, backing);
        Ok(())
    }

    /// Adds a region, or fails if something is there.
    pub fn map_new(
        &mut self,
        range: Range<usize>,
        protection: UserProtection,
        backing: Backing,
    ) -> Result<(), PagingError> {
        let range = pages(range.start, range.len())?;
        if !self.is_free(&range) {
            return Err(PagingError::AlreadyMapped);
        }
        self.check_amount(range.clone(), protection, &backing)?;
        self.reserve_regions(1)?;
        self.insert(range, protection, backing);
        Ok(())
    }

    /// Adds the pages with which programs read the clock, and returns where the functions are.
    pub fn map_clock(&mut self) -> Result<usize, PagingError> {
        let pages = time::shared::pages()?;
        let len = pages.len() * FRAME_SIZE;
        let start = self.find_gap(len).ok_or(PagingError::OutOfFrames)?;
        let functions = start + FRAME_SIZE;
        let (state, code) = (UserProtection::ReadOnly, UserProtection::ReadExecute);
        self.map_new(start..functions, state, Backing::Private)?;
        self.map_new(functions..start + len, code, Backing::Private)?;
        self.clock = start;
        // Others have the same pages, so whoever writes gets a copy.
        for ((page, protection), addr) in
            pages.into_iter().zip([state, code]).zip([start, functions])
        {
            self.put(addr, page, protection.page_flags(false))?;
        }
        Ok(functions)
    }

    pub fn unmap(&mut self, addr: usize, len: usize) -> Result<(), PagingError> {
        let range = pages(addr, len)?;
        self.reserve_removal(0)?;
        self.remove(range);
        Ok(())
    }

    /// Changes the length of a mapping, which keeps its contents. If it has to go somewhere
    /// else for that, `target` says where. Returns where it is.
    pub fn remap(
        &mut self,
        addr: usize,
        len: usize,
        new_len: usize,
        target: Target,
    ) -> Result<usize, RemapError> {
        let old = pages(addr, checked_len(len)?)?;
        let new_len = checked_len(new_len)?;
        let region = self.region_at(old.start).ok_or(RemapError::NoMapping)?;
        if region.end < old.end {
            return Err(RemapError::NoMapping);
        }
        let protection = region.protection;
        let backing = region.backing.after(old.start - region.start);
        let may_stay = !matches!(target, Target::Exactly(_));
        if may_stay && new_len <= old.len() {
            if new_len < old.len() {
                self.unmap(old.start + new_len, old.len() - new_len)?;
            }
            return Ok(old.start);
        }
        // Only what is new counts for the limits.
        let added = new_len.saturating_sub(old.len());
        let grown = old.end..old.end.saturating_add(added);
        if may_stay && is_user_range(grown.start, added) && self.is_free(&grown) {
            self.check_amount(grown.clone(), protection, &backing)?;
            self.reserve_regions(1)?;
            self.insert(grown, protection, backing.after(old.len()));
            return Ok(old.start);
        }
        self.reserve_removal(1)?;
        let start = match target {
            Target::Stay => return Err(PagingError::OutOfFrames.into()),
            Target::Anywhere => self.find_gap(new_len).ok_or(PagingError::OutOfFrames)?,
            Target::Exactly(start) => start,
        };
        let new = pages(start, new_len)?;
        if new.start != start || !self.is_free(&new) {
            return Err(PagingError::AlreadyMapped.into());
        }
        let end = new.start + old.len().min(new_len);
        self.check_amount(end..new.end, protection, &backing)?;
        self.insert(new.clone(), protection, backing);
        let moved = old.start..old.start + old.len().min(new_len);
        let result = self.move_pages(moved.clone(), new.start);
        if result.is_err() {
            // The tables there exist, so this cannot fail.
            let _ = self.move_pages(new.start..end, moved.start);
        }
        // Until here, others have only used the same pages at the old place.
        self.flush_others();
        self.remove(if result.is_ok() { old } else { new });
        result?;
        Ok(start)
    }

    /// Moves the pages of a range to a place where none are.
    fn move_pages(&mut self, from: Range<usize>, to: usize) -> Result<(), PagingError> {
        let mut position = from.start;
        while position < from.end {
            let mut found = None;
            // SAFETY: the tables belong to this address space.
            position = unsafe {
                paging::for_each_page(self.p4, position..from.end, |virt, entry| {
                    found = Some((virt, *entry));
                    false
                })
            };
            let Some((virt, entry)) = found else {
                break;
            };
            let place = to + (virt - from.start);
            let frame = paging::frame_of(entry).start;
            // SAFETY: nothing is at the new place, which takes over the reference.
            unsafe { paging::map_page_at(self.p4, place, frame, PageFlags::of(entry))? };
            if let Some(entry) = self.entry(virt) {
                *entry = 0;
            }
            paging::flush(virt);
        }
        Ok(())
    }

    /// Forgets the contents of a range, but keeps the regions.
    pub fn discard(&mut self, addr: usize, len: usize) -> Result<(), PagingError> {
        let range = pages(addr, len)?;
        self.clear(range);
        Ok(())
    }

    /// The caller has called `reserve_removal`.
    fn remove(&mut self, range: Range<usize>) {
        let removed = self.isolate(&range);
        if removed.is_empty() {
            return;
        }
        self.clear(range);
        let files = self.regions.drain(removed).map(|region| region.backing);
        self.removed
            .extend(files.filter(|backing| matches!(backing, Backing::File { .. })));
    }

    /// Whether there is memory in the whole range.
    pub fn has_all(&self, addr: usize, len: usize) -> bool {
        pages(addr, len).is_ok_and(|range| self.is_covered(&range))
    }

    /// The shared files in a range, which its changes belong to.
    pub fn shared_files(&self, addr: usize, len: usize) -> Result<Vec<FilePart>, PagingError> {
        let range = pages(addr, len)?;
        let regions = &self.regions[self.first_after(range.start)..];
        let mut files = Vec::new();
        for region in regions
            .iter()
            .take_while(|region| region.start < range.end)
            .filter(|region| region.backing.is_shared())
        {
            if let Some(part) = region.file_part(&range) {
                files.try_reserve(1).map_err(|_| PagingError::OutOfFrames)?;
                files.push(part);
            }
        }
        Ok(files)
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
        if protection.allows_write() && self.limits.data != usize::MAX {
            let new = self.amount(range.clone(), |region| {
                !region.backing.is_shared() && !region.is_data()
            });
            if self.amount(0..self.stack_start, Region::is_data) + new > self.limits.data {
                return Err(PagingError::OutOfFrames);
            }
        }
        self.reserve_regions(2)?;
        let changed = self.isolate(&range);
        for index in changed.clone() {
            let region = &mut self.regions[index];
            region.protection = protection;
            let backing = &region.backing;
            // SAFETY: the tables belong to this address space.
            unsafe {
                paging::for_each_page(self.p4, region.start..region.end, |virt, entry| {
                    let frame = paging::frame_of(*entry);
                    *entry = protection.page_flags(backing.is_own(frame)).entry(frame);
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
        if !(self.heap_start..MMAP_START).contains(&new_break) {
            return Err(PagingError::NotMapped);
        }
        let old_end = paging::align_up(self.heap_break, FRAME_SIZE);
        let new_end = paging::align_up(new_break, FRAME_SIZE);
        self.reserve_removal(0)?;
        if new_end < old_end {
            self.remove(new_end..old_end);
        } else if new_end > old_end {
            let protection = UserProtection::ReadWrite;
            self.check_amount(self.heap_start..new_end, protection, &Backing::Private)?;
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
        self.clear_if(range, |_, _| true);
    }

    /// Removes the pages of files that are in the cache as well, so that they can leave
    /// the memory. The program gets them back when it uses them.
    pub fn release_files(&mut self) {
        for index in 0..self.regions.len() {
            let region = &self.regions[index];
            let Backing::File { file, offset, .. } = &region.backing else {
                continue;
            };
            let (start, offset, key) = (region.start, *offset, file.key());
            self.clear_if(start..region.end, |addr, frame| {
                let index = (offset + addr - start) / FRAME_SIZE;
                page_cache::has_frame(key, index as u64, frame)
            });
        }
    }

    /// Removes the pages of a range that `is_unwanted` picks.
    fn clear_if(&mut self, range: Range<usize>, is_unwanted: impl Fn(usize, Frame) -> bool) {
        let mut position = range.start;
        while position < range.end {
            let mut frames = [Frame { start: 0 }; BATCH];
            let mut count = 0;
            // SAFETY: the tables belong to this address space.
            position = unsafe {
                paging::for_each_page(self.p4, position..range.end, |virt, entry| {
                    let frame = paging::frame_of(*entry);
                    if !is_unwanted(virt, frame) {
                        return true;
                    }
                    *entry = 0;
                    frames[count] = frame;
                    count += 1;
                    paging::flush(virt);
                    count < BATCH
                })
            };
            if count > 0 {
                // Other CPUs could still write to the pages before this.
                self.flush_others();
            }
            self.resident -= count;
            for frame in &frames[..count] {
                // SAFETY: the page table had this reference, and no CPU uses it any more.
                drop(unsafe { Page::from_frame(*frame) });
            }
        }
    }

    /// The entry of an existing page.
    fn entry(&self, page: usize) -> Option<&'static mut u64> {
        // SAFETY: the tables belong to this address space.
        unsafe { paging::get_pte_mut(self.p4, page) }.filter(|entry| paging::is_page(**entry))
    }

    /// Whether each page of a range is in memory for this program, as numbers for `mincore`.
    /// Nothing if a part is not mapped.
    pub fn present(&self, range: Range<usize>) -> Option<Vec<u8>> {
        if !self.has_all(range.start, range.len()) {
            return None;
        }
        let pages = range.step_by(FRAME_SIZE);
        Some(
            pages
                .map(|page| self.entry(page).is_some().into())
                .collect(),
        )
    }

    /// Puts a page where none is yet.
    fn put(&mut self, addr: usize, page: Page, flags: PageFlags) -> Result<(), PagingError> {
        // SAFETY: the address is unused, and the page table gets the reference below.
        unsafe { paging::map_page_at(self.p4, addr, page.frame().start, flags)? };
        page.into_frame();
        self.resident += 1;
        Ok(())
    }

    /// Adds a page that does not exist yet. Returns false if it has to be read first.
    fn add_page(&mut self, addr: usize, access: UserAccess) -> Result<bool, PagingError> {
        let region = self.region_at(addr).ok_or(PagingError::NotMapped)?;
        let flags = region.protection.page_flags(true);
        let distance = addr - region.start;
        let page = match &region.backing {
            Backing::Private => Page::new()?.assign(self.sandbox),
            Backing::Shared(memory, offset) => {
                let page = memory.page((offset + distance) / FRAME_SIZE, self.sandbox)?;
                let flags = match memory.is_uncached {
                    true => flags.around_caches(),
                    false => flags,
                };
                self.put(addr, page, flags)?;
                return Ok(true);
            }
            Backing::File {
                file,
                offset,
                is_shared,
            } => {
                let key = file.key();
                let index = ((offset + distance) / FRAME_SIZE) as u64;
                let Some(page) = page_cache::get(key, index)? else {
                    return Ok(false);
                };
                if access != UserAccess::Write {
                    let flags = region.protection.page_flags(false);
                    self.put(addr, page, flags)?;
                    self.add_neighbors(addr);
                    return Ok(true);
                }
                if !is_shared {
                    page.copy()?.assign(self.sandbox)
                } else if page_cache::mark_dirty(key, index) {
                    page
                } else {
                    return Ok(false);
                }
            }
        };
        self.put(addr, page, flags)?;
        Ok(true)
    }

    /// Adds the pages of a file around an address that are in memory already.
    fn add_neighbors(&mut self, addr: usize) {
        const WINDOW: usize = NEIGHBORS * FRAME_SIZE;
        let Some(region) = self.region_at(addr) else {
            return;
        };
        let Backing::File { file, offset, .. } = &region.backing else {
            return;
        };
        let start = paging::align_down(addr, WINDOW);
        let range = start.max(region.start)..(start + WINDOW).min(region.end);
        let first = ((offset + range.start - region.start) / FRAME_SIZE) as u64;
        let flags = region.protection.page_flags(false);
        let mut pages = [const { None }; NEIGHBORS];
        let count = range.len() / FRAME_SIZE;
        page_cache::get_many(file.key(), first, &mut pages[..count]);
        for (addr, page) in range.step_by(FRAME_SIZE).zip(pages) {
            if let Some(page) = page
                && self.entry(addr).is_none()
                && self.put(addr, page, flags).is_err()
            {
                return;
            }
        }
    }

    /// Makes an existing page writable. Returns false if it has to be read again.
    fn make_writable(&mut self, addr: usize) -> Result<bool, PagingError> {
        let region = self.region_at(addr).ok_or(PagingError::NotMapped)?;
        let flags = region.protection.page_flags(true);
        if let Backing::File {
            file,
            offset,
            is_shared: true,
        } = &region.backing
        {
            let index = (offset + addr - region.start) / FRAME_SIZE;
            if !page_cache::mark_dirty(file.key(), index as u64) {
                return Ok(false);
            }
            let entry = self.entry(addr).ok_or(PagingError::NotMapped)?;
            *entry = flags.entry(paging::frame_of(*entry));
            // CPUs that still know the old entry only fault once more.
            paging::flush(addr);
            return Ok(true);
        }
        self.make_own(addr, flags)?;
        Ok(true)
    }

    /// Gives this program its own copy of a page, if it does not have the only one.
    fn make_own(&mut self, addr: usize, flags: PageFlags) -> Result<(), PagingError> {
        let entry = self.entry(addr).ok_or(PagingError::NotMapped)?;
        // SAFETY: the entry has this reference. It gets it back, or a new one.
        let old = unsafe { Page::from_frame(paging::frame_of(*entry)) };
        if old.is_only_one() {
            // It can be from before the program came into a sandbox.
            *entry = flags.entry(old.assign(self.sandbox).into_frame());
            paging::flush(addr);
            self.flush_others();
            return Ok(());
        }
        let new = match old.copy() {
            Ok(new) => new.assign(self.sandbox),
            Err(err) => {
                old.into_frame();
                return Err(err);
            }
        };
        *entry = flags.entry(new.into_frame());
        paging::flush(addr);
        self.flush_others();
        // Only now can no thread read the old page any more, which its other user may
        // write from here on. If that one copies it at the same time, nobody needs it.
        drop(old);
        Ok(())
    }

    /// Makes memory usable in one way: adds pages that were not used yet, and gives
    /// this program its own copy of a page before it is written. Stops at a page that has
    /// to be read from a file first.
    pub fn prepare(
        &mut self,
        addr: usize,
        len: usize,
        access: UserAccess,
    ) -> Result<Option<Needed>, PagingError> {
        for page in pages(addr, len)?.step_by(FRAME_SIZE) {
            let region = self.region_at(page).ok_or(PagingError::NotMapped)?;
            if !region.protection.allows(access) {
                return Err(PagingError::NotMapped);
            }
            let is_ready = match self.entry(page) {
                None => self.add_page(page, access)?,
                Some(entry) if access == UserAccess::Write && !paging::is_writable(*entry) => {
                    self.make_writable(page)?
                }
                Some(_) => true,
            };
            if !is_ready {
                let region = self.region_at(page).ok_or(PagingError::NotMapped)?;
                let (file, indexes) = region
                    .file_part(&(page..page + FRAME_SIZE))
                    .ok_or(PagingError::NotMapped)?;
                return Ok(Some(Needed {
                    addr: page.max(addr),
                    file,
                    index: indexes.start,
                }));
            }
        }
        Ok(None)
    }

    /// The pages of a range, which has to be prepared, for somebody else who uses them, too.
    pub fn share_pages(&self, range: Range<usize>) -> Result<Vec<Page>, PagingError> {
        let mut pages = Vec::new();
        for addr in range.step_by(FRAME_SIZE) {
            let entry = self.entry(addr).ok_or(PagingError::NotMapped)?;
            // SAFETY: the page table has a reference as long as it is not changed, which needs
            // `self`. This one only leads to another.
            let page = unsafe { Page::from_frame(paging::frame_of(*entry)) };
            let shared = page.share();
            page.into_frame();
            pages.push(shared?);
        }
        Ok(pages)
    }

    /// Makes sure that this program faults when it next writes to these pages of a file,
    /// or uses them at all if they are no longer part of the file.
    pub fn restrict_file(&mut self, file: FileKey, pages: &Range<u64>, is_gone: bool) {
        let is_affected = |region: &Region| match &region.backing {
            Backing::File {
                file: mapped,
                is_shared,
                ..
            } => mapped.key() == file && (is_gone || *is_shared),
            _ => false,
        };
        let mut index = 0;
        while let Some(found) = self.regions[index..].iter().position(is_affected) {
            index += found;
            let region = &self.regions[index];
            let range = region.place_of(pages);
            let flags = region.protection.page_flags(false);
            index += 1;
            if is_gone {
                self.clear(range);
                continue;
            }
            let mut has_changed = false;
            // SAFETY: the tables belong to this address space.
            unsafe {
                paging::for_each_page(self.p4, range, |virt, entry| {
                    if paging::is_writable(*entry) {
                        *entry = flags.entry(paging::frame_of(*entry));
                        paging::flush(virt);
                        has_changed = true;
                    }
                    true
                });
            }
            if has_changed {
                self.flush_others();
            }
        }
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
        copy.heap_start = self.heap_start;
        copy.heap_break = self.heap_break;
        copy.stack_top = self.stack_top;
        copy.stack_start = self.stack_start;
        copy.mappings_start = self.mappings_start;
        copy.clock = self.clock;
        copy.is_random = self.is_random;
        copy.limits = self.limits;
        copy.allows_new_code = self.allows_new_code;
        copy.sandbox = self.sandbox;
        copy.reserve_regions(self.regions.len())?;
        for region in &self.regions {
            copy.regions.push(region.clone());
            let is_shared = region.backing.is_shared();
            if is_shared && matches!(region.backing, Backing::File { .. }) {
                // The copy finds these pages in the cache.
                continue;
            }
            let mut result = Ok(());
            // SAFETY: the tables belong to these two address spaces.
            unsafe {
                paging::for_each_page(self.p4, region.start..region.end, |virt, entry| {
                    let frame = paging::frame_of(*entry);
                    // The entry keeps its reference.
                    let own = Page::from_frame(frame);
                    let page = own.share();
                    own.into_frame();
                    let page = match page {
                        Ok(page) => page,
                        Err(err) => {
                            result = Err(err);
                            return false;
                        }
                    };
                    let flags = region.protection.page_flags(is_shared);
                    if !is_shared && paging::is_writable(*entry) {
                        *entry = flags.entry(frame);
                        paging::flush(virt);
                    }
                    result = copy.put(virt, page, flags);
                    result.is_ok()
                });
            }
            result?;
        }
        Ok(())
    }

    /// Writes to this address space, also when another one is active. Fails if a page has
    /// to be read from a file first.
    pub fn write(&mut self, addr: usize, bytes: &[u8]) -> Result<(), PagingError> {
        if self
            .prepare(addr, bytes.len(), UserAccess::Write)?
            .is_some()
        {
            return Err(PagingError::NotMapped);
        }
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

    /// Writes inside one page, also if the program may only read it. It must be there already.
    /// Fails for memory that others share.
    pub fn write_forced(&mut self, addr: usize, bytes: &[u8]) -> Result<(), PagingError> {
        let region = self.region_at(addr).ok_or(PagingError::NotMapped)?;
        if region.protection.allows_write() {
            return self.write(addr, bytes);
        }
        if region.backing.is_shared() {
            return Err(PagingError::NotMapped);
        }
        let page = paging::align_down(addr, FRAME_SIZE);
        let flags = region.protection.page_flags(true);
        self.make_own(page, flags)?;
        let (target, len) = self.kernel_address(addr)?;
        if bytes.len() > len {
            return Err(PagingError::NotMapped);
        }
        // SAFETY: the frame belongs only to this address space, and `len` ends in it.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len()) };
        Ok(())
    }

    /// Reads from this address space, as `write` writes.
    pub fn read(&mut self, addr: usize, output: &mut [u8]) -> Result<(), PagingError> {
        if self
            .prepare(addr, output.len(), UserAccess::Read)?
            .is_some()
        {
            return Err(PagingError::NotMapped);
        }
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

    /// What this address means to all programs that share the memory: a number for the
    /// memory, and the position in it. `None` if no other program can have it.
    ///
    /// The number is never that of a page table, which is a multiple of the page size.
    pub fn shared_position(&self, addr: usize) -> Option<(usize, usize)> {
        let region = self.region_at(addr)?;
        let distance = addr - region.start;
        match &region.backing {
            Backing::Shared(memory, offset) => {
                Some((Arc::as_ptr(memory) as usize | 1, offset + distance))
            }
            Backing::File {
                file,
                offset,
                is_shared: true,
            } => {
                let FileKey { volume, ino } = file.key();
                let number = (volume as usize) << 40 ^ (ino as usize) << 1 | 1;
                Some((number, offset + distance))
            }
            Backing::Private | Backing::File { .. } => None,
        }
    }
}

/// The length of a region in whole pages. It cannot be empty.
fn checked_len(len: usize) -> Result<usize, PagingError> {
    if len == 0 {
        return Err(PagingError::NotMapped);
    }
    paging::checked_align_up(len, FRAME_SIZE).ok_or(PagingError::OutOfFrames)
}

pub fn self_test() {
    let free_before = frame_allocator::stats().free_frames;
    test_regions();
    test_pages();
    test_limits();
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
        assert!(!paging::nx_enabled() || can_run == kind.allows_execute());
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

fn test_limits() {
    const PAGE: usize = FRAME_SIZE;

    let mut space = AddressSpace::new().expect("no address space");
    let (rw, ro) = (UserProtection::ReadWrite, UserProtection::ReadOnly);
    space.map_stack(16 * PAGE).expect("a stack");
    space.limits = MemoryLimits {
        all: 8 * PAGE,
        data: 4 * PAGE,
    };
    let map = |space: &mut AddressSpace, pages: usize, protection| {
        space.map(0, pages * PAGE, protection, Backing::Private)
    };
    let data = map(&mut space, 3, rw).expect("less than the limit");
    assert!(map(&mut space, 2, rw).is_err(), "too much data");
    let fixed = map(&mut space, 5, ro).expect("as much as the limit");
    assert!(map(&mut space, 1, ro).is_err(), "too much memory");
    assert!(space.protect(fixed, 2 * PAGE, rw).is_err());
    space.protect(fixed, PAGE, rw).expect("the last page");
    space.protect(data, 3 * PAGE, rw).expect("nothing new");
    space
        .map_fixed(data, 3 * PAGE, rw, Backing::Private)
        .expect("in place of the old");
    // The stack is not part of it, also when something joins it.
    space
        .map_fixed(USER_END - PAGE, PAGE, ro, Backing::Private)
        .expect("in the stack");
    assert!(space.set_heap_break(USER_HEAP_START + 1).is_err());
    space.unmap(fixed, PAGE).expect("unmapping failed");
    space.set_heap_break(USER_HEAP_START + 1).expect("a heap");
    assert!(space.set_heap_break(USER_HEAP_START + PAGE + 1).is_err());
    let mut copy = space.copy().expect("copying failed");
    assert!(map(&mut copy, 1, ro).is_err(), "no limits in the copy");
    copy.destroy();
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
    assert!(first.shared_position(own).is_none());
    assert!(first.shared_position(shared + 4) == second.shared_position(shared + 4));
    first.destroy();
    assert_eq!(read_number(&mut second, own), Ok(2));
    assert_eq!(read_number(&mut second, shared), Ok(2));
    second.destroy();
}
