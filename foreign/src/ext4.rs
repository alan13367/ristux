//! ext4, and also ext2 and ext3 with things that the own driver for them does not know.
//!
//! <https://www.kernel.org/doc/html/latest/filesystems/ext4/> describes all of it.

use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use core::{cell::RefCell, ops::ControlFlow};

use crate::{
    Error, Info, Ino, Kind, Owner, Reader, Result, Stats, Visit, buffer, is_name,
    journal::{Copies, Journal},
    number, part,
    store::Store,
};

const ROOT: Ino = 2;
const SUPERBLOCK: u64 = 1024;
const MAGIC: u64 = 0xef53;
/// The place for the map of a file, or for a short link.
const MAP: core::ops::Range<usize> = 40..100;

mod compat {
    pub const SPARSE_SUPER_2: u64 = 0x200;
}
mod incompat {
    pub const FILE_TYPE: u64 = 0x2;
    pub const RECOVER: u64 = 0x4;
    pub const META_BG: u64 = 0x10;
    pub const EXTENTS: u64 = 0x40;
    pub const LARGE: u64 = 0x80;
    pub const MMP: u64 = 0x100;
    pub const FLEX_BG: u64 = 0x200;
    pub const EA_INODE: u64 = 0x400;
    pub const CHECKSUM_SEED: u64 = 0x2000;
    pub const LARGE_DIRECTORIES: u64 = 0x4000;
    pub const INLINE_DATA: u64 = 0x8000;
    pub const ENCRYPTED: u64 = 0x1_0000;
    pub const CASE_FOLD: u64 = 0x2_0000;
    pub const KNOWN: u64 = FILE_TYPE
        | RECOVER
        | META_BG
        | EXTENTS
        | LARGE
        | MMP
        | FLEX_BG
        | EA_INODE
        | CHECKSUM_SEED
        | LARGE_DIRECTORIES
        | INLINE_DATA
        | ENCRYPTED
        | CASE_FOLD;
}
const SPARSE_SUPER: u64 = 1;

mod flag {
    pub const ENCRYPTED: u64 = 0x800;
    pub const HUGE: u64 = 0x4_0000;
    pub const EXTENTS: u64 = 0x8_0000;
    pub const INLINE: u64 = 0x1000_0000;
}

const MOST_NODES: usize = 1024;

/// A file.
struct Node {
    bytes: Vec<u8>,
    kind: Kind,
    flags: u64,
    size: u64,
    /// The contents, if they are in the node itself.
    inline: Option<Inline>,
}

struct Inline {
    /// The first 60 bytes are in the place for the map, and the rest is an attribute.
    first: Vec<u8>,
    rest: Vec<u8>,
}

/// Blocks of a file that follow each other: where they are, unless they are missing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Run {
    block: Option<u64>,
    count: u64,
}

pub struct Ext4 {
    store: Store,
    block_bytes: u64,
    blocks: u64,
    first_block: u64,
    blocks_per_group: u64,
    inodes: u64,
    inodes_per_group: u64,
    inode_bytes: u64,
    descriptor_bytes: u64,
    compat: u64,
    incompat: u64,
    ro_compat: u64,
    first_meta_group: u64,
    backup_groups: [u64; 2],
    stats: Stats,
    label: String,
    /// Blocks whose newest contents are still in the journal.
    copies: Copies,
    nodes: RefCell<BTreeMap<Ino, Arc<Node>>>,
}

