//! Memory of a program: its address space, with the files that are mapped into it.

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    mem::ManuallyDrop,
    ops::Range,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use super::MmapError;
use crate::{
    fs::{self, MappedFile, VfsError},
    memory::{
        address_space::{
            AddressSpace, Backing, FilePart, Mapping, RemapError, SharedMemory, Sizes, Target,
            UserAccess, UserProtection,
        },
        frame_allocator,
        page::Page,
        page_cache::{self, FileKey},
        paging::PagingError,
        uaccess,
    },
    sched::{self, Event},
    security::{
        Credentials,
        sandbox::{self, Place as SandboxPlace, SandboxId},
    },
    signal::Signal,
    sync::mutex::{Mutex, Rank},
};

/// All threads of a program share it, and the child of a `vfork` borrows it.
pub struct Memory {
    root: usize,
    space: Mutex<ManuallyDrop<AddressSpace>>,
    /// How many processes run in it.
    processes: AtomicUsize,
    /// Stands for the user and the sandbox of the program. A processor that goes from one to
    /// another forgets what it has learned about jumps.
    domain: AtomicU64,
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: nobody else has a reference, and it is not used again.
        unsafe { ManuallyDrop::take(self.space.get_mut()) }.destroy();
    }
}

/// Why memory cannot be used.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unusable {
    /// Nothing is there, or the program may not use it in this way.
    Forbidden,
    OutOfMemory,
    /// The file ends before it, or cannot be read.
    NoContents,
}

impl Unusable {
    /// What a program gets that tried it.
    pub fn signal(self) -> Signal {
        match self {
            Self::Forbidden => Signal::Segv,
            Self::NoContents => Signal::Bus,
            Self::OutOfMemory => Signal::Kill,
        }
    }
}

impl From<PagingError> for Unusable {
    fn from(err: PagingError) -> Self {
        match err {
            PagingError::OutOfFrames
            | PagingError::RefcountOverflow
            | PagingError::RefcountUnavailable => Self::OutOfMemory,
            PagingError::AlreadyMapped | PagingError::NotMapped | PagingError::HugePage => {
                Self::Forbidden
            }
        }
    }
}

impl From<VfsError> for Unusable {
    fn from(err: VfsError) -> Self {
        match err {
            VfsError::OutOfMemory => Self::OutOfMemory,
            _ => Self::NoContents,
        }
    }
}

impl Memory {
    pub fn new(space: AddressSpace) -> Arc<Self> {
        Arc::new(Self {
            root: space.p4_phys(),
            space: Mutex::new(Rank::AddressSpace, ManuallyDrop::new(space)),
            processes: AtomicUsize::new(1),
            domain: AtomicU64::new(1),
        })
    }

    /// Notes for whom the program runs, before it does.
    pub fn belong_to(&self, credentials: &Credentials) {
        let sandbox = credentials
            .sandbox
            .map_or(0, |sandbox| sandbox.place() as u64 + 1);
        let domain = sandbox << 33 | u64::from(credentials.euid) << 1 | 1;
        self.domain.store(domain, Ordering::Relaxed);
    }

    /// Never 0.
    pub fn domain(&self) -> u64 {
        self.domain.load(Ordering::Relaxed)
    }

    /// New pages count for a sandbox from now on, if only one process has this memory.
    pub fn join(&self, sandbox: SandboxPlace) {
        if self.processes.load(Ordering::Relaxed) == 1 {
            self.space.lock().sandbox = sandbox;
        }
    }

    /// Physical address of the page tables. It also tells programs apart.
    pub fn root(&self) -> usize {
        self.root
    }

    pub fn sizes(&self) -> Sizes {
        self.space.lock().sizes()
    }

    pub fn mappings(&self) -> Vec<Mapping> {
        self.space.lock().mappings()
    }

    /// How many pages of a range are in memory, and how many of them were changed.
    pub fn used_pages(&self, range: core::ops::Range<usize>) -> (usize, usize) {
        self.space.lock().used_pages(range)
    }

