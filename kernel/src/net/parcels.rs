//! Puts packets together that were split on their way.

use alloc::vec::Vec;

use super::packet::{Key, MAX_PACKET, Packet, Part};

/// How long the parts may take, in milliseconds.
const PATIENCE: u64 = 30_000;
/// Most packets that wait for a part, and what they may use together. The oldest make room, so that
/// nobody can fill the memory with parts.
const MOST: usize = 64;
const MOST_BYTES: usize = 1024 * 1024;
/// Most parts of one packet.
const MOST_PARTS: usize = 64;

struct Parcel {
    since: u64,
    /// Sorted by their places.
    parts: Vec<Part>,
}

impl Parcel {
    fn key(&self) -> Option<Key> {
        self.parts.first().map(|part| part.key)
    }

    fn bytes(&self) -> usize {
        self.parts.iter().map(|part| part.data.len()).sum()
    }

    /// Whether nothing is missing.
    fn is_complete(&self) -> bool {
        let mut end = 0;
        let has_no_gap = self.parts.iter().all(|part| {
            let fits = part.start == end;
            end += part.data.len();
            fits
        });
        has_no_gap && self.parts.last().is_some_and(|part| !part.has_more)
    }
}

pub struct Parcels {
    waiting: Vec<Parcel>,
}

impl Parcels {
    pub const fn new() -> Self {
        Self {
            waiting: Vec::new(),
        }
    }

    /// Adds a part. Returns the packet when it was the last one that was missing.
    pub fn add(&mut self, part: Part, now: u64) -> Option<Packet> {
        self.waiting
            .retain(|parcel| now.saturating_sub(parcel.since) < PATIENCE);
        let end = part.start + part.data.len();
        let is_odd = part.has_more && !part.data.len().is_multiple_of(8);
        if part.data.is_empty() || is_odd || end > MAX_PACKET {
            return None;
        }
        let same = |parcel: &Parcel| parcel.key() == Some(part.key);
        let index = match self.waiting.iter().position(same) {
            Some(index) => index,
            None => {
                self.make_room(part.data.len());
                self.waiting.push(Parcel {
                    since: now,
                    parts: Vec::new(),
                });
                self.waiting.len() - 1
            }
        };
        let parcel = &mut self.waiting[index];
        let place = parcel.parts.partition_point(|old| old.start < part.start);
        let before = place
            .checked_sub(1)
            .and_then(|before| parcel.parts.get(before));
        let after = parcel.parts.get(place);
        if after == Some(&part) {
            // It came twice.
            return None;
        }
        let overlaps = before.is_some_and(|old| old.start + old.data.len() > part.start)
            || after.is_some_and(|old| old.start < end)
            || !part.has_more && after.is_some()
            || before.is_some_and(|old| !old.has_more);
        if overlaps || parcel.parts.len() >= MOST_PARTS {
            // Honest computers do not do this, and which one to believe is a matter of luck.
            self.waiting.swap_remove(index);
            return None;
        }
        parcel.parts.insert(place, part);
        if !parcel.is_complete() {
            return None;
        }
        let mut parts = self.waiting.swap_remove(index).parts.into_iter();
        let mut whole = parts.next()?;
        for part in parts {
            // If one router had too much to do, it is said about the whole packet.
            whole.class |= part.class & 3;
            whole.data.extend_from_slice(&part.data);
        }
        whole.into_packet()
    }

    fn make_room(&mut self, bytes: usize) {
        let used = |all: &[Parcel]| all.iter().map(Parcel::bytes).sum::<usize>();
        while self.waiting.len() >= MOST || used(&self.waiting) + bytes > MOST_BYTES {
            let oldest = self.waiting.iter().enumerate();
            let Some((index, _)) = oldest.min_by_key(|(_, parcel)| parcel.since) else {
                return;
            };
            self.waiting.swap_remove(index);
        }
    }
}
