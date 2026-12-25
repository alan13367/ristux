//! Which clusters follow each other, and which are free.

use alloc::{collections::BTreeMap, vec::Vec};

use crate::{
    Error, Result, buffer,
    disk::{Disk, Page, Stage, Store},
    number, zeros,
};

/// The first cluster has this number.
pub const FIRST: u32 = 2;
/// How much of the table is read at once.
const CHUNK: usize = 4096;
/// The chains of so many files are kept.
const MOST_CHAINS: usize = 64;

/// How large the numbers in the table are.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Fat12,
    Fat16,
    Fat32,
    ExFat,
}

impl Kind {
    fn bits(self) -> u64 {
        match self {
            Self::Fat12 => 12,
            Self::Fat16 => 16,
            Self::Fat32 | Self::ExFat => 32,
        }
    }

    /// What tells the end of a chain. Everything from `END - 7` is one, except in exFAT.
    fn end(self) -> u32 {
        match self {
            Self::Fat12 => 0xfff,
            Self::Fat16 => 0xffff,
            Self::Fat32 => 0x0fff_ffff,
            Self::ExFat => u32::MAX,
        }
    }

    /// The bytes that the numbers of the first clusters need.
    pub fn table_len(self, clusters: u32) -> u64 {
        (u64::from(clusters) * self.bits()).div_ceil(8)
    }
}

/// Clusters that follow each other on the disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Run {
    pub first: u32,
    pub count: u32,
}

impl Run {
    pub fn end(self) -> u32 {
        self.first + self.count
    }

    /// Without the first ones.
    fn skip(self, count: u32) -> Self {
        Self {
            first: self.first + count,
            count: self.count - count,
        }
    }
}

fn one(first: u32) -> Run {
    Run { first, count: 1 }
}

/// Which clusters a file has.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Chain {
    /// 0 if there are none.
    pub first: u32,
    /// They all follow each other, and the table says nothing about them. Only exFAT has this.
    pub fixed: Option<u32>,
}

impl Chain {
    pub const EMPTY: Self = Self {
        first: 0,
        fixed: None,
    };
}

/// What is known about a chain.
#[derive(Default)]
struct Known {
    /// Each with the position of its first cluster in the file.
    runs: Vec<(u32, Run)>,
    is_complete: bool,
}

impl Known {
    fn len(&self) -> u32 {
        self.runs.last().map_or(0, |(at, run)| at + run.count)
    }

    fn add(&mut self, new: Run) {
        let len = self.len();
        match self.runs.last_mut() {
            Some((_, run)) if run.end() == new.first => run.count += new.count,
            _ => self.runs.push((len, new)),
        }
    }

    fn find(&self, index: u32) -> Option<Run> {
        let after = self.runs.partition_point(|(at, _)| *at <= index);
        let (at, run) = self.runs.get(after.checked_sub(1)?)?;
        (index - at < run.count).then(|| run.skip(index - at))
    }
}

pub struct Clusters {
    pub kind: Kind,
    /// Where the copies of the table are. The first one counts.
    pub tables: Vec<u64>,
    /// How many there are. The last one has the number `count + 1`.
    pub count: u32,
    pub bytes: u32,
    /// Where the first one is.
    pub start: u64,
    /// A bit for each one that is in use, or was until shortly.
    used: Vec<u64>,
    free: u32,
    /// Those that were given back, but not on the disk yet.
    held: u32,
    /// Where to look for free ones.
    next: u32,
    /// Where exFAT has the same bits.
    pub bitmap: Vec<Run>,
    known: BTreeMap<u32, Known>,
    /// Clusters at which files end now, with what follows them in the table. That changes once the
    /// new sizes are on the disk, so that no file is ever larger than its chain.
    cuts: BTreeMap<u32, u32>,
}

impl Clusters {
    pub fn new(kind: Kind, tables: Vec<u64>, count: u32, bytes: u32, start: u64) -> Self {
        Self {
            kind,
            tables,
            count,
            bytes,
            start,
            used: Vec::new(),
            free: 0,
            held: 0,
            next: FIRST,
            bitmap: Vec::new(),
            known: BTreeMap::new(),
            cuts: BTreeMap::new(),
        }
    }

    pub fn holds(&self, run: Run) -> bool {
        let last = u64::from(run.first) + u64::from(run.count);
        run.first >= FIRST && last <= u64::from(self.count) + u64::from(FIRST)
    }

    /// Where a cluster is.
    pub fn place(&self, cluster: u32) -> u64 {
        self.start + u64::from(cluster - FIRST) * u64::from(self.bytes)
    }

