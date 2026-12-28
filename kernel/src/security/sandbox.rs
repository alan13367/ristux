//! What the kernel has to know about sandboxes wherever it is: which contains which, and
//! how much each may use and has used. Everything here works with atomics alone, so that
//! it can be asked while any lock is held.
//!
//! `process::Sandbox` is the object behind it, and `fs` has the rules for files.

use core::sync::atomic::{
    AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed,
};

/// How many can exist at the same time.
const MOST: usize = 1024;
const PLACE_BITS: u32 = MOST.trailing_zeros();
/// How many can be inside of each other.
pub const DEEPEST: usize = 8;

pub const UNLIMITED: u64 = u64::MAX;
const FRAME: u64 = crate::memory::frame_allocator::FRAME_SIZE as u64;

/// Tells a sandbox apart from all others. No number is given twice, so that an old one
/// allows nothing.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SandboxId(u32);

/// The place of a sandbox in the table, for pages of memory. 0 stands for none.
pub type Place = u16;

struct Slot {
    /// 0 if the place is free.
    id: AtomicU32,
    /// The place of the sandbox around it.
    outer: AtomicU16,
    /// Only the programs inside can be reached.
    is_offline: AtomicBool,
    /// It counts and limits, but forbids nothing.
    is_group: AtomicBool,
    /// Pages that belong to programs, and stay until they are freed.
    pages: AtomicUsize,
    /// Bytes of files that are kept in memory.
    files: AtomicU64,
    most_memory: AtomicU64,
    memory_limit: AtomicU64,
    /// Bytes by which the programs have made other volumes fuller.
    disk: AtomicU64,
    disk_limit: AtomicU64,
}

impl Slot {
    const fn new() -> Self {
        Self {
            id: AtomicU32::new(0),
            outer: AtomicU16::new(0),
            is_offline: AtomicBool::new(false),
            is_group: AtomicBool::new(false),
            pages: AtomicUsize::new(0),
            files: AtomicU64::new(0),
            most_memory: AtomicU64::new(0),
            memory_limit: AtomicU64::new(UNLIMITED),
            disk: AtomicU64::new(0),
            disk_limit: AtomicU64::new(UNLIMITED),
        }
    }

    fn memory(&self) -> u64 {
        self.pages.load(Relaxed) as u64 * FRAME + self.files.load(Relaxed)
    }
}

/// The first one is never used.
static SLOTS: [Slot; MOST] = [const { Slot::new() }; MOST];
static NEXT: AtomicU32 = AtomicU32::new(1);

/// The sandboxes from one at a place to the outermost.
fn chain(place: Place) -> impl Iterator<Item = &'static Slot> {
    let slot = |place: Place| (place != 0).then(|| &SLOTS[usize::from(place)]);
    core::iter::successors(slot(place), move |inner| slot(inner.outer.load(Relaxed)))
}

/// The same without groups, which are always around sandboxes. Files do not count for groups,
/// because others can remove them.
fn fences(place: Place) -> impl Iterator<Item = &'static Slot> {
    chain(place).take_while(|slot| !slot.is_group.load(Relaxed))
}

fn add(value: &AtomicU64, change: i64) {
    let _ = value.try_update(Relaxed, Relaxed, |old| {
        Some(old.saturating_add_signed(change))
    });
}

/// How much more fits below a limit.
fn room(slots: impl Iterator<Item = (u64, u64)>) -> u64 {
    slots
        .map(|(used, limit)| limit.saturating_sub(used))
        .min()
        .unwrap_or(UNLIMITED)
}

impl SandboxId {
    /// Takes a place in the table. `None` if there is none.
    pub fn new(outer: Option<Self>, is_group: bool) -> Option<Self> {
        for (place, slot) in SLOTS.iter().enumerate().skip(1) {
            // A page can still wait for the last one that uses it.
            if slot.id.load(Relaxed) != 0 || slot.pages.load(Relaxed) != 0 {
                continue;
            }
            let count = NEXT.fetch_add(1, Relaxed) << PLACE_BITS;
            // All numbers have been given once. Nobody starts so many.
            if count == 0 {
                return None;
            }
            let id = count | place as u32;
            if slot.id.compare_exchange(0, id, Relaxed, Relaxed).is_err() {
                continue;
            }
            slot.outer.store(outer.map_or(0, Self::place), Relaxed);
            slot.is_offline.store(false, Relaxed);
            slot.is_group.store(is_group, Relaxed);
            slot.files.store(0, Relaxed);
            slot.most_memory.store(0, Relaxed);
            slot.memory_limit.store(UNLIMITED, Relaxed);
            slot.disk.store(0, Relaxed);
            slot.disk_limit.store(UNLIMITED, Relaxed);
            return Some(Self(id));
        }
        None
    }

    /// Gives the place back. All sandboxes inside must be gone.
    pub fn free(self) {
        if let Some(slot) = self.slot() {
            slot.id.store(0, Relaxed);
        }
    }

    pub fn place(self) -> Place {
        (self.0 % MOST as u32) as Place
    }