    /// How many pages of memory it takes now.
    pub fn resident_pages(&self) -> usize {
        self.space.lock().resident_pages()
    }

    /// A copy for a new process. If there is no memory for it, no other program has to end,
    /// because this one can be told.
    pub fn copy(&self) -> Result<Arc<Self>, PagingError> {
        // Its page tables alone can need more than what is enough otherwise.
        let mut patience = Patience {
            needed: self.resident_pages() / 256,
            ..Patience::default()
        };
        loop {
            let copy = self.space.lock().copy();
            match copy {
                Ok(space) => {
                    let copy = Self::new(space);
                    copy.domain.store(self.domain(), Ordering::Relaxed);
                    return Ok(copy);
                }
                Err(PagingError::OutOfFrames) if patience.try_again() => {}
                Err(err) => return Err(err),
            }
        }
    }

    /// Changes the regions. Files that are no longer mapped are closed afterwards.
    pub fn change<T>(&self, f: impl FnOnce(&mut AddressSpace) -> T) -> T {
        let mut space = self.space.lock();
        let result = f(&mut space);
        let removed = space.take_removed();
        drop(space);
        drop(removed);
        result
    }

    /// Makes memory usable in one way, if the program may use it so. This can read files,
    /// so the caller must not hold any lock.
    pub fn prepare(&self, addr: usize, len: usize, access: UserAccess) -> Result<(), Unusable> {
        let end = addr.checked_add(len).ok_or(Unusable::Forbidden)?;
        let mut start = addr;
        // Keeps the page that was read last from going again before it is used.
        let mut _loaded: Option<Page> = None;
        let mut patience = Patience::default();
        loop {
            let (result, sandbox, len) = {
                let mut space = self.space.lock();
                // In a sandbox, only so much that it cannot get far above its limit.
                let most = if space.sandbox == 0 {
                    usize::MAX
                } else {
                    MOST_AT_ONCE
                };
                let len = most.min(end - start);
                (space.prepare(start, len, access), space.sandbox, len)
            };
            if let Some(over) = sandbox::over_limit(sandbox)
                && !end_largest_in(over)
            {
                return Err(Unusable::OutOfMemory);
            }
            let result = match result {
                Ok(None) if start + len == end => return Ok(()),
                Ok(None) => {
                    start += len;
                    patience = Patience::default();
                    continue;
                }
                Ok(Some(needed)) => {
                    if needed.addr > start {
                        start = needed.addr;
                        patience = Patience::default();
                    }
                    needed.file.load(needed.index).map_err(Unusable::from)
                }
                Err(err) => Err(err.into()),
            };
            match result {
                Ok(Some(page)) => _loaded = Some(page),
                Ok(None) => return Err(Unusable::NoContents),
                Err(Unusable::OutOfMemory) if patience.try_again() || patience.use_force() => {}
                Err(err) => return Err(err),
            }
        }
    }

    /// Writes to this memory, also when the program of the current thread has another.
    pub fn write(&self, addr: usize, bytes: &[u8]) -> Result<(), Unusable> {
        self.prepare(addr, bytes.len(), UserAccess::Write)?;
        Ok(self.space.lock().write(addr, bytes)?)
    }

    /// Reads from this memory, also when the program of the current thread has another.
    pub fn read(&self, addr: usize, output: &mut [u8]) -> Result<(), Unusable> {
        self.repeat(|| {
            self.prepare(addr, output.len(), UserAccess::Read)?;
            Ok(self.space.lock().read(addr, output)?)
        })
    }

