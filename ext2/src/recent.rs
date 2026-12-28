//! A map that forgets what nobody has used for some time, so that it never gets too large.
//!
//! There are two generations. What is used moves to the new one. When that is full, it becomes the
//! old one, and the old one goes. So nothing has to be sorted, and all calls are short.

use alloc::collections::{BTreeMap, btree_map::Entry};

pub(crate) struct Recent<T> {
    new: BTreeMap<u32, T>,
    old: BTreeMap<u32, T>,
    /// How much is in the new generation, and how much may be.
    weight: usize,
    most: usize,
}

pub(crate) trait Weight {
    fn weight(&self) -> usize;
}

impl<T: Weight> Recent<T> {
    /// Both generations together have at most about this weight.
    pub const fn new(most: usize) -> Self {
        Self {
            new: BTreeMap::new(),
            old: BTreeMap::new(),
            weight: 0,
            most: most / 2,
        }
    }

    pub fn get(&mut self, key: u32) -> Option<&mut T> {
        // Nothing is in both.
        match self.new.entry(key) {
            Entry::Occupied(found) => Some(found.into_mut()),
            Entry::Vacant(place) => {
                let value = self.old.remove(&key)?;
                self.weight += value.weight();
                Some(place.insert(value))
            }
        }
    }

    /// Returns what has to go. If there is a lock around this, the caller drops it without that.
    #[must_use]
    pub fn insert(&mut self, key: u32, value: T) -> Gone<T> {
        self.weight += value.weight();
        let one = self.new.insert(key, value);
        let other = self.old.remove(&key);
        if let Some(one) = &one {
            self.weight = self.weight.saturating_sub(one.weight());
        }
        let mut gone = Gone([one, other], BTreeMap::new());
        if self.weight > self.most {
            gone.1 = core::mem::replace(&mut self.old, core::mem::take(&mut self.new));
            self.weight = 0;
        }
        gone
    }

    /// Something that `get` has just returned weighs more now.
    pub fn grow(&mut self, weight: usize) {
        self.weight += weight;
    }

    #[must_use]
    pub fn remove(&mut self, key: u32) -> Option<T> {
        if let Some(value) = self.new.remove(&key) {
            self.weight = self.weight.saturating_sub(value.weight());
            return Some(value);
        }
        self.old.remove(&key)
    }

    /// Takes over what others do not need any more, in place of the old generation.
    #[must_use]
    pub fn adopt(&mut self, others: BTreeMap<u32, T>) -> Gone<T> {
        Gone([None, None], core::mem::replace(&mut self.old, others))
    }

    /// The first key from one on that is there, before an end.
    pub fn next(&self, from: u32, end: u32) -> Option<u32> {
        let first = |map: &BTreeMap<u32, T>| map.range(from..end).next().map(|(key, _)| *key);
        first(&self.new).into_iter().chain(first(&self.old)).min()
    }
}

/// What a map has forgotten. It is only there to be dropped.
pub(crate) struct Gone<T>([Option<T>; 2], BTreeMap<u32, T>);