impl Ext4 {
    pub fn open(store: Store) -> Result<Self> {
        let mut block = [0; 1024];
        store
            .read(SUPERBLOCK, &mut block)
            .map_err(|err| match err {
                Error::Damaged => Error::Unknown,
                err => err,
            })?;
        let get = |at, len| number(&block, at, len);
        if get(56, 2)? != MAGIC {
            return Err(Error::Unknown);
        }
        let is_first = get(76, 4)? == 0;
        let incompat = get(96, 4)?;
        if incompat & !incompat::KNOWN != 0 {
            return Err(Error::Unsupported);
        }
        let is_large = incompat & incompat::LARGE != 0;
        let high = |at| if is_large { get(at, 4) } else { Ok(0) };
        let shift = get(24, 4)?;
        if shift > 6 {
            return Err(Error::Damaged);
        }
        let block_bytes = 1024 << shift;
        let blocks = get(4, 4)? | high(336)? << 32;
        let label = part(&block, 120, 16)?;
        let label = label.split(|byte| *byte == 0).next().unwrap_or_default();
        let mut volume = Self {
            block_bytes,
            blocks,
            first_block: get(20, 4)?,
            blocks_per_group: get(32, 4)?,
            inodes: get(0, 4)?,
            inodes_per_group: get(40, 4)?,
            inode_bytes: if is_first { 128 } else { get(88, 2)? },
            descriptor_bytes: if is_large { get(254, 2)? } else { 32 },
            compat: get(92, 4)?,
            incompat,
            ro_compat: get(100, 4)?,
            first_meta_group: get(260, 4)?,
            backup_groups: [get(588, 4)?, get(592, 4)?],
            stats: Stats {
                block_bytes,
                blocks,
                free: get(12, 4)? | high(344)? << 32,
                files: get(0, 4)?,
                files_free: get(16, 4)?,
            },
            label: String::from_utf8_lossy(label).into_owned(),
            copies: Copies::default(),
            nodes: RefCell::default(),
            store,
        };
        let is_right = volume.blocks_per_group != 0
            && volume.inodes_per_group != 0
            && (128..=block_bytes).contains(&volume.inode_bytes)
            && (32..=1024).contains(&volume.descriptor_bytes)
            && volume.first_block < blocks
            && blocks <= volume.store.len() / block_bytes;
        if !is_right {
            return Err(Error::Damaged);
        }
        if incompat & incompat::RECOVER != 0 {
            // A journal on another disk
            let ino = get(224, 4)?;
            if ino == 0 {
                return Err(Error::Unsupported);
            }
            volume.copies = volume.read_journal(ino)?;
            volume.nodes = RefCell::default();
        }
        Ok(volume)
    }

    /// Finds the changes that were saved in the journal, but not at their places yet.
    fn read_journal(&self, ino: Ino) -> Result<Copies> {
        let node = self.node(ino)?;
        // The places of its blocks, because the journal is needed by its blocks alone.
        let count = node.size / self.block_bytes;
        let place = |block: u64| match self.run(&node, block)?.block {
            Some(place) => Ok(place),
            None => Err(Error::Damaged),
        };
        let read = |block: u64, output: &mut [u8]| {
            self.store.read(place(block)? * self.block_bytes, output)
        };
        let journal = Journal::open(count, self.block_bytes, &read)?;
        journal.copies(&place)
    }

    /// Reads a part of a block, which is where the journal says, if it has a newer one.
    fn read_block(&self, block: u64, start: u64, output: &mut [u8], keeps: bool) -> Result<()> {
        if block >= self.blocks {
            return Err(Error::Damaged);
        }
        let (place, is_escaped) = self.copies.get(block).unwrap_or((block, false));
        let at = place * self.block_bytes + start;
        match keeps {
            true => self.store.read_kept(at, output)?,
            false => self.store.read(at, output)?,
        }
        if is_escaped {
            // The journal cannot have its own sign at the start of a block.
            let sign = crate::journal::MAGIC.to_be_bytes();
            let missing = sign.iter().skip(start as usize);
            for (to, from) in output.iter_mut().zip(missing) {
                *to = *from;
            }
        }
        Ok(())
    }

    // Groups and nodes

    fn has_superblock(&self, group: u64) -> bool {
        if self.compat & compat::SPARSE_SUPER_2 != 0 {
            return group == 0 || self.backup_groups.contains(&group);
        }
        if self.ro_compat & SPARSE_SUPER == 0 || group <= 1 {
            return true;
        }
        let is_power = |of: u64| {
            let mut power = of;
            while power < group {
                power *= of;
            }
            power == group
        };
        group % 2 == 1 && [3, 5, 7].into_iter().any(is_power)
    }

