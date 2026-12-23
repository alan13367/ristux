//! Memory of a program: its address space, and the files that are mapped into it.

use alloc::{sync::Arc, vec::Vec};
use core::mem::ManuallyDrop;

use super::MmapError;
use crate::{
    fs::{File, VfsError},
    memory::{
        address_space::{AddressSpace, Backing, SharedMemory, UserAccess, UserProtection},
        paging::PagingError,
    },
    sched::{self, Event},
    sync::mutex::{Mutex, Rank},
};

/// Part of a file in memory. Changes are written back by `msync`, and when the
/// mapping ends.
#[derive(Clone)]
struct SharedMapping {
    addr: usize,
    len: usize,
    file_offset: usize,
    file: File,
    writable: bool,
}

impl SharedMapping {
    fn overlaps(&self, start: usize, end: usize) -> bool {
        start.max(self.addr) < end.min(self.addr + self.len)
    }
}

/// All threads of a program share it. The lock of `shared` is taken first.
pub struct Memory {
    root: usize,
    space: Mutex<ManuallyDrop<AddressSpace>>,
    shared: Mutex<Vec<SharedMapping>>,
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: nobody else has a reference, and it is not used again.
        unsafe { ManuallyDrop::take(self.space.get_mut()) }.destroy();
    }
}

impl Memory {
    pub fn new(space: AddressSpace) -> Arc<Self> {
        Self::with_shared(space, Vec::new())
    }

    fn with_shared(space: AddressSpace, shared: Vec<SharedMapping>) -> Arc<Self> {
        Arc::new(Self {
            root: space.p4_phys(),
            space: Mutex::new(Rank::AddressSpace, ManuallyDrop::new(space)),
            shared: Mutex::new(Rank::Mappings, shared),
        })
    }

    /// Physical address of the page tables. It also tells programs apart.
    pub fn root(&self) -> usize {
        self.root
    }

    /// A copy for a new process.
    pub fn copy(&self) -> Result<Arc<Self>, PagingError> {
        let shared = self.shared.lock().clone();
        let space = self.space.lock().copy()?;
        Ok(Self::with_shared(space, shared))
    }

    /// Makes memory usable in one way, if the program may use it so.
    pub fn prepare(&self, addr: usize, len: usize, access: UserAccess) -> Result<(), PagingError> {
        self.space.lock().prepare(addr, len, access)
    }

    /// What tells the futex at an address apart from all others. Programs that share the
    /// memory get the same.
    pub fn futex(&self, addr: usize) -> Event {
        match self.space.lock().shared_address(addr) {
            Some(addr) => Event::Futex { root: 0, addr },
            None => Event::Futex {
                root: self.root,
                addr,
            },
        }
    }

    /// Writes the changes in a range back to the files.
    pub fn flush(&self, addr: usize, len: usize) -> Result<(), VfsError> {
        let end = addr.saturating_add(len);
        // Writing takes the lock of the file system, and can take long.
        let mut mappings = self.shared.lock().clone();
        mappings.retain(|mapping| mapping.writable && mapping.overlaps(addr, end));
        for mapping in &mappings {
            self.flush_mapping(mapping, addr, end)?;
        }
        Ok(())
    }

    fn flush_mapping(
        &self,
        mapping: &SharedMapping,
        addr: usize,
        end: usize,
    ) -> Result<(), VfsError> {
        const CHUNK: usize = 64 * 1024;
        // The last page can go on after the end of the file. That part stays in memory.
        let size = usize::try_from(mapping.file.stat()?.info.size).unwrap_or(usize::MAX);
        let used = size.saturating_sub(mapping.file_offset).min(mapping.len);
        let end = end.min(mapping.addr + used);
        let mut position = addr.max(mapping.addr);
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(CHUNK)
            .map_err(|_| VfsError::OutOfMemory)?;
        while position < end {
            buffer.resize((end - position).min(CHUNK), 0);
            let read = self.space.lock().read(position, &mut buffer);
            read.map_err(|_| VfsError::Invalid)?;
            let mut rest = &buffer[..];
            while !rest.is_empty() {
                let offset = mapping.file_offset + (position - mapping.addr);
                let count = mapping.file.write_at(offset as u64, rest)?;
                if count == 0 {
                    return Err(VfsError::Io);
                }
                rest = &rest[count..];
                position += count;
            }
        }
        Ok(())
    }

    /// Writes all changes back when the program ends. Nobody can hear about errors.
    pub fn flush_all(&self) {
        let mappings = core::mem::take(&mut *self.shared.lock());
        for mapping in mappings.iter().filter(|mapping| mapping.writable) {
            let _ = self.flush_mapping(mapping, mapping.addr, mapping.addr + mapping.len);
        }
    }

    /// Changes a range with `f`, after which no file is mapped there.
    fn replace_range(
        &self,
        addr: usize,
        len: usize,
        f: impl FnOnce(&mut AddressSpace) -> Result<(), PagingError>,
    ) -> Result<(), MmapError> {
        let end = addr.checked_add(len).ok_or(MmapError::Invalid)?;
        self.flush(addr, len).map_err(MmapError::Vfs)?;
        let old = {
            let mut shared = self.shared.lock();
            let kept = mappings_outside(&shared, addr, end)?;
            f(&mut self.space.lock())?;
            core::mem::replace(&mut *shared, kept)
        };
        // Closing the files takes the lock of the file system.
        drop(old);
        Ok(())
    }
}

