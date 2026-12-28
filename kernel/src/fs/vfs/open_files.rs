//! All open files. Whoever has the file system alone may change them, and all others may only look
//! at them, except for the position.

use alloc::{sync::Arc, vec::Vec};
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicU32, AtomicUsize, Ordering},
};

use super::{FdRights, Object, OpenFile, Stream, Vfs};
use crate::sync::spinlock::SpinLock;

/// An open file, which the lock of the file system protects.
pub(super) struct OpenCell {
    /// Its place in the list.
    place: AtomicUsize,
    number: usize,
    /// What never changes, so nobody needs the lock for it.
    facts: Facts,
    /// Flags as in the `open` system call, for `fcntl`.
    flags: AtomicU32,
    file: UnsafeCell<OpenFile>,
}

pub(super) struct Facts {
    /// The kind stays the same, but the file itself can be another one after a copy to a layer.
    object: Object,
    pub(super) rights: FdRights,
    /// If the other end of a named pipe was not open, how often it had been until then.
    pub(super) waits_since: Option<u64>,
    stream: Option<Stream>,
}

impl Facts {
    /// What is open. If it is a file, only its kind is certain.
    pub(super) fn object(&self) -> Object {
        self.object
    }

    /// The pipe or pseudoterminal, which has a lock of its own.
    pub(super) fn stream(&self) -> Option<&Stream> {
        self.stream.as_ref()
    }
}

// SAFETY: there is only one `Vfs`, and using the file needs a reference to it. So nobody can change
// the file while others have it.
unsafe impl Send for OpenCell {}
// SAFETY: as above.
unsafe impl Sync for OpenCell {}

impl OpenCell {
    pub(super) fn get<'a>(&'a self, _: &'a Vfs) -> &'a OpenFile {
        // SAFETY: nobody has the file system alone.
        unsafe { &*self.file.get() }
    }

    pub(super) fn get_mut<'a>(&'a self, _: &'a mut Vfs) -> &'a mut OpenFile {
        // SAFETY: the caller has the file system alone, as long as it uses this.
        unsafe { &mut *self.file.get() }
    }

    pub(super) fn facts(&self) -> &Facts {
        &self.facts
    }

    pub(super) fn flags(&self) -> u32 {
        self.flags.load(Ordering::Relaxed)
    }

    pub(super) fn set_flags(&self, flags: u32) {
        self.flags.store(flags, Ordering::Relaxed);
    }

    /// Tells it apart from all others, also from earlier ones.
    pub(super) fn number(&self) -> usize {
        self.number
    }
}

pub(super) struct OpenFiles(SpinLock<List>);

struct List {
    files: Vec<Arc<OpenCell>>,
    next: usize,
}

impl OpenFiles {
    pub(super) const fn new() -> Self {
        Self(SpinLock::new(List {
            files: Vec::new(),
            next: 0,
        }))
    }

    pub(super) fn add(&self, mut file: OpenFile) -> Arc<OpenCell> {
        let facts = Facts {
            object: file.object,
            rights: FdRights {
                read: file.read,
                write: file.write,
            },
            waits_since: file.fifo.and_then(|fifo| fifo.waits_since),
            stream: file.stream.take(),
        };
        let mut list = self.0.lock();
        list.next += 1;
        let cell = Arc::new(OpenCell {
            place: AtomicUsize::new(list.files.len()),
            number: list.next,
            facts,
            flags: AtomicU32::new(file.flags),
            file: UnsafeCell::new(file),
        });
        list.files.push(Arc::clone(&cell));
        cell
    }

    /// The caller has another reference, so this frees nothing.
    pub(super) fn remove(&self, cell: &OpenCell) {
        let mut list = self.0.lock();
        let place = cell.place.load(Ordering::Relaxed);
        list.files.swap_remove(place);
        if let Some(moved) = list.files.get(place) {
            moved.place.store(place, Ordering::Relaxed);
        }
    }

    pub(super) fn any(&self, is_wanted: impl FnMut(&Arc<OpenCell>) -> bool) -> bool {
        self.0.lock().files.iter().any(is_wanted)
    }

    /// Those that are open now.
    pub(super) fn all(&self) -> Vec<Arc<OpenCell>> {
        self.0.lock().files.clone()
    }
}