    /// The first block of the nodes of a group.
    fn table(&self, group: u64) -> Result<u64> {
        let per_block = self.block_bytes / self.descriptor_bytes;
        let (index, within) = (group / per_block, group % per_block);
        let is_apart = self.incompat & incompat::META_BG != 0 && index >= self.first_meta_group;
        let block = match is_apart {
            false => self.first_block + 1 + index,
            true => {
                let first = index * per_block;
                let start = self.first_block + first * self.blocks_per_group;
                start + u64::from(self.has_superblock(first))
            }
        };
        let mut descriptor = [0; 64];
        let len = self.descriptor_bytes.min(64) as usize;
        let place = within * self.descriptor_bytes;
        self.read_block(block, place, &mut descriptor[..len], true)?;
        Ok(number(&descriptor, 8, 4)? | number(&descriptor, 40, 4)? << 32)
    }

    fn node(&self, ino: Ino) -> Result<Arc<Node>> {
        if let Some(node) = self.nodes.borrow().get(&ino) {
            return Ok(Arc::clone(node));
        }
        if ino == 0 || ino > self.inodes {
            return Err(Error::Damaged);
        }
        let (group, index) = (
            (ino - 1) / self.inodes_per_group,
            (ino - 1) % self.inodes_per_group,
        );
        let place = index * self.inode_bytes;
        let block = self.table(group)?.checked_add(place / self.block_bytes);
        let mut bytes = buffer(self.inode_bytes as usize)?;
        self.read_block(
            block.ok_or(Error::Damaged)?,
            place % self.block_bytes,
            &mut bytes,
            true,
        )?;
        let node = Arc::new(self.parse(bytes)?);
        let mut nodes = self.nodes.borrow_mut();
        if nodes.len() >= MOST_NODES {
            nodes.clear();
        }
        nodes.insert(ino, Arc::clone(&node));
        Ok(node)
    }

    fn parse(&self, bytes: Vec<u8>) -> Result<Node> {
        let kind = match number(&bytes, 0, 2)? & 0o170000 {
            0o100000 => Kind::File,
            0o040000 => Kind::Directory,
            0o120000 => Kind::Symlink,
            0 => return Err(Error::Damaged),
            _ => Kind::Other,
        };
        let flags = number(&bytes, 32, 4)?;
        let size = number(&bytes, 4, 4)? | number(&bytes, 108, 4)? << 32;
        let inline = match flags & flag::INLINE {
            0 => None,
            _ => Some(Inline {
                first: bytes[MAP].to_vec(),
                rest: inline_rest(&bytes)?,
            }),
        };
        Ok(Node {
            bytes,
            kind,
            flags,
            size,
            inline,
        })
    }

    // Maps

    fn run(&self, node: &Node, block: u64) -> Result<Run> {
        match node.flags & flag::EXTENTS {
            0 => self.old_run(node, block),
            _ => self.extent_run(node, block),
        }
    }

