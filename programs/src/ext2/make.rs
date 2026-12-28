//! Makes empty volumes with ext2, or with ext3, which also has a journal.

use std::io;

use super::{
    COMPAT_JOURNAL, DESCRIPTOR, DIRECT, Disk, FIRST, INCOMPAT_FILETYPE, JOURNAL, MAGIC,
    RO_COMPAT_LARGE, RO_COMPAT_SPARSE, ROOT, START, SUPERBLOCK, Shape, now, put,
};

/// How much of the volume the journal gets, in these bounds, in blocks.
const JOURNAL_SHARE: u32 = 64;
const JOURNAL_BLOCKS: (u32, u32) = (1024, 32_768);
/// The first block of a journal says what it is.
const JOURNAL_MAGIC: u32 = 0xc03b_3998;
const DIRECTORY: u32 = 0o040_000;
const FILE: u32 = 0o100_000;

#[derive(Clone, Debug, Default)]
pub struct Wanted {
    pub block: Option<usize>,
    pub bytes_per_inode: Option<u32>,
    pub label: String,
    pub uuid: [u8; 16],
    pub has_journal: bool,
    /// The part of the volume that only root may fill, in percent.
    pub reserved: u32,
    /// The numbers of the user and the group that the first directory belongs to.
    pub owner: (u32, u32),
}

struct Maker<'a> {
    disk: &'a Disk,
    owner: (u32, u32),
    shape: Shape,
    /// A bit for each block from the first one.
    used: Vec<u8>,
    next: u32,
    /// Where the inodes of each group are.
    tables: Vec<u32>,
}

fn wrong(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, text)
}

/// How many blocks a group has for itself: copies, bitmaps, and the table of inodes.
fn overhead(shape: &Shape, group: u32) -> u32 {
    let copies = if shape.has_copy(group) {
        1 + shape.descriptor_blocks()
    } else {
        0
    };
    copies + 2 + shape.table_blocks()
}

fn shape(len: u64, wanted: &Wanted) -> io::Result<Shape> {
    const SMALL: u64 = 16 << 20;
    let block = wanted
        .block
        .unwrap_or(if len < SMALL { 1024 } else { 4096 });
    if !matches!(block, 1024 | 2048 | 4096) {
        return Err(wrong("the block size must be 1024, 2048, or 4096"));
    }
    let blocks = u32::try_from(len / block as u64).map_err(|_| wrong("the volume is too large"))?;
    let per_inode = wanted.bytes_per_inode.unwrap_or(16_384).max(block as u32);
    let mut shape = Shape {
        block,
        blocks,
        inodes: 0,
        first: u32::from(block == 1024),
        blocks_per_group: block as u32 * 8,
        inodes_per_group: 0,
        inode: 256,
        is_sparse: true,
    };
    if blocks < 64 {
        return Err(wrong("the volume is too small"));
    }
    loop {
        let groups = shape.groups();
        let inodes = (u64::from(shape.blocks) * block as u64 / u64::from(per_inode)).max(16);
        let per_block = (block / shape.inode) as u64;
        // Whole blocks of the table, and whole bytes of the bitmap.
        let each = inodes
            .div_ceil(u64::from(groups))
            .next_multiple_of(per_block.max(8));
        shape.inodes_per_group = each.min(u64::from(shape.blocks_per_group)) as u32;
        shape.inodes = shape.inodes_per_group * groups;
        // A last group without room for more than its own tables is left out.
        let last = groups - 1;
        if last == 0 || shape.blocks_in(last) >= overhead(&shape, last) + 50 {
            break;
        }
        shape.blocks = shape.group_start(last);
    }
    let own = overhead(&shape, 0) + 16;
    match shape.blocks_in(0) > own {
        true => Ok(shape),
        false => Err(wrong("the volume is too small")),
    }
}

