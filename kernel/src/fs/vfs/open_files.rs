//! All open files. Whoever has the file system alone may change them, and all others may only look
//! at them, except for the position.

use alloc::{sync::Arc, vec::Vec};
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::{FdRights, Object, OpenFile, Vfs};
use crate::sync::spinlock::SpinLock;

/// An open file, which the lock of the file system protects.
pub(super) struct OpenCell {
    /// Its place in the list.
    place: AtomicUsize,
    number: usize,
    /// What never changes, so nobody needs the lock for it.
    facts: Facts,
    file: UnsafeCell<OpenFile>,
}

pub(super) struct Facts {
    /// The kind stays the same, but the file itself can be another one after a copy to a layer.
    object: Object,
    pub(super) rights: FdRights,
    /// Whether it was opened before the other end of a named pipe was.
    pub(super) came_first: bool,
}

impl Facts {
    /// What is open. If it is a file, only its kind is certain.
    pub(super) fn object(&self) -> Object {
        self.object
    }
}

// SAFETY: there is only one `Vfs`, and using the file needs a reference to it. So nobody can change
// the file while others have it.
unsafe impl Send for OpenCell {}
unsafe impl Sync for OpenCell {}

impl OpenCell {
    pub(super) fn get<'a>(&'a self, _: &'a Vfs) -> &'a OpenFile {
        // SAFETY: nobody has the file system alone.
        unsafe { &*self.file.get() }
    }

    #[expect(clippy::mut_from_ref, reason = "the other reference is the only one")]
    pub(super) fn get_mut<'a>(&'a self, _: &'a mut Vfs) -> &'a mut OpenFile {
        // SAFETY: the caller has the file system alone, as long as it uses this.
        unsafe { &mut *self.file.get() }
    }

    pub(super) fn facts(&self) -> &Facts {
        &self.facts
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

    pub(super) fn add(&self, file: OpenFile) -> Arc<OpenCell> {
        let facts = Facts {
            object: file.object,
            rights: FdRights {
                read: file.read,
                write: file.write,
            },
            came_first: file.fifo.is_some_and(|fifo| fifo.waits_since.is_some()),
        };
        let mut list = self.0.lock();
        list.next += 1;
        let cell = Arc::new(OpenCell {
            place: AtomicUsize::new(list.files.len()),
            number: list.next,
            facts,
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
