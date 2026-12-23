//! Locks for parts of files, as with `fcntl`.

use alloc::vec::Vec;

use super::{FsResult, LockKind, VfsError};
use crate::process::Pid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockOwner {
    /// Loses its locks when it closes any descriptor of the file.
    Process(Pid),
    /// An open file, by its number, with everyone who shares it.
    OpenFile(usize),
}

/// Bytes of a file. `end` is the first one that does not belong to it, or the largest
/// number for everything that will ever follow.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }

    /// Whether they overlap, or one begins where the other ends.
    fn touches(self, other: Self) -> bool {
        self.start <= other.end && other.start <= self.end
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Record {
    pub owner: LockOwner,
    pub range: ByteRange,
    pub kind: LockKind,
}

/// A process that waits, by its thread, and the one whose lock it waits for.
struct Waiter {
    thread: Pid,
    process: Pid,
    holder: Pid,
}

/// The locks in all files. `N` says which file.
pub struct Records<N> {
    held: Vec<(N, Record)>,
    waiters: Vec<Waiter>,
}

impl<N: Copy + Eq> Records<N> {
    pub const fn new() -> Self {
        Self {
            held: Vec::new(),
            waiters: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    /// A lock of somebody else that does not allow this one.
    pub fn conflict(&self, node: N, wanted: &Record) -> Option<Record> {
        self.held
            .iter()
            .filter(|(other, _)| *other == node)
            .map(|(_, held)| *held)
            .find(|held| {
                held.owner != wanted.owner
                    && held.range.overlaps(wanted.range)
                    && (held.kind == LockKind::Exclusive || wanted.kind == LockKind::Exclusive)
            })
    }

    /// Adds a lock, which replaces what the owner had there.
    pub fn add(&mut self, node: N, mut wanted: Record) -> FsResult<()> {
        if self.conflict(node, &wanted).is_some() {
            return Err(VfsError::WouldBlock);
        }
        // One for the new lock, and one in case it splits another.
        self.held
            .try_reserve(2)
            .map_err(|_| VfsError::OutOfMemory)?;
        self.cut(node, wanted.owner, wanted.range);
        // Neighbours of the same kind become one, so that a program that locks one byte
        // after the other does not use more and more memory.
        self.held.retain(|(other, held)| {
            let joins = *other == node
                && held.owner == wanted.owner
                && held.kind == wanted.kind
                && held.range.touches(wanted.range);
            if joins {
                wanted.range.start = wanted.range.start.min(held.range.start);
                wanted.range.end = wanted.range.end.max(held.range.end);
            }
            !joins
        });
        self.held.push((node, wanted));
        Ok(())
    }

    pub fn remove(&mut self, node: N, owner: LockOwner, range: ByteRange) -> FsResult<()> {
        self.held
            .try_reserve(1)
            .map_err(|_| VfsError::OutOfMemory)?;
        self.cut(node, owner, range);
        Ok(())
    }

    /// Removes the locks of an owner from a range. There is room for one more lock.
    fn cut(&mut self, node: N, owner: LockOwner, range: ByteRange) {
        self.forget_waiters(owner);
        let mut rest = None;
        self.held.retain_mut(|(other, held)| {
            if *other != node || held.owner != owner || !held.range.overlaps(range) {
                return true;
            }
            let before = held.range.start < range.start;
            let after = held.range.end > range.end;
            if after {
                let after = ByteRange {
                    start: range.end,
                    end: held.range.end,
                };
                if before {
                    rest = Some(Record {
                        range: after,
                        ..*held
                    });
                } else {
                    held.range = after;
                }
            }
            if before {
                held.range.end = range.start;
            }
            before || after
        });
        self.held.extend(rest.map(|rest| (node, rest)));
    }

    /// Removes the locks of an owner, in one file or in all. Returns whether it had any.
    pub fn release(&mut self, owner: LockOwner, node: Option<N>) -> bool {
        self.forget_waiters(owner);
        let count = self.held.len();
        self.held
            .retain(|(other, held)| held.owner != owner || node.is_some_and(|node| node != *other));
        self.held.len() != count
    }

    /// Notes for whom a thread waits, unless they would wait for each other forever.
    pub fn wait(&mut self, thread: Pid, process: Pid, holder: LockOwner) -> FsResult<()> {
        self.end_wait(thread);
        // An open file can be in many hands, so nobody knows what they wait for.
        let LockOwner::Process(holder) = holder else {
            return Ok(());
        };
        if self.waits_for(holder, process) {
            return Err(VfsError::Deadlock);
        }
        self.waiters
            .try_reserve(1)
            .map_err(|_| VfsError::OutOfMemory)?;
        self.waiters.push(Waiter {
            thread,
            process,
            holder,
        });
        Ok(())
    }

    pub fn end_wait(&mut self, thread: Pid) {
        self.waiters.retain(|waiter| waiter.thread != thread);
    }

    /// Whether a process waits for another one, also through others. Of a process with
    /// several waiting threads this looks only at one, because the others could still
    /// give the lock back.
    fn waits_for(&self, mut process: Pid, wanted: Pid) -> bool {
        // A path that is longer than this goes in circles.
        for _ in 0..=self.waiters.len() {
            if process == wanted {
                return true;
            }
            let mut waiters = self.waiters.iter();
            let Some(waiter) = waiters.find(|waiter| waiter.process == process) else {
                return false;
            };
            process = waiter.holder;
        }
        false
    }

    /// Forgets who waits for an owner that gives up a lock. They look again when they
    /// are woken, which has to follow.
    fn forget_waiters(&mut self, owner: LockOwner) {
        self.waiters
            .retain(|waiter| LockOwner::Process(waiter.holder) != owner);
    }
}

pub fn self_test() -> bool {
    use LockKind::{Exclusive, Shared};
    let range = |start, end| ByteRange { start, end };
    let record = |pid, start, end, kind| Record {
        owner: LockOwner::Process(pid),
        range: range(start, end),
        kind,
    };
    let mut records = Records::new();
    let is_split = records.add(0, record(1, 0, 100, Exclusive)).is_ok()
        && records.add(0, record(1, 40, 60, Shared)).is_ok()
        && records.held.len() == 3
        && records.add(0, record(2, 50, 55, Shared)).is_ok()
        && records.add(0, record(2, 50, 61, Shared)) == Err(VfsError::WouldBlock)
        && records.add(1, record(2, 0, u64::MAX, Exclusive)).is_ok();
    let is_joined = records
        .remove(0, LockOwner::Process(2), range(0, 100))
        .is_ok()
        && records.add(0, record(1, 40, 60, Exclusive)).is_ok()
        && records.held.len() == 2;
    let finds_circles = records.wait(10, 1, LockOwner::Process(2)).is_ok()
        && records.wait(30, 3, LockOwner::Process(1)).is_ok()
        && records.wait(20, 2, LockOwner::Process(3)) == Err(VfsError::Deadlock);
    let is_released = records.release(LockOwner::Process(1), None)
        && records.wait(20, 2, LockOwner::Process(3)).is_ok()
        && records.release(LockOwner::Process(2), Some(1))
        && records.is_empty();
    is_split && is_joined && finds_circles && is_released
}