    /// Writes also where the program itself may only read, which a debugger needs for its
    /// breakpoints. The program gets its own copy of what it has from a file.
    pub fn write_forced(&self, addr: usize, bytes: &[u8]) -> Result<(), Unusable> {
        let mut done = 0;
        while done < bytes.len() {
            let start = addr.checked_add(done).ok_or(Unusable::Forbidden)?;
            let len = (frame_allocator::FRAME_SIZE - start % frame_allocator::FRAME_SIZE)
                .min(bytes.len() - done);
            let part = &bytes[done..done + len];
            self.repeat(|| {
                self.prepare(start, len, UserAccess::Read)?;
                Ok(self.space.lock().write_forced(start, part)?)
            })?;
            done += len;
        }
        Ok(())
    }

    /// How much of a range can be copied at once: all of it, or up to the end of a page if
    /// something behind that is missing.
    pub fn whole_part(&self, addr: usize, len: usize) -> usize {
        let has_all = addr
            .checked_add(len)
            .is_some_and(|_| self.space.lock().has_all(addr, len));
        match has_all {
            true => len,
            false => len.min(frame_allocator::FRAME_SIZE - addr % frame_allocator::FRAME_SIZE),
        }
    }

    /// Tries again when a page has gone between its preparation and its use.
    fn repeat(&self, mut f: impl FnMut() -> Result<(), Unusable>) -> Result<(), Unusable> {
        const TRIES: usize = 8;
        for _ in 1..TRIES {
            if f().is_ok() {
                return Ok(());
            }
        }
        f()
    }

    /// What tells the futex at an address apart from all others. Programs that share the
    /// memory get the same.
    pub fn futex(&self, addr: usize) -> Event {
        let position = self.space.lock().shared_position(addr);
        let (root, addr) = position.unwrap_or((self.root, addr));
        Event::Futex { root, addr }
    }

    /// See `AddressSpace::restrict_file`. The file system calls this with its lock held.
    pub fn restrict_file(&self, file: FileKey, pages: &Range<u64>, is_gone: bool) {
        self.space.lock().restrict_file(file, pages, is_gone);
    }

    /// One more process runs in this memory, and calls `leave` later.
    pub fn lend(&self) {
        self.processes.fetch_add(1, Ordering::Relaxed);
    }

    /// A process has ended or runs another program. The last one removes everything, so
    /// that this does not happen wherever the last reference is dropped.
    pub fn leave(&self) {
        if self.processes.fetch_sub(1, Ordering::AcqRel) > 1 {
            return;
        }
        let regions = self.space.lock().remove_all();
        for file in regions.iter().filter_map(|region| region.shared_file()) {
            save(&file);
        }
    }

    /// Changes a range with `f`, after which no file is mapped there that was before.
    fn replace_range(
        &self,
        addr: usize,
        len: usize,
        f: impl FnOnce(&mut AddressSpace) -> Result<(), PagingError>,
    ) -> Result<(), MmapError> {
        let files = self.change(|space| {
            let files = space.shared_files(addr, len)?;
            f(space).map(|()| files)
        })?;
        files.iter().for_each(save);
        Ok(())
    }
}

/// How much memory a program in a sandbox gets before somebody looks at its limit.
const MOST_AT_ONCE: usize = 1024 * 1024;
/// How often a thread tries to get memory before it does something about it.
const MAX_TRIES: usize = 16;
/// How often it waits when nothing could be freed. Others can be about to free some.
const MAX_WAITS: usize = 4;
/// How often other programs may end for one page. Their memory can go to others as well.
const MAX_FORCED: usize = 8;
const WAIT_NANOS: u64 = 10_000_000;
/// With fewer free pages after making room, programs would only take from each other all
/// the time what they need next.
const ENOUGH: usize = 128;

/// Tries to get memory for a thread again and again when it is short.
#[derive(Default)]
struct Patience {
    /// How many pages it wants at once, besides the usual ones.
    needed: usize,
    tries: usize,
    waits: usize,
    forced: usize,
}

impl Patience {
    /// Makes room. Returns false when it is time to give up. Needs no lock to be held.
    fn try_again(&mut self) -> bool {
        self.tries += 1;
        if self.tries > MAX_TRIES {
            return false;
        }
        if make_room(self.needed) {
            return true;
        }
        self.waits += 1;
        if self.waits <= MAX_WAITS {
            sched::pause(WAIT_NANOS);
        }
        self.waits <= MAX_WAITS
    }

