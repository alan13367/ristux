//! NTFS of Windows.
//!
//! Everything is a file, also what describes the files: each has a record in the first file, `$MFT`.
//! A record has attributes, such as names, contents, and what a directory has. An attribute that
//! does not fit there is a list of runs, and a file with too many attributes has more records.

use alloc::{collections::BTreeMap, string::String, sync::Arc, vec, vec::Vec};
use core::{cell::RefCell, ops::ControlFlow};

use crate::{
    Error, Info, Ino, Kind, Reader, Result, Stats, Visit, buffer, is_name, lznt1, number, part,
    store::Store,
};

const SECTOR: usize = 512;
/// Records that are always the same.
const VOLUME: Ino = 3;
const ROOT: Ino = 5;
const BITMAP: Ino = 6;
/// The ones before are of the system.
const FIRST_FILE: Ino = 24;
/// Numbers of files also say how often they were used, above this.
const RECORD: u64 = 0xffff_ffff_ffff;

mod kind {
    pub const INFORMATION: u64 = 0x10;
    pub const LIST: u64 = 0x20;
    pub const NAME: u64 = 0x30;
    pub const VOLUME_NAME: u64 = 0x60;
    pub const VOLUME_INFORMATION: u64 = 0x70;
    pub const DATA: u64 = 0x80;
    pub const INDEX: u64 = 0x90;
    pub const INDEX_BLOCKS: u64 = 0xa0;
    pub const BITMAP: u64 = 0xb0;
    pub const LINK: u64 = 0xc0;
    pub const END: u64 = 0xffff_ffff;
}
/// The name of what a directory consists of.
const NAMES: &str = "$I30";

mod note {
    pub const READ_ONLY: u64 = 1;
    pub const HAS_LINK: u64 = 0x400;
    /// The contents are somewhere else, such as in a cloud.
    pub const IS_AWAY: u64 = 0x1000 | 0x4_0000 | 0x40_0000;
    pub const DIRECTORY: u64 = 0x1000_0000;
}
mod link {
    pub const SYMLINK: u64 = 0xa000_000c;
    pub const JUNCTION: u64 = 0xa000_0003;
    /// Made by programs for Linux on Windows
    pub const LINUX: u64 = 0xa000_001d;
    /// Contents that were compressed for a smaller system, in a stream of their own.
    pub const COMPACT: u64 = 0x8000_0017;
}

const MOST_NODES: usize = 512;
/// So many attributes, runs, or records of one file are more than any real one has.
const MOST_PARTS: usize = 1 << 20;

#[derive(Clone, Copy, Debug)]
struct Run {
    /// The first cluster of the file that it has.
    from: u64,
    count: u64,
    /// None if it is missing, and reads as zeros.
    cluster: Option<u64>,
}

#[derive(Debug)]
enum Body {
    Here(Vec<u8>),
    Runs {
        runs: Vec<Run>,
        size: u64,
        /// What was written so far. The rest is zeros.
        written: u64,
        room: u64,
    },
}

#[derive(Debug)]
struct Attribute {
    kind: u64,
    name: String,
    is_encrypted: bool,
    /// How many clusters are compressed together, or 0.
    unit: u64,
    body: Body,
}

impl Attribute {
    fn size(&self) -> u64 {
        match &self.body {
            Body::Here(bytes) => bytes.len() as u64,
            Body::Runs { size, .. } => *size,
        }
    }
}

struct Node {
    is_directory: bool,
    /// Names that Windows made for old programs are not counted.
    links: u32,
    notes: u64,
    times: [u64; 3],
    /// What a link leads to, and of which kind it is.
    link: Option<(u64, Vec<u8>)>,
    attributes: Vec<Attribute>,
}

impl Node {
    fn find(&self, kind: u64, name: &str) -> Option<&Attribute> {
        let mut attributes = self.attributes.iter();
        attributes.find(|it| it.kind == kind && it.name == name)
    }

    fn kind(&self) -> Kind {
        match &self.link {
            Some((link::SYMLINK | link::JUNCTION | link::LINUX, _)) => Kind::Symlink,
            _ if self.is_directory => Kind::Directory,
            _ => Kind::File,
        }
    }
}

/// Clusters that were decompressed last: the file, their place in it, and what they have.
type Unpacked = (Ino, u64, Arc<Vec<u8>>);

