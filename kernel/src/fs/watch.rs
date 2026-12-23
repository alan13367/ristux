//! Lists of files that a program watches, as with `epoll`.

use alloc::vec::Vec;

use super::{File, FsResult, PollReady, VfsError, WeakFile, special::Special, special::new_id};
use crate::{
    sched::{self, Event},
    sync::mutex::{Mutex, Rank},
};

// Bits of `epoll_event`.
const READ: u32 = 0x1;
const WRITE: u32 = 0x4;
const ERROR: u32 = 0x8;
const HANGUP: u32 = 0x10;
/// Other names for reading and writing.
const READ_NORMAL: u32 = 0x40;
const WRITE_NORMAL: u32 = 0x100;
const PEER_CLOSED: u32 = 0x2000;
const ONCE: u32 = 1 << 30;
/// Report only what is new.
const EDGE: u32 = 1 << 31;

pub struct Watch {
    id: usize,
    entries: Mutex<Vec<Entry>>,
}

struct Entry {
    /// The descriptor with which it was added.
    number: i32,
    file: WeakFile,
    wanted: u32,
    data: u64,
    /// The changes of its events when it was last reported.
    seen: Option<u64>,
    /// After it was reported once.
    is_off: bool,
}

/// What a program gets: the bits that are ready, and its own data.
pub type Report = (u32, u64);

impl Entry {
    /// What is ready and not yet known.
    fn news(&self, file: &File) -> Option<(u32, u64)> {
        if self.is_off {
            return None;
        }
        let mut events = Vec::new();
        file.add_events(&mut events);
        // Before the check, so that a change after it counts as new.
        let changes = events.into_iter().map(sched::changes).sum();
        if self.wanted & EDGE != 0 && self.seen == Some(changes) {
            return None;
        }
        let ready = ready_bits(file.poll().ok()?) & (self.wanted | ERROR | HANGUP);
        (ready != 0).then_some((ready, changes))
    }
}

fn ready_bits(ready: PollReady) -> u32 {
    [
        (ready.read, READ | READ_NORMAL),
        (ready.write, WRITE | WRITE_NORMAL),
        (ready.error, ERROR),
        (ready.hangup, HANGUP | PEER_CLOSED),
    ]
    .into_iter()
    .filter(|(is_ready, _)| *is_ready)
    .fold(0, |bits, (_, bit)| bits | bit)
}

impl Watch {
    pub fn new() -> Self {
        Self {
            id: new_id(),
            entries: Mutex::new(Rank::Watch, Vec::new()),
        }
    }

    /// Tells when the list itself changes.
    pub fn event(&self) -> Event {
        Event::Special(self.id)
    }

    pub fn add(&self, number: i32, file: &File, wanted: u32, data: u64) -> FsResult<()> {
        // Two lists that watch each other would never come to an end.
        if matches!(file.special(), Some(Special::Watch(_))) {
            return Err(VfsError::Invalid);
        }
        let mut entries = self.entries.lock();
        entries.retain(|entry| entry.file.upgrade().is_some());
        if find(&mut entries, number, file).is_some() {
            return Err(VfsError::AlreadyExists);
        }
        entries.try_reserve(1).map_err(|_| VfsError::OutOfMemory)?;
        entries.push(Entry {
            number,
            file: file.downgrade(),
            wanted,
            data,
            seen: None,
            is_off: false,
        });
        drop(entries);
        sched::notify(self.event());
        Ok(())
    }

    pub fn change(&self, number: i32, file: &File, wanted: u32, data: u64) -> FsResult<()> {
        let mut entries = self.entries.lock();
        let index = find(&mut entries, number, file).ok_or(VfsError::NotFound)?;
        let entry = &mut entries[index];
        entry.wanted = wanted;
        entry.data = data;
        entry.seen = None;
        entry.is_off = false;
        drop(entries);
        sched::notify(self.event());
        Ok(())
    }

    pub fn remove(&self, number: i32, file: &File) -> FsResult<()> {
        let mut entries = self.entries.lock();
        let index = find(&mut entries, number, file).ok_or(VfsError::NotFound)?;
        entries.remove(index);
        Ok(())
    }

    /// Up to `limit` files that are ready. The next call begins with the others.
    pub fn take_ready(&self, limit: usize) -> FsResult<Vec<Report>> {
        let mut reports = Vec::new();
        let mut entries = self.entries.lock();
        reports
            .try_reserve(limit.min(entries.len()))
            .map_err(|_| VfsError::OutOfMemory)?;
        let mut checked = 0;
        for entry in entries.iter_mut() {
            if reports.len() == limit {
                break;
            }
            checked += 1;
            let Some(file) = entry.file.upgrade() else {
                continue;
            };
            if let Some((ready, changes)) = entry.news(&file) {
                entry.seen = Some(changes);
                entry.is_off = entry.wanted & ONCE != 0;
                reports.push((ready, entry.data));
            }
        }
        entries.rotate_left(checked);
        Ok(reports)
    }

    pub fn has_ready(&self) -> bool {
        self.entries.lock().iter().any(|entry| {
            let file = entry.file.upgrade();
            file.is_some_and(|file| entry.news(&file).is_some())
        })
    }

    /// Adds everything that can make a file ready.
    pub fn add_events(&self, events: &mut Vec<Event>) {
        events.push(self.event());
        for file in self
            .entries
            .lock()
            .iter()
            .filter_map(|entry| entry.file.upgrade())
        {
            file.add_events(events);
        }
    }
}

fn find(entries: &mut [Entry], number: i32, file: &File) -> Option<usize> {
    entries
        .iter()
        .position(|entry| entry.number == number && entry.file.is(file))
}