    /// Looks into a tree of runs.
    fn extent_run(&self, node: &Node, block: u64) -> Result<Run> {
        const HEADER: usize = 12;
        const ENTRY: usize = 12;
        const MAGIC: u64 = 0xf30a;
        const MOST_LEVELS: u64 = 5;
        /// A longer run only has its place, and nothing was written there yet.
        const MOST: u64 = 32768;
        let mut table = node.bytes[MAP].to_vec();
        let mut level = None;
        // Where something else begins. All before is missing.
        let mut next = u64::MAX;
        loop {
            let (magic, count) = (number(&table, 0, 2)?, number(&table, 2, 2)? as usize);
            let depth = number(&table, 6, 2)?;
            let is_right = magic == MAGIC
                && depth <= MOST_LEVELS
                && level.is_none_or(|above: u64| depth + 1 == above);
            if !is_right {
                return Err(Error::Damaged);
            }
            level = Some(depth);
            let entries = part(&table, HEADER, count * ENTRY)?;
            let start = |index: usize| number(entries, index * ENTRY, 4);
            // The last one that does not begin behind it
            let (mut low, mut high) = (0, count);
            while low < high {
                let middle = (low + high) / 2;
                match start(middle)? <= block {
                    true => low = middle + 1,
                    false => high = middle,
                }
            }
            if low < count {
                next = next.min(start(low)?);
            }
            let hole = Run {
                block: None,
                count: next.saturating_sub(block).max(1),
            };
            let Some(index) = low.checked_sub(1) else {
                return Ok(hole);
            };
            let entry = part(entries, index * ENTRY, ENTRY)?;
            if depth > 0 {
                let place = number(entry, 4, 4)? | number(entry, 8, 2)? << 32;
                let mut below = buffer(self.block_bytes as usize)?;
                self.read_block(place, 0, &mut below, true)?;
                table = below;
                continue;
            }
            let (len, is_written) = match number(entry, 4, 2)? {
                len @ 0..=MOST => (len, true),
                len => (len - MOST, false),
            };
            let place = number(entry, 8, 4)? | number(entry, 6, 2)? << 32;
            let past = block - start(index)?;
            if past >= len {
                return Ok(hole);
            }
            return Ok(Run {
                block: is_written.then_some(place + past),
                count: len - past,
            });
        }
    }

    /// The map of ext2: the first blocks, and tables of others.
    fn old_run(&self, node: &Node, block: u64) -> Result<Run> {
        const DIRECT: u64 = 12;
        let per_table = self.block_bytes / 4;
        let map = &node.bytes[MAP];
        if block < DIRECT {
            return Self::pointers(map, block as usize, DIRECT as usize);
        }
        let mut left = block - DIRECT;
        let mut span = 1;
        for levels in 1..=3 {
            span *= per_table;
            if left >= span {
                left -= span;
                continue;
            }
            let mut table = number(map, (11 + levels) * 4, 4)?;
            loop {
                if table == 0 {
                    let count = span - left % span;
                    return Ok(Run { block: None, count });
                }
                let mut bytes = buffer(self.block_bytes as usize)?;
                self.read_block(table, 0, &mut bytes, true)?;
                span /= per_table;
                if span == 1 {
                    let index = (left % per_table) as usize;
                    return Self::pointers(&bytes, index, per_table as usize);
                }
                table = number(&bytes, (left / span) as usize * 4, 4)?;
                left %= span;
            }
        }
        Err(Error::Damaged)
    }

    /// How many blocks follow each other in a table, beginning with one of them.
    fn pointers(table: &[u8], index: usize, end: usize) -> Result<Run> {
        let first = number(table, index * 4, 4)?;
        let mut count = 1;
        while index + count < end {
            let wanted = if first == 0 { 0 } else { first + count as u64 };
            if number(table, (index + count) * 4, 4)? != wanted {
                break;
            }
            count += 1;
        }
        Ok(Run {
            block: (first != 0).then_some(first),
            count: count as u64,
        })
    }

    // Contents

    fn read_node(&self, node: &Node, offset: u64, output: &mut [u8], keeps: bool) -> Result<usize> {
        if node.flags & flag::ENCRYPTED != 0 {
            return Err(Error::Unsupported);
        }
        let len = node.size.saturating_sub(offset).min(output.len() as u64) as usize;
        let output = &mut output[..len];
        if let Some(inline) = &node.inline {
            let all = inline.first.iter().chain(&inline.rest);
            output.fill(0);
            for (to, from) in output.iter_mut().zip(all.skip(offset as usize)) {
                *to = *from;
            }
            return Ok(len);
        }
        let mut done = 0;
        while done < len {
            let at = offset + done as u64;
            let (block, start) = (at / self.block_bytes, at % self.block_bytes);
            let run = self.run(node, block)?;
            let most = run.count.saturating_mul(self.block_bytes) - start;
            let mut count = most.min((len - done) as u64) as usize;
            let Some(place) = run.block else {
                output[done..done + count].fill(0);
                done += count;
                continue;
            };
            if self.copies.is_empty() && !keeps {
                let end = place.checked_add(run.count).ok_or(Error::Damaged)?;
                if end > self.blocks {
                    return Err(Error::Damaged);
                }
                let place = place * self.block_bytes + start;
                self.store.read(place, &mut output[done..done + count])?;
            } else {
                // Each block can be somewhere else.
                count = count.min((self.block_bytes - start) as usize);
                self.read_block(place, start, &mut output[done..done + count], keeps)?;
            }
            done += count;
        }
        Ok(len)
    }