/// Makes a volume that fills the disk. All that was there is lost.
pub fn make(disk: &Disk, wanted: &Wanted) -> io::Result<Shape> {
    const BEFORE: u64 = 68 * 1024;
    let shape = shape(disk.len, wanted)?;
    let mut maker = Maker {
        disk,
        owner: wanted.owner,
        shape,
        used: vec![0; (shape.blocks - shape.first).div_ceil(8) as usize],
        next: shape.first,
        tables: (0..shape.groups())
            .map(|group| shape.group_start(group) + overhead(&shape, group) - shape.table_blocks())
            .collect(),
    };
    // No other kind of volume may be found here afterwards.
    disk.write(0, &vec![0; BEFORE.min(disk.len) as usize])?;
    let nothing = vec![0; shape.table_blocks() as usize * shape.block];
    for group in 0..shape.groups() {
        let start = shape.group_start(group);
        (start..start + overhead(&shape, group)).for_each(|block| maker.mark(block));
        disk.write(maker.place(maker.tables[group as usize]), &nothing)?;
    }
    maker.fill(wanted)?;
    disk.file.sync_all()?;
    Ok(shape)
}

/// Gives a volume a new journal instead of a damaged one, and says whether there was room. The
/// lists of what is free have to be made anew afterwards.
pub fn add_journal(
    disk: &Disk,
    shape: Shape,
    is_used: impl Fn(u32) -> bool,
    tables: Vec<u32>,
    uuid: [u8; 16],
) -> io::Result<bool> {
    let mut maker = Maker {
        disk,
        owner: (0, 0),
        shape,
        used: vec![0; (shape.blocks - shape.first).div_ceil(8) as usize],
        next: shape.first,
        tables,
    };
    (shape.first..shape.blocks)
        .filter(|block| is_used(*block))
        .for_each(|block| maker.mark(block));
    match maker.write_journal(uuid) {
        Err(err) if err.kind() == io::ErrorKind::InvalidInput => Ok(false),
        other => other.map(|()| true),
    }
}