    /// How many a file of some size needs.
    pub fn needed(&self, bytes: u64) -> u64 {
        bytes.div_ceil(u64::from(self.bytes))
    }

    /// The free ones, also those that can only be used soon.
    pub fn free(&self) -> u32 {
        self.free + self.held
    }

    pub fn next(&self) -> u32 {
        self.next
    }

    // The table

    /// The place of a number in a table, and by how many bits it is moved there.
    fn slot(&self, cluster: u32) -> (u64, u32) {
        let bits = u64::from(cluster) * self.kind.bits();
        (bits / 8, (bits % 8) as u32)
    }

    fn decode(&self, bytes: &[u8], shift: u32) -> u32 {
        match self.kind {
            Kind::Fat12 => number(&bytes[..2]) as u32 >> shift & 0xfff,
            Kind::Fat16 => number(&bytes[..2]) as u32,
            Kind::Fat32 => number(&bytes[..4]) as u32 & 0x0fff_ffff,
            Kind::ExFat => number(&bytes[..4]) as u32,
        }
    }

    fn encode(&self, bytes: &mut [u8], shift: u32, value: u32) {
        let old = self.decode(bytes, shift);
        let bytes = &mut bytes[..if self.kind.bits() < 32 { 2 } else { 4 }];
        // All other bits stay.
        let all = number(bytes) as u32 ^ (old ^ value) << shift;
        bytes.copy_from_slice(&all.to_le_bytes()[..bytes.len()]);
    }

    /// Goes through the numbers of some clusters, until `visit` returns false.
    fn walk<D: Disk, P: Page>(
        &self,
        store: &Store<D, P>,
        range: core::ops::Range<u32>,
        mut visit: impl FnMut(u32, u32) -> bool,
    ) -> Result<()> {
        let mut chunk = buffer(CHUNK)?;
        let mut cluster = range.start;
        while cluster < range.end {
            let (start, _) = self.slot(cluster);
            let table_end = self.kind.table_len(self.count + FIRST);
            let len = (table_end - start).min(CHUNK as u64) as usize;
            store.read(self.tables[0] + start, &mut chunk[..len])?;
            while cluster < range.end {
                let (at, shift) = self.slot(cluster);
                let at = (at - start) as usize;
                let size = if self.kind.bits() < 32 { 2 } else { 4 };
                // The last number of FAT12 may end with its byte.
                if at + size > len && start + (len as u64) < table_end {
                    break;
                }
                let mut bytes = [0; 4];
                let there = (len - at).min(size);
                bytes[..there].copy_from_slice(&chunk[at..at + there]);
                if !visit(cluster, self.decode(&bytes, shift)) {
                    return Ok(());
                }
                cluster += 1;
            }
        }
        Ok(())
    }

    /// Changes the numbers of clusters that follow each other.
    fn put<D: Disk, P: Page>(
        &self,
        store: &mut Store<D, P>,
        run: Run,
        value: impl Fn(u32) -> u32,
    ) -> Result<()> {
        let mut chunk = buffer(CHUNK)?;
        let mut cluster = run.first;
        while cluster < run.end() {
            let (start, _) = self.slot(cluster);
            // Every number has room in this, also of FAT12.
            let most = ((CHUNK - 2) as u64 * 8 / self.kind.bits()) as u32;
            let last = run.end().min(cluster + most);
            let (end, shift) = self.slot(last - 1);
            let end = end + (u64::from(shift) + self.kind.bits()).div_ceil(8);
            let bytes = &mut chunk[..(end - start) as usize];
            store.read(self.tables[0] + start, bytes)?;
            for cluster in cluster..last {
                let (at, shift) = self.slot(cluster);
                self.encode(&mut bytes[(at - start) as usize..], shift, value(cluster));
            }
            for table in &self.tables {
                store.write(Stage::Clusters, table + start, bytes, false)?;
            }
            cluster = last;
        }
        Ok(())
    }

    /// Lets some clusters follow each other in the table, with something after the last one.
    fn link<D: Disk, P: Page>(
        &self,
        store: &mut Store<D, P>,
        run: Run,
        after: Option<u32>,
    ) -> Result<()> {
        let after = after.unwrap_or(self.kind.end());
        let last = run.end() - 1;
        self.put(store, run, |cluster| match cluster == last {
            true => after,
            false => cluster + 1,
        })
    }