    /// Ends other programs for this one, which cannot go on without memory and cannot be
    /// told. Returns false if it has to end itself.
    fn use_force(&mut self) -> bool {
        let forced = self.forced + 1;
        *self = Self {
            forced,
            ..Self::default()
        };
        forced <= MAX_FORCED && end_largest()
    }
}

/// Frees memory when nothing is left that can simply go: programs lose the pages of files,
/// and what they changed is written. Returns whether there is memory now, for `needed` pages and
/// some more.
pub fn make_room(needed: usize) -> bool {
    static LOCK: Mutex<()> = Mutex::new(Rank::Shortage, ());

    let release = || {
        for memory in super::memories() {
            memory.space.lock().release_files();
        }
        page_cache::reclaim(2 * (ENOUGH + needed))
    };
    // Whoever had the lock before has often freed enough for all.
    let _guard = LOCK.lock();
    if has_enough(needed) {
        return true;
    }
    // With only a few pages, the programs would lose at once what they need next.
    let has_changes = || page_cache::stats().dirty > 0 || fs::waiting_pages() > 0;
    if release() < 2 * (ENOUGH + needed) && has_changes() && fs::write_changes().is_ok() {
        release();
    }
    has_enough(needed)
}

fn has_enough(needed: usize) -> bool {
    frame_allocator::stats().free_frames >= ENOUGH + needed
}

/// Ends the program that has the most memory, and waits until that is free. It is most
/// likely the one that takes more and more, while the one that asks now can be any. Returns
/// false if the current program is the one that ends.
fn end_largest() -> bool {
    /// If it has not gone after this time, something holds it up, and the next one ends.
    const PATIENCE_NANOS: u64 = 5_000_000_000;
    static ENDING: Mutex<Option<(Weak<Memory>, u64)>> = Mutex::new(Rank::Shortage, None);

    loop {
        if super::must_end() {
            return false;
        }
        let mut ending = ENDING.lock();
        let now = crate::time::uptime_nanos();
        let is_going = ending.as_ref().is_some_and(|(memory, limit)| {
            let memory = memory.upgrade();
            now < *limit && memory.is_some_and(|memory| memory.resident_pages() > 0)
        });
        // Only now, because looking at its memory waits until that is free.
        if has_enough(0) {
            return true;
        }
        if !is_going {
            let candidates = super::endable_memories()
                .into_iter()
                .map(|memory| (memory.resident_pages(), memory));
            let Some((pages, memory)) = candidates.max_by_key(|(pages, _)| *pages) else {
                return false;
            };
            super::end_for_memory(&memory, pages, "Out of memory");
            *ending = Some((Arc::downgrade(&memory), now.saturating_add(PATIENCE_NANOS)));
        }
        drop(ending);
        sched::pause(WAIT_NANOS);
    }
}

/// Ends the largest program in a sandbox that has more memory than it may have, and waits
/// until there is less. Returns false if the current program is the one that ends.
fn end_largest_in(sandbox: SandboxId) -> bool {
    /// The same as in `end_largest`.
    const PATIENCE_NANOS: u64 = 5_000_000_000;
    static CHOOSING: Mutex<()> = Mutex::new(Rank::Shortage, ());

    let start = crate::time::uptime_nanos();
    loop {
        if super::must_end() {
            return false;
        }
        let guard = CHOOSING.lock();
        if sandbox::over_limit(sandbox.place()).is_none() {
            return true;
        }
        let (ending, others) = super::memories_in(sandbox);
        let is_going = ending.iter().any(|memory| memory.resident_pages() > 0);
        let waited = crate::time::uptime_nanos().saturating_sub(start);
        if !is_going || waited > PATIENCE_NANOS {
            let others = others
                .into_iter()
                .map(|memory| (memory.resident_pages(), memory));
            let Some((pages, memory)) = others.max_by_key(|(pages, _)| *pages) else {
                // What is left are files in memory, or pages of those who are gone.
                return true;
            };
            super::end_for_memory(&memory, pages, "Too much memory in a sandbox");
        }
        drop(guard);
        sched::pause(WAIT_NANOS);
    }
}