impl Maker<'_> {
    fn place(&self, block: u32) -> u64 {
        u64::from(block) * self.shape.block as u64
    }

    fn is_used(&self, block: u32) -> bool {
        let bit = block - self.shape.first;
        self.used[bit as usize / 8] >> (bit % 8) & 1 != 0
    }

    fn mark(&mut self, block: u32) {
        let bit = block - self.shape.first;
        self.used[bit as usize / 8] |= 1 << (bit % 8);
    }

    fn take(&mut self) -> io::Result<u32> {
        let block = (self.next..self.shape.blocks).find(|block| !self.is_used(*block));
        let block = block.ok_or_else(|| wrong("the volume is too small"))?;
        self.next = block + 1;
        self.mark(block);
        Ok(block)
    }

    fn write_inode(&self, number: u32, inode: &[u8]) -> io::Result<()> {
        let (group, index) = (
            (number - 1) / self.shape.inodes_per_group,
            (number - 1) % self.shape.inodes_per_group,
        );
        let table = self.place(self.tables[group as usize]);
        self.disk
            .write(table + u64::from(index) * self.shape.inode as u64, inode)
    }

    /// Writes a file whose first blocks are given. The rest of it is zeros.
    fn write_file(
        &mut self,
        number: u32,
        mode: u32,
        links: u32,
        start: &[u8],
        count: u32,
    ) -> io::Result<()> {
        let size = self.shape.block;
        let mut inode = vec![0; self.shape.inode];
        let mut taken = 0;
        let mut pointers = Vec::new();
        for index in 0..count as usize {
            let block = self.take()?;
            let mut data = vec![0; size];
            if let Some(part) = start.get(index * size..) {
                let len = part.len().min(size);
                data[..len].copy_from_slice(&part[..len]);
            }
            self.disk.write(self.place(block), &data)?;
            pointers.push(block);
            taken += 1;
        }
        let mut rest = pointers.split_off(pointers.len().min(DIRECT));
        for (index, block) in pointers.iter().enumerate() {
            put(&mut inode, 40 + index * 4, 4, *block);
        }
        // Blocks with pointers, and such to those. A journal never needs a third level.
        let each = size / 4;
        let mut write_pointers = |maker: &mut Self, pointers: &[u32]| -> io::Result<u32> {
            let mut data = vec![0; size];
            for (index, block) in pointers.iter().enumerate() {
                put(&mut data, index * 4, 4, *block);
            }
            let block = maker.take()?;
            maker.disk.write(maker.place(block), &data)?;
            taken += 1;
            Ok(block)
        };
        if !rest.is_empty() {
            let more = rest.split_off(rest.len().min(each));
            let block = write_pointers(self, &rest)?;
            put(&mut inode, 40 + DIRECT * 4, 4, block);
            if !more.is_empty() {
                let parts: io::Result<Vec<u32>> = more
                    .chunks(each)
                    .map(|part| write_pointers(self, part))
                    .collect();
                let block = write_pointers(self, &parts?)?;
                put(&mut inode, 40 + (DIRECT + 1) * 4, 4, block);
            }
        }
        put(&mut inode, 0, 2, mode);
        put(&mut inode, 4, 4, count * size as u32);
        for at in [8, 12, 16] {
            put(&mut inode, at, 4, now());
        }
        put(&mut inode, 26, 2, links);
        if number == ROOT {
            let (user, group) = self.owner;
            for (at, half) in [(2, user), (24, group), (120, user >> 16), (122, group >> 16)] {
                put(&mut inode, at, 2, half & 0xffff);
            }
        }
        put(&mut inode, 28, 4, taken * (size as u32 / 512));
        // The size of the fields that inodes with 128 bytes do not have.
        put(&mut inode, 128, 2, 32);
        self.write_inode(number, &inode)
    }

    /// The contents of a directory with these entries.
    fn directory(&self, entries: &[(u32, &str)], blocks: usize) -> Vec<u8> {
        const IS_DIRECTORY: u8 = 2;
        let size = self.shape.block;
        let mut data = vec![0; size * blocks];
        let mut at = 0;
        for (index, (inode, name)) in entries.iter().enumerate() {
            let is_last = index + 1 == entries.len();
            let len = match is_last {
                true => size - at,
                false => (8 + name.len()).next_multiple_of(4),
            };
            put(&mut data, at, 4, *inode);
            put(&mut data, at + 4, 2, len as u32);
            data[at + 6] = name.len() as u8;
            data[at + 7] = IS_DIRECTORY;
            data[at + 8..][..name.len()].copy_from_slice(name.as_bytes());
            at += len;
        }
        // The others are one empty entry each.
        for block in 1..blocks {
            put(&mut data, block * size + 4, 2, size as u32);
        }
        data
    }

    fn write_journal(&mut self, uuid: [u8; 16]) -> io::Result<()> {
        let (least, most) = JOURNAL_BLOCKS;
        let blocks = (self.shape.blocks / JOURNAL_SHARE).clamp(least, most);
        let has_room = (self.next..self.shape.blocks)
            .filter(|block| !self.is_used(*block))
            .nth(blocks as usize + blocks as usize / 64)
            .is_some();
        if blocks > self.shape.blocks / 2 || !has_room {
            return Err(wrong("the volume is too small for a journal"));
        }
        let start = self.journal(blocks, uuid);
        self.write_file(JOURNAL, FILE | 0o600, 1, &start, blocks)
    }

    fn journal(&self, blocks: u32, uuid: [u8; 16]) -> Vec<u8> {
        const SUPERBLOCK_2: u32 = 4;
        let mut data = vec![0; self.shape.block];
        let fields = [
            (0, JOURNAL_MAGIC),
            (4, SUPERBLOCK_2),
            (12, self.shape.block as u32),
            (16, blocks),
            // The first block of the log, and the first number of a transaction. It is empty.
            (20, 1),
            (24, 1),
            (64, 1),
        ];
        for (at, value) in fields {
            data[at..at + 4].copy_from_slice(&value.to_be_bytes());
        }
        data[48..64].copy_from_slice(&uuid);
        data
    }

    fn fill(&mut self, wanted: &Wanted) -> io::Result<()> {
        /// Enough for the names of files that a check finds without one.
        const LOST_BYTES: usize = 16 * 1024;
        let shape = self.shape;
        let root = self.directory(&[(ROOT, "."), (ROOT, ".."), (FIRST, "lost+found")], 1);
        self.write_file(ROOT, DIRECTORY | 0o755, 3, &root, 1)?;
        let blocks = LOST_BYTES / shape.block;
        let lost = self.directory(&[(FIRST, "."), (ROOT, "..")], blocks);
        self.write_file(FIRST, DIRECTORY | 0o700, 2, &lost, blocks as u32)?;
        if wanted.has_journal {
            self.write_journal(wanted.uuid)?;
        }
        self.write_groups(wanted)
    }

    fn write_groups(&self, wanted: &Wanted) -> io::Result<()> {
        let shape = self.shape;
        let mut descriptors = vec![0; shape.descriptor_blocks() as usize * shape.block];
        let mut free = [0; 2];
        for group in 0..shape.groups() {
            let mut bitmaps = vec![0xff; 2 * shape.block];
            let (blocks, inodes) = bitmaps.split_at_mut(shape.block);
            // What a bitmap has more than its group counts as used.
            let mut clear = |bitmap: &mut [u8], bit: u32, kind: usize| {
                bitmap[bit as usize / 8] &= !(1 << (bit % 8));
                free[kind] += 1;
            };
            let start = shape.group_start(group);
            let mut own = [0; 2];
            for bit in (0..shape.blocks_in(group)).filter(|bit| !self.is_used(start + bit)) {
                clear(blocks, bit, 0);
                own[0] += 1;
            }
            let first = if group == 0 { FIRST } else { 0 };
            for bit in first..shape.inodes_per_group {
                clear(inodes, bit, 1);
                own[1] += 1;
            }
            let place = self.tables[group as usize] - 2;
            self.disk.write(self.place(place), &bitmaps)?;
            let entry = &mut descriptors[group as usize * DESCRIPTOR..];
            for (at, value) in [(0, place), (4, place + 1), (8, place + 2)] {
                put(entry, at, 4, value);
            }
            put(entry, 12, 2, own[0]);
            put(entry, 14, 2, own[1]);
            put(entry, 16, 2, if group == 0 { 2 } else { 0 });
        }
        let superblock = superblock(&shape, wanted, free);
        for group in (0..shape.groups()).filter(|group| shape.has_copy(*group)) {
            let mut copy = superblock.clone();
            put(&mut copy, 90, 2, group);
            let start = self.place(shape.group_start(group));
            let place = if group == 0 { START } else { start };
            self.disk.write(place, &copy)?;
            self.disk.write(start + shape.block as u64, &descriptors)?;
        }
        Ok(())
    }
}