    /// Reads which clusters are free.
    pub fn count_free<D: Disk, P: Page>(&mut self, store: &Store<D, P>) -> Result<()> {
        let words = (self.count + FIRST).div_ceil(64) as usize;
        let mut used = Vec::new();
        used.try_reserve_exact(words)
            .map_err(|_| Error::NoMemory)?;
        used.resize(words, 0u64);
        let mut free = 0;
        if self.kind == Kind::ExFat {
            let mut chunk = buffer(CHUNK)?;
            let mut cluster = FIRST;
            for run in &self.bitmap {
                let len = u64::from(run.count) * u64::from(self.bytes);
                let mut done = 0;
                while done < len && cluster < self.count + FIRST {
                    let part = &mut chunk[..(len - done).min(CHUNK as u64) as usize];
                    store.read(self.place(run.first) + done, part)?;
                    done += part.len() as u64;
                    let bits = part.iter().flat_map(|byte| (0..8).map(move |bit| byte >> bit & 1));
                    for bit in bits.take((self.count + FIRST - cluster) as usize) {
                        used[cluster as usize / 64] |= u64::from(bit) << (cluster % 64);
                        free += 1 - u32::from(bit);
                        cluster += 1;
                    }
                }
            }
            if cluster < self.count + FIRST {
                return Err(Error::Damaged);
            }
        } else {
            self.walk(store, FIRST..self.count + FIRST, |cluster, value| {
                used[cluster as usize / 64] |= u64::from(value != 0) << (cluster % 64);
                free += u32::from(value == 0);
                true
            })?;
        }
        (self.used, self.free) = (used, free);
        Ok(())
    }

    pub fn is_used(&self, cluster: u32) -> bool {
        self.used[cluster as usize / 64] >> (cluster % 64) & 1 != 0
    }

    /// Notes what is in use, also in the list that exFAT has on the disk.
    fn mark<D: Disk, P: Page>(
        &mut self,
        store: &mut Store<D, P>,
        run: Run,
        is_used: bool,
    ) -> Result<()> {
        let bits = u64::from(run.first - FIRST)..u64::from(run.end() - FIRST);
        let mut start = 0;
        for part in &self.bitmap {
            let place = self.start + u64::from(part.first - FIRST) * u64::from(self.bytes);
            let end = start + u64::from(part.count) * u64::from(self.bytes);
            let bytes = (bits.start / 8).max(start)..bits.end.div_ceil(8).min(end);
            if bytes.start < bytes.end {
                let mut old = buffer((bytes.end - bytes.start) as usize)?;
                let place = place + bytes.start - start;
                store.read(place, &mut old)?;
                for bit in bits.start.max(bytes.start * 8)..bits.end.min(bytes.end * 8) {
                    let byte = &mut old[(bit / 8 - bytes.start) as usize];
                    *byte = *byte & !(1 << (bit % 8)) | u8::from(is_used) << (bit % 8);
                }
                store.write(Stage::Clusters, place, &old, false)?;
            }
            start = end;
        }
        for cluster in run.first..run.end() {
            // On a damaged volume, two files can have the same one.
            if self.is_used(cluster) != is_used {
                self.used[cluster as usize / 64] ^= 1 << (cluster % 64);
                match is_used {
                    true => self.free -= 1,
                    false => self.free += 1,
                }
            }
        }
        Ok(())
    }

    /// The first free ones from a cluster on, but at most `most` that follow each other.
    fn find_free(&self, from: u32, most: u32) -> Option<Run> {
        let end = self.count + FIRST;
        let mut first = from;
        while first < end && self.is_used(first) {
            // Whole words of used ones are common.
            first = match first % 64 == 0 && self.used[first as usize / 64] == u64::MAX {
                true => first + 64,
                false => first + 1,
            };
        }
        if first >= end {
            return None;
        }
        let last = end.min(first.saturating_add(most));
        let count = (first..last).take_while(|it| !self.is_used(*it)).count();
        Some(Run {
            first,
            count: count as u32,
        })
    }

    /// Takes up to `most` free clusters, after some other ones if possible.
    fn allocate<D: Disk, P: Page>(
        &mut self,
        store: &mut Store<D, P>,
        after: Option<u32>,
        most: u32,
    ) -> Result<Run> {
        let end = self.count + FIRST;
        let follows = after.filter(|goal| *goal < end && !self.is_used(*goal));
        let run = follows
            .and_then(|goal| self.find_free(goal, most))
            .or_else(|| self.find_free(self.next, most))
            .or_else(|| self.find_free(FIRST, most))
            .ok_or(Error::NoSpace)?;
        self.mark(store, run, true)?;
        self.next = if run.end() < end { run.end() } else { FIRST };
        Ok(run)
    }