/// Writes the changes of a part of a file that is no longer mapped. Nobody waits for the
/// result. After an error, the pages stay in memory for the next `fsync`.
fn save((file, pages): &FilePart) {
    if let Err(err) = file.write_back(pages.clone()) {
        crate::println!("Cannot save changes of a mapped file: {}.", err);
    }
}

impl From<PagingError> for MmapError {
    fn from(err: PagingError) -> Self {
        match Unusable::from(err) {
            Unusable::OutOfMemory => Self::OutOfMemory,
            Unusable::Forbidden | Unusable::NoContents => Self::Invalid,
        }
    }
}

pub(super) fn current() -> Result<Arc<Memory>, MmapError> {
    sched::current()
        .and_then(|thread| thread.memory())
        .ok_or(MmapError::Invalid)
}

/// Pages of the current program that a device uses at the same time. They are the same pages until
/// the program forks or removes them.
pub fn share_pages(
    range: Range<usize>,
    is_writable: bool,
) -> Result<Vec<Page>, uaccess::UserError> {
    let access = match is_writable {
        true => UserAccess::Write,
        false => UserAccess::Read,
    };
    uaccess::check(range.start, range.len(), access)?;
    let memory = current().map_err(|_| uaccess::UserError::Fault)?;
    let space = memory.space.lock();
    space
        .share_pages(range)
        .map_err(|_| uaccess::UserError::Fault)
}

/// Provides the page at which the current program, or the kernel for it, faulted.
pub fn handle_page_fault(fault_addr: usize, error_code: u64) -> Result<(), Unusable> {
    let access = if error_code & 0x2 != 0 {
        UserAccess::Write
    } else if error_code & 0x10 != 0 {
        UserAccess::Execute
    } else {
        UserAccess::Read
    };
    let memory = current().map_err(|_| Unusable::Forbidden)?;
    memory.prepare(fault_addr, 1, access)
}

/// Whether there is something at an address, which can forbid what the program has tried.
pub fn is_mapped(addr: usize) -> bool {
    current().is_ok_and(|memory| memory.space.lock().is_mapped(addr))
}

pub fn current_heap_break() -> usize {
    current().map_or(0, |memory| memory.space.lock().heap_break)
}

pub fn brk(new_break: usize) -> Result<usize, MmapError> {
    Ok(current()?.change(|space| {
        space.set_heap_break(new_break)?;
        Ok::<_, PagingError>(space.heap_break)
    })?)
}

/// Where a program wants a mapping.
#[derive(Clone, Copy)]
pub enum Place {
    /// There if it is free, and anywhere else if not.
    Near(usize),
    /// Exactly there, in place of what is there now.
    Exactly(usize),
    /// Exactly there, or nowhere if something is there.
    New(usize),
}

/// What new memory has in it.
pub enum MapSource {
    Zeros,
    /// A file from a position on.
    File(Arc<MappedFile>, usize),
    /// Memory that others have too, from a position on.
    Memory(Arc<SharedMemory>, usize),
}