    /// Nothing if it is gone.
    fn slot(self) -> Option<&'static Slot> {
        let slot = &SLOTS[usize::from(self.place())];
        (slot.id.load(Relaxed) == self.0).then_some(slot)
    }

    /// Whether this is `other`, or somewhere inside it.
    pub fn is_within(self, other: Self) -> bool {
        self.slot().is_some() && chain(self.place()).any(|slot| slot.id.load(Relaxed) == other.0)
    }

    pub fn set_offline(self) {
        if let Some(slot) = self.slot() {
            slot.is_offline.store(true, Relaxed);
        }
    }

    /// The innermost sandbox without a network around this one, itself included. Its
    /// programs reach only each other. An unknown one has no network either.
    pub fn offline(self) -> Option<Self> {
        if self.slot().is_none() {
            return Some(self);
        }
        chain(self.place())
            .find(|slot| slot.is_offline.load(Relaxed))
            .map(|slot| Self(slot.id.load(Relaxed)))
    }

    pub fn set_memory_limit(self, bytes: u64) {
        if let Some(slot) = self.slot() {
            slot.memory_limit.store(bytes, Relaxed);
        }
    }

    pub fn set_disk_limit(self, bytes: u64) {
        if let Some(slot) = self.slot() {
            slot.disk_limit.store(bytes, Relaxed);
        }
    }

    /// How much its programs may still add to files in memory, and to others.
    pub fn room(self) -> (u64, u64) {
        if self.slot().is_none() {
            return (0, 0);
        }
        let memory = |slot: &Slot| (slot.memory(), slot.memory_limit.load(Relaxed));
        let disk = |slot: &Slot| (slot.disk.load(Relaxed), slot.disk_limit.load(Relaxed));
        (
            room(fences(self.place()).map(memory)),
            room(fences(self.place()).map(disk)),
        )
    }

    /// Files have grown or shrunk by so many bytes: those in memory, and others.
    pub fn add_files(self, memory: i64, disk: i64) {
        if self.slot().is_none() {
            return;
        }
        for slot in fences(self.place()) {
            add(&slot.files, memory);
            add(&slot.disk, disk);
            slot.most_memory.fetch_max(slot.memory(), Relaxed);
        }
    }

    pub fn usage(self) -> Usage {
        self.slot().map_or(Usage::default(), |slot| Usage {
            memory: slot.memory(),
            most_memory: slot.most_memory.load(Relaxed),
            disk: slot.disk.load(Relaxed),
        })
    }
}

/// In bytes.
#[derive(Clone, Copy, Default)]
pub struct Usage {
    pub memory: u64,
    pub most_memory: u64,
    pub disk: u64,
}

/// Whether a socket has only the programs in its sandbox as a network.
pub fn is_offline(own: Option<SandboxId>) -> bool {
    network(own).is_some()
}

/// The sandbox that has a network of its own, with its own ports, if a socket is in one.
pub fn network(own: Option<SandboxId>) -> Option<SandboxId> {
    own.and_then(SandboxId::offline)
}

/// Whether a socket may talk to another one on this computer.
pub fn reaches(from: Option<SandboxId>, to: Option<SandboxId>) -> bool {
    network(from).is_none_or(|network| to.is_some_and(|to| to.is_within(network)))
}

/// A page now belongs to a program in the sandbox at a place.
pub fn add_page(place: Place) {
    for slot in chain(place) {
        slot.pages.fetch_add(1, Relaxed);
        slot.most_memory.fetch_max(slot.memory(), Relaxed);
    }
}

/// A page that was counted is free again.
pub fn remove_page(place: Place) {
    for slot in chain(place) {
        slot.pages.fetch_sub(1, Relaxed);
    }
}

/// The outermost sandbox that has more memory than it may have.
pub fn over_limit(place: Place) -> Option<SandboxId> {
    chain(place)
        .filter(|slot| slot.memory() > slot.memory_limit.load(Relaxed))
        .last()
        .map(|slot| SandboxId(slot.id.load(Relaxed)))
}

pub fn self_test() {
    let group = SandboxId::new(None, true).expect("no place for a group");
    let outer = SandboxId::new(Some(group), false).expect("no place for a sandbox");
    let inner = SandboxId::new(Some(outer), false).expect("no place for a sandbox");
    outer.set_memory_limit(2 * FRAME);
    outer.set_disk_limit(100);
    inner.set_disk_limit(1000);
    assert!(
        inner.is_within(outer) && inner.is_within(inner) && !outer.is_within(inner),
        "sandboxes are not inside of each other"
    );
    inner.add_files(FRAME as i64, 30);
    assert!(inner.room() == (FRAME, 70) && outer.room() == (FRAME, 70));
    add_page(inner.place());
    assert!(over_limit(inner.place()).is_none());
    add_page(inner.place());
    assert!(over_limit(inner.place()) == Some(outer) && inner.usage().memory == 3 * FRAME);
    group.set_memory_limit(FRAME);
    assert!(group.usage().memory == 2 * FRAME && over_limit(inner.place()) == Some(group));
    remove_page(inner.place());
    remove_page(inner.place());
    inner.add_files(-10 * FRAME as i64, -10);
    let usage = outer.usage();
    assert!((usage.memory, usage.most_memory, usage.disk) == (0, 3 * FRAME, 20));
    assert!(inner.offline().is_none());
    outer.set_offline();
    assert!(inner.offline() == Some(outer));
    inner.free();
    assert!(!inner.is_within(outer) && inner.offline() == Some(inner) && inner.room() == (0, 0));
    outer.free();
    group.free();
    crate::println!("Sandbox self-test passed.");
}