    /// Notes that nothing has some clusters any more. They are only free once that is on the disk.
    fn give_back<D: Disk, P: Page>(&mut self, store: &mut Store<D, P>, run: Run) {
        self.held += run.count;
        self.cuts.retain(|last, _| !(run.first..run.end()).contains(last));
        store.free(run);
    }

    /// Makes clusters free that `Store::finish` has returned.
    pub fn make_free<D: Disk, P: Page>(
        &mut self,
        store: &mut Store<D, P>,
        runs: Vec<Run>,
    ) -> Result<()> {
        let mut result = Ok(());
        for run in runs {
            let cut = self.cuts.iter().find(|(_, first)| **first == run.first);
            let cut = cut.map(|(last, _)| *last);
            let ended = match cut {
                Some(last) => self.link(store, one(last), None),
                None => Ok(()),
            };
            let done = ended.and_then(|()| match self.kind {
                Kind::ExFat => Ok(()),
                _ => self.put(store, run, |_| 0),
            });
            let done = done.and_then(|()| self.mark(store, run, false));
            if let (Ok(()), Some(last)) = (&done, cut) {
                self.cuts.remove(&last);
            }
            match done {
                Ok(()) => self.held -= run.count,
                Err(err) => {
                    // Without memory, it has to wait.
                    store.free(run);
                    result = Err(err);
                }
            }
        }
        result
    }

    // Files

    /// Finds up to `most` clusters of a file that follow each other, from the one with a number in
    /// the file. Nothing if the file has fewer.
    pub fn find<D: Disk, P: Page>(
        &mut self,
        store: &Store<D, P>,
        chain: Chain,
        index: u32,
        most: u32,
    ) -> Result<Option<Run>> {
        if chain.first == 0 {
            return Ok(None);
        }
        let run = match chain.fixed {
            Some(count) => {
                let run = Run {
                    first: chain.first,
                    count,
                };
                if !self.holds(run) {
                    return Err(Error::Damaged);
                }
                (index < count).then(|| run.skip(index))
            }
            None => {
                let end = index.saturating_add(most);
                self.follow(store, chain.first, end)?.find(index)
            }
        };
        Ok(run.map(|run| Run {
            count: run.count.min(most.max(1)),
            ..run
        }))
    }

    /// How many clusters a file has, and the last of them.
    pub fn measure<D: Disk, P: Page>(
        &mut self,
        store: &Store<D, P>,
        chain: Chain,
    ) -> Result<(u32, Option<u32>)> {
        if chain.first == 0 {
            return Ok((0, None));
        }
        if let Some(count) = chain.fixed {
            return Ok((count, Some(chain.first + count - 1)));
        }
        let known = self.follow(store, chain.first, u32::MAX)?;
        let last = known.runs.last().map(|(_, run)| run.end() - 1);
        Ok((known.len(), last))
    }

    /// Reads a chain until it is known up to the cluster with a number in the file.
    fn follow<D: Disk, P: Page>(
        &mut self,
        store: &Store<D, P>,
        first: u32,
        end: u32,
    ) -> Result<&Known> {
        if self.known.len() >= MOST_CHAINS && !self.known.contains_key(&first) {
            // Another one is read again when it is needed.
            self.known.pop_first();
        }
        let mut known = self.known.remove(&first).unwrap_or_default();
        if known.runs.is_empty() {
            if !self.holds(one(first)) {
                return Err(Error::Damaged);
            }
            known.add(one(first));
        }
        while !known.is_complete && known.len() < end {
            let Some((_, last)) = known.runs.last().copied() else {
                break;
            };
            // As long as the clusters follow each other, one look at the table is enough.
            let mut from = last.end() - 1;
            let mut next = None;
            let mut error = None;
            self.walk(store, from..self.count + FIRST, |cluster, value| {
                let is_end = value >= self.kind.end() - 7 && self.kind != Kind::ExFat
                    || value == self.kind.end();
                if is_end || self.cuts.contains_key(&cluster) {
                    known.is_complete = true;
                    return false;
                }
                if !self.holds(one(value)) {
                    error = Some(Error::Damaged);
                    return false;
                }
                if value != cluster + 1 {
                    next = Some(value);
                    return false;
                }
                known.add(one(value));
                from = value;
                known.len() < end && known.len() <= self.count
            })?;
            if let Some(next) = next {
                known.add(one(next));
            }
            // More than there are means that it goes round.
            if known.len() > self.count {
                error = Some(Error::Damaged);
            }
            if let Some(error) = error {
                return Err(error);
            }
        }
        Ok(self.known.entry(first).or_insert(known))
    }