    /// Goes through the entries in one block of a directory.
    fn visit_entries(&self, bytes: &[u8], visit: Visit) -> Result<ControlFlow<()>> {
        const HEADER: usize = 8;
        let mut at = 0;
        while at + HEADER <= bytes.len() {
            let ino = number(bytes, at, 4)?;
            let len = match number(bytes, at + 4, 2)? as usize {
                // The largest blocks have no number for all of one.
                0 | 0xffff => bytes.len() - at,
                len => len,
            };
            if len < HEADER || len % 4 != 0 || at + len > bytes.len() {
                return Err(Error::Damaged);
            }
            let name_len = number(bytes, at + 6, 1)? as usize;
            let has_type = self.incompat & incompat::FILE_TYPE != 0;
            let kind = number(bytes, at + 7, 1)?;
            if ino != 0 && HEADER + name_len <= len {
                let name = part(bytes, at + HEADER, name_len)?;
                let name = String::from_utf8_lossy(name);
                let kind = match (has_type, kind) {
                    (true, 1) => Kind::File,
                    (true, 2) => Kind::Directory,
                    (true, 7) => Kind::Symlink,
                    (true, 3..=6) => Kind::Other,
                    _ => self.node(ino).map_or(Kind::File, |node| node.kind),
                };
                if is_name(&name) && visit(&name, ino, kind).is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
            at += len;
        }
        Ok(ControlFlow::Continue(()))
    }
}

/// The part of the contents that did not fit into the place for the map. It is one of the
/// attributes behind the node.
fn inline_rest(node: &[u8]) -> Result<Vec<u8>> {
    const MAGIC: u64 = 0xea02_0000;
    const SYSTEM: u64 = 7;
    const ENTRY: usize = 16;
    if node.len() <= 130 {
        return Ok(Vec::new());
    }
    let start = 128 + number(node, 128, 2)? as usize;
    if number(node, start, 4).unwrap_or(0) != MAGIC {
        return Ok(Vec::new());
    }
    let area = part(node, start + 4, node.len() - start - 4)?;
    let mut at = 0;
    while number(area, at, 4)? != 0 {
        let name_len = number(area, at, 1)? as usize;
        let name = part(area, at + ENTRY, name_len)?;
        if number(area, at + 1, 1)? == SYSTEM && name == b"data" {
            let place = number(area, at + 2, 2)? as usize;
            return Ok(part(area, place, number(area, at + 8, 4)? as usize)?.to_vec());
        }
        at += (ENTRY + name_len).next_multiple_of(4);
        if at + 4 > area.len() {
            break;
        }
    }
    Ok(Vec::new())
}

/// The time in nanoseconds. Later nodes have some more bits for it.
fn time(node: &[u8], at: usize, extra: usize) -> u64 {
    let seconds = number(node, at, 4).unwrap_or(0) as u32 as i32;
    let has_extra =
        node.len() > 130 && number(node, 128, 2).is_ok_and(|len| 128 + len as usize >= extra + 4);
    let more = match has_extra {
        true => number(node, extra, 4).unwrap_or(0),
        false => 0,
    };
    let seconds = i64::from(seconds) + ((more as i64 & 3) << 32);
    let nanos = seconds.max(0) as u64 * 1_000_000_000;
    nanos + (more >> 2)
}

impl Reader for Ext4 {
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
        self.incompat & incompat::RECOVER != 0
    }