/// Adds memory. Changes are visible to others if it is shared.
pub fn mmap(
    place: Place,
    len: usize,
    protection: UserProtection,
    is_shared: bool,
    source: MapSource,
) -> Result<usize, MmapError> {
    let memory = current()?;
    let backing = match &source {
        // `source` is dropped last, so that an error does not close a file under the lock.
        MapSource::File(file, offset) => Backing::File {
            file: Arc::clone(file),
            offset: *offset,
            is_shared,
        },
        MapSource::Memory(memory, offset) => Backing::Shared(Arc::clone(memory), *offset),
        MapSource::Zeros if is_shared => Backing::Shared(SharedMemory::new(len)?, 0),
        MapSource::Zeros => Backing::Private,
    };
    match place {
        Place::Near(hint) => Ok(memory.change(|space| space.map(hint, len, protection, backing))?),
        Place::Exactly(addr) => {
            memory.replace_range(addr, len, |space| {
                space.map_fixed(addr, len, protection, backing)
            })?;
            Ok(addr)
        }
        Place::New(addr) => {
            let result = memory
                .change(|space| space.map_new(addr..addr.saturating_add(len), protection, backing));
            match result {
                Ok(()) => Ok(addr),
                Err(PagingError::AlreadyMapped) => Err(MmapError::InUse),
                Err(err) => Err(err.into()),
            }
        }
    }
}

/// Checks that there is memory in the whole range. With `discards`, the program does not need
/// its contents any more: private memory is zero afterwards, or as the file is.
pub fn madvise(addr: usize, len: usize, discards: bool) -> Result<(), MmapError> {
    let memory = current()?;
    if !memory.space.lock().has_all(addr, len) {
        return Err(MmapError::OutOfMemory);
    }
    if discards {
        memory.replace_range(addr, len, |space| space.discard(addr, len))?;
    }
    Ok(())
}

/// Whether each page of a range is in memory for the program.
pub fn mincore(range: Range<usize>) -> Result<Vec<u8>, MmapError> {
    let present = current()?.space.lock().present(range);
    present.ok_or(MmapError::OutOfMemory)
}

pub fn munmap(addr: usize, len: usize) -> Result<(), MmapError> {
    current()?.replace_range(addr, len, |space| space.unmap(addr, len))
}

/// Changes the length of a mapping, and moves it if `target` says so.
pub fn mremap(addr: usize, len: usize, new_len: usize, target: Target) -> Result<usize, MmapError> {
    let memory = current()?;
    if let Target::Exactly(place) = target {
        munmap(place, new_len)?;
    }
    if new_len < len {
        munmap(addr + new_len, len - new_len)?;
    }
    let mut patience = Patience::default();
    loop {
        let result = memory.change(|space| space.remap(addr, len.min(new_len), new_len, target));
        match result {
            Ok(addr) => return Ok(addr),
            Err(RemapError::NoMapping) => return Err(MmapError::NoMapping),
            Err(RemapError::Paging(PagingError::OutOfFrames))
                if !has_enough(0) && patience.try_again() => {}
            Err(RemapError::Paging(err)) => return Err(err.into()),
        }
    }
}

/// Writes changes in a range to the files.
pub fn msync(addr: usize, len: usize) -> Result<(), MmapError> {
    let (files, is_covered) = {
        let memory = current()?;
        let space = memory.space.lock();
        (space.shared_files(addr, len), space.has_all(addr, len))
    };
    for (file, pages) in files? {
        file.write_back(pages).map_err(MmapError::Vfs)?;
    }
    // As on Linux, a hole is an error, but the rest is written.
    is_covered.then_some(()).ok_or(MmapError::OutOfMemory)
}

/// Whether the current program can have memory that is writable and executable.
pub fn may_write_code() -> bool {
    current().is_ok_and(|memory| memory.space.lock().allows_new_code)
}

pub fn mprotect(addr: usize, len: usize, protection: UserProtection) -> Result<(), MmapError> {
    let memory = current()?;
    if protection.allows_write() {
        // Asking a file for its rights takes the lock of the file system.
        let files = memory.space.lock().shared_files(addr, len);
        let files = files.map_err(|_| MmapError::OutOfMemory)?;
        if files.iter().any(|(file, _)| !file.can_write()) {
            return Err(MmapError::Vfs(VfsError::PermissionDenied));
        }
    }
    // As on Linux, a hole in the range counts as missing memory.
    memory
        .change(|space| space.protect(addr, len, protection))
        .map_err(|_| MmapError::OutOfMemory)
}