    /// Adds up to `most` clusters to a file, and returns them.
    pub fn extend<D: Disk, P: Page>(
        &mut self,
        store: &mut Store<D, P>,
        chain: &mut Chain,
        most: u32,
    ) -> Result<Run> {
        let (count, last) = self.measure(store, *chain)?;
        let run = self.allocate(store, last.map(|last| last + 1), most)?;
        let result = self.append(store, chain, (count, last), run);
        if result.is_err() {
            let _ = self.mark(store, run, false);
            self.known.remove(&chain.first);
        }
        result.map(|()| run)
    }

    fn append<D: Disk, P: Page>(
        &mut self,
        store: &mut Store<D, P>,
        chain: &mut Chain,
        (count, last): (u32, Option<u32>),
        run: Run,
    ) -> Result<()> {
        let Some(last) = last else {
            *chain = Chain {
                first: run.first,
                fixed: (self.kind == Kind::ExFat).then_some(run.count),
            };
            if chain.fixed.is_none() {
                self.link(store, run, None)?;
                self.known.insert(
                    run.first,
                    Known {
                        runs: [(0, run)].into(),
                        is_complete: true,
                    },
                );
            }
            return Ok(());
        };
        if chain.fixed.is_some() {
            if last + 1 == run.first {
                chain.fixed = Some(count + run.count);
                return Ok(());
            }
            // From now on, the table has to say what follows.
            let old = Run {
                first: chain.first,
                count,
            };
            self.link(store, run, None)?;
            self.link(store, old, Some(run.first))?;
            chain.fixed = None;
            let runs = [(0, old), (count, run)].into();
            let is_complete = true;
            self.known.insert(chain.first, Known { runs, is_complete });
            return Ok(());
        }
        self.link(store, run, None)?;
        self.put(store, one(last), |_| run.first)?;
        self.cuts.remove(&last);
        if let Some(known) = self.known.get_mut(&chain.first) {
            known.add(run);
        }
        Ok(())
    }

    /// Leaves a file only its first clusters.
    pub fn cut<D: Disk, P: Page>(
        &mut self,
        store: &mut Store<D, P>,
        chain: &mut Chain,
        count: u32,
    ) -> Result<()> {
        let (old, _) = self.measure(store, *chain)?;
        if count >= old {
            return Ok(());
        }
        let mut rest = Vec::new();
        let mut index = count;
        while let Some(run) = self.find(store, *chain, index, u32::MAX)? {
            rest.push(run);
            index += run.count;
        }
        match (&mut chain.fixed, count) {
            (_, 0) => {
                self.known.remove(&chain.first);
                *chain = Chain::EMPTY;
            }
            (Some(fixed), _) => *fixed = count,
            (None, _) => {
                let last = self.find(store, *chain, count - 1, 1)?;
                let last = last.ok_or(Error::Damaged)?;
                if let Some(next) = rest.first() {
                    self.cuts.insert(last.first, next.first);
                }
                if let Some(known) = self.known.get_mut(&chain.first) {
                    known.runs.retain(|(at, _)| *at < count);
                    if let Some((at, run)) = known.runs.last_mut() {
                        run.count = run.count.min(count - *at);
                    }
                }
            }
        }
        for run in rest {
            self.give_back(store, run);
        }
        Ok(())
    }

    // For repairs

    /// Ends a chain that is only right up to some cluster.
    pub fn end<D: Disk, P: Page>(
        &mut self,
        store: &mut Store<D, P>,
        chain: Chain,
        count: u32,
    ) -> Result<()> {
        let last = self.find(store, chain, count - 1, 1)?;
        self.link(store, last.ok_or(Error::Damaged)?, None)?;
        self.known.remove(&chain.first);
        Ok(())
    }

    /// Makes clusters free or not, whatever they were.
    pub fn set_used<D: Disk, P: Page>(
        &mut self,
        store: &mut Store<D, P>,
        run: Run,
        is_used: bool,
    ) -> Result<()> {
        if !is_used && self.kind != Kind::ExFat {
            self.put(store, run, |_| 0)?;
        }
        self.mark(store, run, is_used)
    }

    /// How many of some clusters are said to be broken.
    pub fn count_bad<D: Disk, P: Page>(&self, store: &Store<D, P>, run: Run) -> Result<u32> {
        let mut count = 0;
        self.walk(store, run.first..run.end(), |_, value| {
            count += u32::from(value == self.kind.end() - 8);
            true
        })?;
        Ok(count)
    }

    /// Fills a cluster with zeros that a directory got.
    pub fn clear<D: Disk, P: Page>(&self, store: &mut Store<D, P>, cluster: u32) -> Result<()> {
        let place = self.place(cluster);
        zeros(store, Stage::New, place, self.bytes.into())
    }
}