fn superblock(shape: &Shape, wanted: &Wanted, free: [u32; 2]) -> Vec<u8> {
    let mut data = vec![0; SUPERBLOCK];
    let reserved = u64::from(shape.blocks) * u64::from(wanted.reserved.min(50)) / 100;
    let journal = if wanted.has_journal {
        COMPAT_JOURNAL
    } else {
        0
    };
    for (at, len, value) in [
        (0, 4, shape.inodes),
        (4, 4, shape.blocks),
        (8, 4, reserved as u32),
        (12, 4, free[0]),
        (16, 4, free[1]),
        (20, 4, shape.first),
        (24, 4, shape.block.trailing_zeros() - 10),
        (28, 4, shape.block.trailing_zeros() - 10),
        (32, 4, shape.blocks_per_group),
        (36, 4, shape.blocks_per_group),
        (40, 4, shape.inodes_per_group),
        (48, 4, now()),
        // Never checked because of a number of mounts.
        (54, 2, 0xffff),
        (56, 2, u32::from(MAGIC)),
        // Complete, and errors do not stop it.
        (58, 2, 1),
        (60, 2, 1),
        (64, 4, now()),
        (76, 4, 1),
        (84, 4, FIRST),
        (88, 2, shape.inode as u32),
        (92, 4, journal),
        (96, 4, INCOMPAT_FILETYPE),
        (100, 4, RO_COMPAT_SPARSE | RO_COMPAT_LARGE),
        (224, 4, if wanted.has_journal { JOURNAL } else { 0 }),
        (348, 2, 32),
        (350, 2, 32),
    ] {
        put(&mut data, at, len, value);
    }
    data[104..120].copy_from_slice(&wanted.uuid);
    let label = wanted.label.as_bytes();
    data[120..][..label.len().min(16)].copy_from_slice(&label[..label.len().min(16)]);
    data
}