/// The mappings that stay when a range is removed. A mapping that surrounds the range
/// becomes two.
fn mappings_outside(
    mappings: &[SharedMapping],
    addr: usize,
    end: usize,
) -> Result<Vec<SharedMapping>, MmapError> {
    let mut kept = Vec::new();
    kept.try_reserve_exact(mappings.len() + 1)
        .map_err(|_| MmapError::OutOfMemory)?;
    for mapping in mappings {
        let mapping_end = mapping.addr + mapping.len;
        for (start, end) in [
            (mapping.addr, mapping_end.min(addr)),
            (mapping.addr.max(end), mapping_end),
        ] {
            if start < end {
                kept.push(SharedMapping {
                    addr: start,
                    len: end - start,
                    file_offset: mapping.file_offset + (start - mapping.addr),
                    file: mapping.file.clone(),
                    writable: mapping.writable,
                });
            }
        }
    }
    Ok(kept)
}

impl From<PagingError> for MmapError {
    fn from(err: PagingError) -> Self {
        match err {
            PagingError::OutOfFrames
            | PagingError::RefcountOverflow
            | PagingError::RefcountUnavailable => Self::OutOfMemory,
            _ => Self::Invalid,
        }
    }
}

fn current() -> Result<Arc<Memory>, MmapError> {
    sched::current()
        .and_then(|thread| thread.memory())
        .ok_or(MmapError::Invalid)
}

/// Provides the page at which the current program, or the kernel for it, faulted.
/// Returns false if the program may not use it in this way.
pub fn handle_page_fault(fault_addr: usize, error_code: u64) -> bool {
    let access = if error_code & 0x2 != 0 {
        UserAccess::Write
    } else if error_code & 0x10 != 0 {
        UserAccess::Execute
    } else {
        UserAccess::Read
    };
    current().is_ok_and(|memory| memory.prepare(fault_addr, 1, access).is_ok())
}

pub fn current_heap_break() -> usize {
    current().map_or(0, |memory| memory.space.lock().heap_break)
}

pub fn brk(new_break: usize) -> Result<usize, MmapError> {
    let memory = current()?;
    let mut space = memory.space.lock();
    space.set_heap_break(new_break)?;
    Ok(space.heap_break)
}

/// Where a program wants a mapping.
#[derive(Clone, Copy)]
pub enum Place {
    /// There if it is free, and anywhere else if not.
    Near(usize),
    /// Exactly there, in place of what is there now.
    Exactly(usize),
}

/// Adds memory full of zeros. If it is shared, the children of the program have the same.
pub fn mmap(
    place: Place,
    len: usize,
    protection: UserProtection,
    is_shared: bool,
) -> Result<usize, MmapError> {
    let memory = current()?;
    let backing = if is_shared {
        Backing::Shared(SharedMemory::new(len)?, 0)
    } else {
        Backing::Private
    };
    match place {
        Place::Near(hint) => Ok(memory.space.lock().map(hint, len, protection, backing)?),
        Place::Exactly(addr) => {
            memory.replace_range(addr, len, |space| {
                space.map_fixed(addr, len, protection, backing)
            })?;
            Ok(addr)
        }
    }
}

pub fn munmap(addr: usize, len: usize) -> Result<(), MmapError> {
    current()?.replace_range(addr, len, |space| space.unmap(addr, len))
}

pub fn map_shared(
    addr: usize,
    len: usize,
    file: File,
    file_offset: usize,
    writable: bool,
) -> Result<(), MmapError> {
    let end = file_offset.checked_add(len).ok_or(MmapError::Invalid)?;
    if len == 0 || end > isize::MAX as usize {
        return Err(MmapError::Invalid);
    }
    let memory = current()?;
    let mapping = SharedMapping {
        addr,
        len,
        file_offset,
        file,
        writable,
    };
    let mut shared = memory.shared.lock();
    let has_room = shared.try_reserve(1).is_ok();
    if has_room {
        shared.push(mapping);
        return Ok(());
    }
    drop(shared);
    Err(MmapError::OutOfMemory)
}

pub fn msync(addr: usize, len: usize) -> Result<(), MmapError> {
    current()?.flush(addr, len).map_err(MmapError::Vfs)
}

pub fn mprotect(addr: usize, len: usize, protection: UserProtection) -> Result<(), MmapError> {
    let memory = current()?;
    let end = addr.checked_add(len).ok_or(MmapError::Invalid)?;
    let becomes_writable =
        |mapping: &SharedMapping| !mapping.writable && mapping.overlaps(addr, end);
    if protection.allows_write() {
        // Asking a file for its rights takes the lock of the file system.
        let mut mappings = memory.shared.lock().clone();
        mappings.retain(becomes_writable);
        if mappings.iter().any(|mapping| !mapping.file.rights().write) {
            return Err(MmapError::Vfs(VfsError::PermissionDenied));
        }
    }
    let mut shared = memory.shared.lock();
    let result = memory.space.lock().protect(addr, len, protection);
    // As on Linux, a hole in the range counts as missing memory.
    result.map_err(|_| MmapError::OutOfMemory)?;
    if protection.allows_write() {
        for mapping in shared
            .iter_mut()
            .filter(|mapping| becomes_writable(mapping))
        {
            mapping.writable = true;
        }
    }
    Ok(())
}