    fn info(&self, ino: Ino) -> Result<Info> {
        let node = self.node(ino)?;
        let get = |at, len| number(&node.bytes, at, len);
        let sectors = get(28, 4)? | get(116, 2)? << 32;
        let unit = match node.flags & flag::HUGE {
            0 => 512,
            _ => self.block_bytes,
        };
        Ok(Info {
            ino,
            kind: node.kind,
            owner: Some(Owner {
                user: (get(2, 2)? | get(120, 2)? << 16) as u32,
                group: (get(24, 2)? | get(122, 2)? << 16) as u32,
                mode: get(0, 2)? as u16 & 0o7777,
            }),
            is_read_only: false,
            size: node.size,
            room: sectors.saturating_mul(unit),
            links: get(26, 2)? as u32,
            accessed: time(&node.bytes, 8, 140),
            modified: time(&node.bytes, 16, 136),
            changed: time(&node.bytes, 12, 132),
        })
    }

    fn visit(&self, directory: Ino, visit: Visit) -> Result<()> {
        let node = self.node(directory)?;
        if node.kind != Kind::Directory {
            return Err(Error::NotDirectory);
        }
        if let Some(inline) = &node.inline {
            // Before the first entry is the number of the directory above.
            if self.visit_entries(&inline.first[4..], visit)?.is_continue() {
                let _ = self.visit_entries(&inline.rest, visit)?;
            }
            return Ok(());
        }
        let mut bytes = buffer(self.block_bytes as usize)?;
        // Tables that make it faster to find a name look like blocks without names.
        for block in 0..node.size.min(self.stats.blocks * self.block_bytes) / self.block_bytes {
            self.read_node(&node, block * self.block_bytes, &mut bytes, true)?;
            if self.visit_entries(&bytes, visit)?.is_break() {
                break;
            }
        }
        Ok(())
    }

    fn parent(&self, directory: Ino) -> Result<Ino> {
        let node = self.node(directory)?;
        if node.kind != Kind::Directory {
            return Err(Error::NotDirectory);
        }
        if let Some(inline) = &node.inline {
            return number(&inline.first, 0, 4);
        }
        // The second entry of the first block, after `.`
        let mut bytes = buffer(self.block_bytes as usize)?;
        self.read_node(&node, 0, &mut bytes, true)?;
        let at = number(&bytes, 4, 2)? as usize;
        match (number(&bytes, at + 6, 1)?, part(&bytes, at + 8, 2)?) {
            (2, b"..") => number(&bytes, at, 4),
            _ => Err(Error::Damaged),
        }
    }

    fn read(&self, ino: Ino, offset: u64, output: &mut [u8]) -> Result<usize> {
        let node = self.node(ino)?;
        match node.kind {
            Kind::Directory => Err(Error::IsDirectory),
            Kind::Other => Err(Error::Unsupported),
            _ => self.read_node(&node, offset, output, false),
        }
    }

    fn read_link(&self, ino: Ino) -> Result<Vec<u8>> {
        let node = self.node(ino)?;
        if node.kind != Kind::Symlink {
            return Err(Error::Unsupported);
        }
        let len = node.size as usize;
        let is_short = len < MAP.len() && node.flags & (flag::EXTENTS | flag::INLINE) == 0;
        if is_short && node.flags & flag::ENCRYPTED == 0 {
            return Ok(node.bytes[MAP][..len].to_vec());
        }
        if node.size > 4096 {
            return Err(Error::Damaged);
        }
        let mut text = buffer(len)?;
        self.read_node(&node, 0, &mut text, false)?;
        Ok(text)
    }

    fn extent(&self, ino: Ino, offset: u64) -> Result<(bool, u64)> {
        let node = self.node(ino)?;
        if node.inline.is_some() {
            return Ok((true, u64::MAX));
        }
        let (block, start) = (offset / self.block_bytes, offset % self.block_bytes);
        let run = self.run(&node, block)?;
        let end = run.count.saturating_mul(self.block_bytes) - start;
        Ok((run.block.is_some(), offset.saturating_add(end)))
    }
}