pub struct Ntfs {
    store: Store,
    cluster_bytes: u64,
    clusters: u64,
    record_bytes: usize,
    /// Where the records are.
    records: Attribute,
    stats: Stats,
    label: String,
    was_in_use: bool,
    nodes: RefCell<BTreeMap<Ino, Arc<Node>>>,
    unpacked: RefCell<Option<Unpacked>>,
}

fn text(bytes: &[u8]) -> String {
    let units = bytes
        .chunks_exact(2)
        .map(|it| u16::from_le_bytes([it[0], it[1]]));
    let letters = char::decode_utf16(units);
    letters
        .map(|it| it.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Nanoseconds since 1970, from a number of 100 of them since 1601.
fn time(value: u64) -> u64 {
    const BETWEEN: u64 = 116_444_736_000_000_000;
    value.saturating_sub(BETWEEN).saturating_mul(100)
}

/// Each sector of a record ends with a number, so that one shows that was written only in part.
/// This puts back what was there before.
fn check_sectors(bytes: &mut [u8], sign: &[u8; 4]) -> Result<()> {
    if part(bytes, 0, 4)? != sign {
        return Err(Error::Damaged);
    }
    let start = number(bytes, 4, 2)? as usize;
    let count = number(bytes, 6, 2)? as usize;
    if count != bytes.len() / SECTOR + 1 {
        return Err(Error::Damaged);
    }
    let table = part(bytes, start, count * 2)?.to_vec();
    for (sector, saved) in bytes
        .chunks_exact_mut(SECTOR)
        .zip(table[2..].chunks_exact(2))
    {
        let end = &mut sector[SECTOR - 2..];
        if end != &table[..2] {
            return Err(Error::Damaged);
        }
        end.copy_from_slice(saved);
    }
    Ok(())
}

/// Reads a list of runs. Each has two numbers of any length: how many clusters, and how far they are
/// from the ones before.
fn read_runs(bytes: &[u8], mut from: u64, clusters: u64) -> Result<Vec<Run>> {
    let mut runs = Vec::new();
    let mut last = 0i64;
    let mut at = 0;
    while let Some(head) = bytes.get(at).copied().filter(|head| *head != 0) {
        let (count_len, place_len) = (usize::from(head & 0xf), usize::from(head >> 4));
        if !(1..=8).contains(&count_len) || place_len > 8 || runs.len() >= MOST_PARTS {
            return Err(Error::Damaged);
        }
        let count = number(bytes, at + 1, count_len)?;
        let cluster = match place_len {
            0 => None,
            len => {
                let value = number(bytes, at + 1 + count_len, len)?;
                let unused = 64 - len as u32 * 8;
                let step = (value << unused) as i64 >> unused;
                last = last.checked_add(step).ok_or(Error::Damaged)?;
                let start = u64::try_from(last).map_err(|_| Error::Damaged)?;
                let end = start.checked_add(count).filter(|end| *end <= clusters);
                Some(end.map(|_| start).ok_or(Error::Damaged)?)
            }
        };
        let end = from.checked_add(count).filter(|end| *end < 1 << 60);
        let end = end.filter(|_| count > 0).ok_or(Error::Damaged)?;
        runs.push(Run {
            from,
            count,
            cluster,
        });
        from = end;
        at += 1 + count_len + place_len;
    }
    Ok(runs)
}

impl Ntfs {
    pub fn open(store: Store) -> Result<Self> {
        let mut block = [0; SECTOR];
        store.read(0, &mut block).map_err(|err| match err {
            Error::Damaged => Error::Unknown,
            err => err,
        })?;
        if part(&block, 3, 8)? != b"NTFS    " {
            return Err(Error::Unknown);
        }
        let sector = number(&block, 11, 2)?;
        // Large numbers are powers of two.
        let size = |at: usize, unit: u64| -> Result<u64> {
            match number(&block, at, 1)? {
                value @ 1..=0x7f => Ok(value * unit),
                0x80 => Ok(0x80 * unit),
                value @ 0xe1..=0xff => Ok(1 << (256 - value)),
                _ => Err(Error::Damaged),
            }
        };
        let per_cluster = match number(&block, 13, 1)? {
            value @ 0xf0..=0xff => 1 << (256 - value),
            value => value,
        };
        let cluster_bytes = sector * per_cluster;
        let is_right = matches!(sector, 512 | 1024 | 2048 | 4096)
            && per_cluster.is_power_of_two()
            && cluster_bytes <= 2 << 20;
        if !is_right {
            return Err(Error::Damaged);
        }
        let clusters = number(&block, 40, 8)? / per_cluster;
        let record_bytes = size(64, cluster_bytes)?;
        let is_right = clusters <= store.len() / cluster_bytes
            && (1024..=4096).contains(&record_bytes)
            && record_bytes.is_power_of_two();
        if !is_right {
            return Err(Error::Damaged);
        }
        let start = number(&block, 48, 8)?;
        let mut volume = Self {
            store,
            cluster_bytes,
            clusters,
            record_bytes: record_bytes as usize,
            // At first only as much as it takes to read where the others are.
            records: Attribute {
                kind: kind::DATA,
                name: String::new(),
                is_encrypted: false,
                unit: 0,
                body: Body::Runs {
                    runs: vec![Run {
                        from: 0,
                        count: record_bytes.div_ceil(cluster_bytes),
                        cluster: Some(start),
                    }],
                    size: record_bytes,
                    written: record_bytes,
                    room: record_bytes,
                },
            },
            stats: Stats::default(),
            label: String::new(),
            was_in_use: false,
            nodes: RefCell::default(),
            unpacked: RefCell::default(),
        };
        volume.find_records()?;
        let about = volume.node(VOLUME)?;
        if let Some(Body::Here(name)) = about.find(kind::VOLUME_NAME, "").map(|it| &it.body) {
            volume.label = text(name);
        }
        let information = about.find(kind::VOLUME_INFORMATION, "").map(|it| &it.body);
        if let Some(Body::Here(information)) = information {
            volume.was_in_use = number(information, 10, 2)? & 1 != 0;
        }
        volume.stats = volume.count()?;
        Ok(volume)
    }

    /// Reads where the records are, which is in the first of them. The rest of a very long list is
    /// in records that the part before it names.
    fn find_records(&mut self) -> Result<()> {
        let mut known = 0;
        loop {
            let node = self.read_node(0, true)?;
            let records = node.attributes.into_iter();
            let records = records.filter(|it| it.kind == kind::DATA && it.name.is_empty());
            let records = records.last().ok_or(Error::Damaged)?;
            let Body::Runs { runs, .. } = &records.body else {
                return Err(Error::Damaged);
            };
            let count = runs.len();
            self.records = records;
            if count <= known {
                return Ok(());
            }
            known = count;
        }
    }

    /// Counts the clusters that are free, which the bits of a file say.
    fn count(&self) -> Result<Stats> {
        const AT_ONCE: usize = 1 << 18;
        let node = self.node(BITMAP)?;
        let bitmap = node.find(kind::DATA, "").ok_or(Error::Damaged)?;
        let mut bytes = buffer(AT_ONCE)?;
        let len = self.clusters.div_ceil(8);
        let (mut at, mut used) = (0, 0);
        while at < len {
            let count = (len - at).min(AT_ONCE as u64) as usize;
            let read = self.read_attribute(BITMAP, bitmap, at, &mut bytes[..count], false)?;
            if read < count {
                return Err(Error::Damaged);
            }
            // Those after the last cluster are set.
            let bits = bytes[..count]
                .iter()
                .map(|byte| u64::from(byte.count_ones()));
            used += bits.sum::<u64>();
            at += count as u64;
        }
        let extra = len * 8 - self.clusters;
        let files = self.records.size() / self.record_bytes as u64;
        Ok(Stats {
            block_bytes: self.cluster_bytes,
            blocks: self.clusters,
            free: self.clusters.saturating_sub(used.saturating_sub(extra)),
            files,
            files_free: 0,
        })
    }

    // Records

    fn record(&self, number: Ino) -> Result<Vec<u8>> {
        let mut bytes = buffer(self.record_bytes)?;
        let place = number.checked_mul(self.record_bytes as u64);
        let place = place.ok_or(Error::Damaged)?;
        let count = self.read_attribute(0, &self.records, place, &mut bytes, true)?;
        if count < bytes.len() {
            return Err(Error::Damaged);
        }
        check_sectors(&mut bytes, b"FILE")?;
        Ok(bytes)
    }

    /// Adds the attributes of one record. A part of one that is known continues it.
    fn add_attributes(&self, record: &[u8], attributes: &mut Vec<Attribute>) -> Result<()> {
        let mut at = crate::number(record, 20, 2)? as usize;
        loop {
            let get = |place: usize, len| number(record, at + place, len);
            let kind = get(0, 4)?;
            if kind == kind::END {
                return Ok(());
            }
            let len = get(4, 4)? as usize;
            if len < 24 || attributes.len() > MOST_PARTS {
                return Err(Error::Damaged);
            }
            let whole = part(record, at, len)?;
            let name = part(whole, get(10, 2)? as usize, get(9, 1)? as usize * 2)?;
            let (name, flags) = (text(name), get(12, 2)?);
            let is_apart = get(8, 1)? != 0;
            at += len;
            let is_needed = match kind {
                kind::DATA => name.is_empty(),
                kind::INDEX | kind::INDEX_BLOCKS | kind::BITMAP => name == NAMES,
                kind => kind <= kind::NAME || matches!(kind, 0x60 | 0x70 | kind::LINK),
            };
            if !is_needed {
                continue;
            }
            let get = |place: usize, len| number(whole, place, len);
            if !is_apart {
                let (len, place) = (get(16, 4)? as usize, get(20, 2)? as usize);
                attributes.push(Attribute {
                    kind,
                    name,
                    is_encrypted: flags & 0x4000 != 0,
                    unit: 0,
                    body: Body::Here(part(whole, place, len)?.to_vec()),
                });
                continue;
            }
            let from = get(16, 8)?;
            let place = get(32, 2)? as usize;
            let list = whole.get(place..).ok_or(Error::Damaged)?;
            let mut more = read_runs(list, from, self.clusters)?;
            if from == 0 {
                let unit = match (flags & 0xff, get(34, 1)?) {
                    (0, _) => 0,
                    (1, shift @ 1..=8) => 1 << shift,
                    _ => return Err(Error::Unsupported),
                };
                let sizes = (get(40, 8)?, get(48, 8)?, get(56, 8)?);
                let has_less = flags & 0x8001 != 0 && whole.len() >= 72 && place >= 72;
                attributes.push(Attribute {
                    kind,
                    name,
                    is_encrypted: flags & 0x4000 != 0,
                    unit,
                    body: Body::Runs {
                        runs: more,
                        size: sizes.1,
                        written: sizes.2.min(sizes.1),
                        room: if has_less { get(64, 8)? } else { sizes.0 },
                    },
                });
                continue;
            }
            let mut before = attributes.iter_mut().rev();
            let before = before.find(|it| it.kind == kind && it.name == name);
            let Some(Body::Runs { runs, .. }) = before.map(|it| &mut it.body) else {
                return Err(Error::Damaged);
            };
            let end = runs.last().map_or(0, |run| run.from + run.count);
            if from != end || runs.len() + more.len() > MOST_PARTS {
                return Err(Error::Damaged);
            }
            runs.append(&mut more);
        }
    }

    fn node(&self, ino: Ino) -> Result<Arc<Node>> {
        if let Some(node) = self.nodes.borrow().get(&ino) {
            return Ok(Arc::clone(node));
        }
        let node = Arc::new(self.read_node(ino, false)?);
        let mut nodes = self.nodes.borrow_mut();
        if nodes.len() >= MOST_NODES {
            nodes.clear();
        }
        nodes.insert(ino, Arc::clone(&node));
        Ok(node)
    }

    /// With `is_partial`, records that cannot be found yet are left out.
    fn read_node(&self, ino: Ino, is_partial: bool) -> Result<Node> {
        const IS_USED: u64 = 1;
        const IS_DIRECTORY: u64 = 2;
        let record = self.record(ino)?;
        let flags = number(&record, 22, 2)?;
        if flags & IS_USED == 0 || number(&record, 32, 8)? & RECORD != 0 {
            return Err(Error::Damaged);
        }
        let mut attributes = Vec::new();
        self.add_attributes(&record, &mut attributes)?;
        if let Some(list) = attributes.iter().find(|it| it.kind == kind::LIST) {
            for other in self.other_records(ino, list)? {
                let result = self.record(other);
                let Ok(record) = result else {
                    if is_partial {
                        break;
                    }
                    return Err(Error::Damaged);
                };
                if number(&record, 32, 8)? & RECORD != ino {
                    return Err(Error::Damaged);
                }
                self.add_attributes(&record, &mut attributes)?;
            }
        }
        let mut node = Node {
            is_directory: flags & IS_DIRECTORY != 0,
            links: 0,
            notes: 0,
            times: [0; 3],
            link: None,
            attributes,
        };
        for attribute in &node.attributes {
            match (attribute.kind, &attribute.body) {
                (kind::INFORMATION, Body::Here(bytes)) => {
                    // When it was changed, when something about it was, and when it was read
                    for (time, at) in node.times.iter_mut().zip([8, 16, 24]) {
                        *time = self::time(number(bytes, at, 8)?);
                    }
                    node.notes = number(bytes, 32, 4)?;
                }
                (kind::NAME, Body::Here(bytes)) => {
                    const FOR_OLD_PROGRAMS: u64 = 2;
                    node.links += u32::from(number(bytes, 65, 1)? != FOR_OLD_PROGRAMS);
                }
                (kind::LINK, _) => {
                    let mut bytes = buffer(attribute.size().min(16 << 10) as usize)?;
                    self.read_attribute(ino, attribute, 0, &mut bytes, true)?;
                    node.link = Some((number(&bytes, 0, 4)?, bytes));
                }
                _ => {}
            }
        }
        Ok(node)
    }

    /// Records with more attributes of a file, in the order in which they are listed.
    fn other_records(&self, ino: Ino, list: &Attribute) -> Result<Vec<Ino>> {
        let mut bytes = buffer(list.size().min(1 << 24) as usize)?;
        self.read_attribute(ino, list, 0, &mut bytes, true)?;
        let mut records = Vec::new();
        let mut known = alloc::collections::BTreeSet::new();
        let mut at = 0;
        while at + 26 <= bytes.len() {
            let len = number(&bytes, at + 4, 2)? as usize;
            if len < 26 {
                return Err(Error::Damaged);
            }
            let record = number(&bytes, at + 16, 8)? & RECORD;
            if record != ino && known.insert(record) {
                records.push(record);
            }
            at += len;
        }
        Ok(records)
    }

    // Contents

    /// The run with a cluster of a file, and how many follow from there.
    fn find_run(runs: &[Run], cluster: u64) -> (Option<u64>, u64) {
        let index = runs.partition_point(|run| run.from <= cluster);
        let run = index.checked_sub(1).map(|index| runs[index]);
        match run {
            Some(run) if cluster - run.from < run.count => {
                let past = cluster - run.from;
                (run.cluster.map(|start| start + past), run.count - past)
            }
            _ => (None, u64::MAX),
        }
    }

    fn read_attribute(
        &self,
        ino: Ino,
        attribute: &Attribute,
        offset: u64,
        output: &mut [u8],
        keeps: bool,
    ) -> Result<usize> {
        let len = attribute.size().saturating_sub(offset);
        let len = len.min(output.len() as u64) as usize;
        let output = &mut output[..len];
        if output.is_empty() {
            return Ok(0);
        }
        if attribute.is_encrypted {
            return Err(Error::Unsupported);
        }
        let (runs, written) = match &attribute.body {
            Body::Here(bytes) => {
                output.copy_from_slice(&bytes[offset as usize..][..len]);
                return Ok(len);
            }
            Body::Runs { runs, written, .. } => (runs, *written),
        };
        // Nothing was written behind this.
        let real = written.saturating_sub(offset).min(len as u64) as usize;
        output[real..].fill(0);
        let mut done = 0;
        while done < real {
            let at = offset + done as u64;
            if attribute.unit != 0 {
                let unit_bytes = attribute.unit * self.cluster_bytes;
                let unit = self.unpack(ino, runs, attribute.unit, at / unit_bytes)?;
                let start = (at % unit_bytes) as usize;
                let count = (unit.len() - start).min(real - done);
                output[done..done + count].copy_from_slice(&unit[start..start + count]);
                done += count;
                continue;
            }
            let (cluster, start) = (at / self.cluster_bytes, at % self.cluster_bytes);
            let (place, count) = Self::find_run(runs, cluster);
            let most = count.saturating_mul(self.cluster_bytes) - start;
            let count = most.min((real - done) as u64) as usize;
            let output = &mut output[done..done + count];
            match place {
                None => output.fill(0),
                Some(place) if keeps => {
                    self.store
                        .read_kept(place * self.cluster_bytes + start, output)?;
                }
                Some(place) => self
                    .store
                    .read(place * self.cluster_bytes + start, output)?,
            }
            done += count;
        }
        Ok(len)
    }

    /// Reads some clusters that were compressed together. They take fewer on the disk then, and
    /// the rest of them is missing.
    fn unpack(&self, ino: Ino, runs: &[Run], unit: u64, index: u64) -> Result<Arc<Vec<u8>>> {
        if let Some((known, at, bytes)) = &*self.unpacked.borrow()
            && (*known, *at) == (ino, index)
        {
            return Ok(Arc::clone(bytes));
        }
        let len = (unit * self.cluster_bytes) as usize;
        if len > 1 << 20 {
            return Err(Error::Unsupported);
        }
        let mut packed = Vec::new();
        let mut cluster = index * unit;
        let end = cluster + unit;
        while cluster < end {
            let (place, count) = Self::find_run(runs, cluster);
            let count = count.min(end - cluster);
            let Some(place) = place else {
                break;
            };
            let start = packed.len();
            packed.resize(start + (count * self.cluster_bytes) as usize, 0);
            self.store
                .read(place * self.cluster_bytes, &mut packed[start..])?;
            cluster += count;
        }
        let bytes = match packed.len() {
            0 => buffer(len)?,
            size if size == len => packed,
            _ => lznt1::decompress(&packed, len)?,
        };
        let bytes = Arc::new(bytes);
        *self.unpacked.borrow_mut() = Some((ino, index, Arc::clone(&bytes)));
        Ok(bytes)
    }

    // Directories

    /// Goes through the entries of one part of a directory. The header says where they are.
    fn visit_entries(&self, bytes: &[u8], header: usize, visit: Visit) -> Result<ControlFlow<()>> {
        const IS_LAST: u64 = 2;
        const NAME: usize = 16;
        let mut at = header + number(bytes, header, 4)? as usize;
        let end = header + number(bytes, header + 4, 4)? as usize;
        while at + NAME <= end {
            let entry = part(bytes, at, NAME)?;
            let len = number(entry, 8, 2)? as usize;
            if number(entry, 12, 2)? & IS_LAST != 0 {
                break;
            }
            let entry = part(bytes, at, len)?;
            if len < NAME + 66 {
                return Err(Error::Damaged);
            }
            at += len;
            let ino = number(entry, 0, 8)? & RECORD;
            let name = &entry[NAME..];
            let notes = number(name, 56, 4)?;
            let is_for_old_programs = number(name, 65, 1)? == 2;
            let name_len = number(name, 64, 1)? as usize * 2;
            let link = number(name, 60, 4)?;
            let name = text(part(name, 66, name_len)?);
            if is_for_old_programs || ino < FIRST_FILE || !is_name(&name) {
                continue;
            }
            let kind = match notes & note::DIRECTORY {
                _ if notes & note::HAS_LINK != 0 => match link {
                    link::SYMLINK | link::JUNCTION | link::LINUX => Kind::Symlink,
                    // Not everybody writes that here.
                    _ => self.node(ino).map_or(Kind::File, |node| node.kind()),
                },
                0 => Kind::File,
                _ => Kind::Directory,
            };
            if visit(&name, ino, kind).is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn contents(&self, node: &Node) -> Result<()> {
        // What only looks like a file with zeros
        let is_compact = matches!(node.link, Some((link::COMPACT, _)));
        match is_compact || node.notes & note::IS_AWAY != 0 {
            true => Err(Error::Unsupported),
            false => Ok(()),
        }
    }
}

impl Reader for Ntfs {
    fn root(&self) -> Ino {
        ROOT
    }

    fn stats(&self) -> Stats {
        self.stats
    }

    fn label(&self) -> Result<String> {
        Ok(self.label.clone())
    }

    fn was_in_use(&self) -> bool {
        self.was_in_use
    }

    fn info(&self, ino: Ino) -> Result<Info> {
        let node = self.node(ino)?;
        let kind = node.kind();
        let data = match kind {
            Kind::Directory => node.find(kind::INDEX_BLOCKS, NAMES),
            _ => node.find(kind::DATA, ""),
        };
        let size = match kind {
            Kind::Symlink => self.read_link(ino)?.len() as u64,
            _ => data.map_or(0, Attribute::size),
        };
        let room = match data.map(|it| &it.body) {
            Some(Body::Runs { room, .. }) => *room,
            _ => 0,
        };
        let [modified, changed, accessed] = node.times;
        Ok(Info {
            ino,
            kind,
            owner: None,
            is_read_only: node.notes & note::READ_ONLY != 0,
            size,
            room,
            links: node.links.max(1),
            accessed,
            modified,
            changed,
        })
    }

    fn visit(&self, directory: Ino, visit: Visit) -> Result<()> {
        const HEADER: usize = 24;
        let node = self.node(directory)?;
        if node.kind() != Kind::Directory {
            return Err(Error::NotDirectory);
        }
        let first = node.find(kind::INDEX, NAMES).ok_or(Error::Damaged)?;
        let Body::Here(bytes) = &first.body else {
            return Err(Error::Damaged);
        };
        if self.visit_entries(bytes, 16, visit)?.is_break() {
            return Ok(());
        }
        // Larger directories have the rest in blocks, and bits say which of them are used.
        let Some(blocks) = node.find(kind::INDEX_BLOCKS, NAMES) else {
            return Ok(());
        };
        let block_bytes = number(bytes, 8, 4)?;
        if !block_bytes.is_power_of_two() || !(512..=65536).contains(&block_bytes) {
            return Err(Error::Damaged);
        }
        let used = node.find(kind::BITMAP, NAMES).ok_or(Error::Damaged)?;
        let mut bits = buffer(used.size().min(1 << 24) as usize)?;
        self.read_attribute(directory, used, 0, &mut bits, true)?;
        let mut block = buffer(block_bytes as usize)?;
        let count = (blocks.size() / block_bytes).min(bits.len() as u64 * 8);
        for index in 0..count {
            if bits[(index / 8) as usize] >> (index % 8) & 1 == 0 {
                continue;
            }
            self.read_attribute(directory, blocks, index * block_bytes, &mut block, true)?;
            check_sectors(&mut block, b"INDX")?;
            if self.visit_entries(&block, HEADER, visit)?.is_break() {
                break;
            }
        }
        Ok(())
    }

    fn parent(&self, directory: Ino) -> Result<Ino> {
        let node = self.node(directory)?;
        if node.kind() != Kind::Directory {
            return Err(Error::NotDirectory);
        }
        // Each name says where it is, and a directory is only in one place.
        let mut attributes = node.attributes.iter();
        match attributes
            .find(|it| it.kind == kind::NAME)
            .map(|it| &it.body)
        {
            Some(Body::Here(bytes)) => Ok(number(bytes, 0, 8)? & RECORD),
            _ => Err(Error::Damaged),
        }
    }

    fn read(&self, ino: Ino, offset: u64, output: &mut [u8]) -> Result<usize> {
        let node = self.node(ino)?;
        if node.is_directory {
            return Err(Error::IsDirectory);
        }
        self.contents(&node)?;
        match node.find(kind::DATA, "") {
            Some(data) => self.read_attribute(ino, data, offset, output, false),
            None => Ok(0),
        }
    }

    /// A link that is relative works here, too. Others begin with the letter of a disk.
    fn read_link(&self, ino: Ino) -> Result<Vec<u8>> {
        let node = self.node(ino)?;
        let (names, bytes) = match &node.link {
            Some((link::SYMLINK, bytes)) => (20, bytes),
            Some((link::JUNCTION, bytes)) => (16, bytes),
            Some((link::LINUX, bytes)) => {
                let len = number(bytes, 4, 2)? as usize;
                let text = part(bytes, 12, len.saturating_sub(4))?;
                return Ok(text.to_vec());
            }
            _ => return Err(Error::Unsupported),
        };
        let name = |at: usize| -> Result<String> {
            let (start, len) = (number(bytes, at, 2)?, number(bytes, at + 2, 2)?);
            Ok(text(part(bytes, names + start as usize, len as usize)?))
        };
        // One for programs, and one for people, which can be missing
        let shown = Some(name(12)?).filter(|shown| !shown.is_empty());
        let path = shown.map_or_else(|| name(8), Ok)?;
        let path = path.strip_prefix(r"\??\").unwrap_or(&path);
        Ok(path.replace('\\', "/").into_bytes())
    }

    fn extent(&self, ino: Ino, offset: u64) -> Result<(bool, u64)> {
        let node = self.node(ino)?;
        let data = node.find(kind::DATA, "").filter(|data| data.unit == 0);
        let Some(Body::Runs { runs, .. }) = data.map(|data| &data.body) else {
            return Ok((true, u64::MAX));
        };
        let (cluster, start) = (offset / self.cluster_bytes, offset % self.cluster_bytes);
        let (place, count) = Self::find_run(runs, cluster);
        let end = count.saturating_mul(self.cluster_bytes) - start;
        Ok((place.is_some(), offset.saturating_add(end)))
    }
}
