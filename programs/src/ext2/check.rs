//! Looks for damage on a volume with ext2 or ext3 that nobody uses, and repairs it.
//!
//! Each round looks at everything, and repairs what it finds. Repairs can uncover more, such as a
//! count that is wrong after a name was removed, so rounds go on until one finds nothing. Inodes are
//! believed first, then the names in directories, and the lists of what is free follow from both.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt, io,
};

use super::{
    COMPAT_JOURNAL, DESCRIPTOR, DIRECT, Disk, FIRST, INCOMPAT_FILETYPE, INCOMPAT_RECOVER, JOURNAL,
    POINTERS, RO_COMPAT_LARGE, RO_COMPAT_SPARSE, ROOT, START, SUPERBLOCK, Shape, get,
    journal::{self, Replay},
    make, now, put,
};

const ROUNDS: usize = 12;
/// More than this does not help anybody.
const MOST_LINES: usize = 200;
const COMPAT_IMAGIC: u32 = 2;
const COMPAT_RESIZE: u32 = 0x10;
const KNOWN_COMPAT: u32 = 0x3f;
/// The inode with the blocks that descriptors can grow into.
const RESIZE: u32 = 7;
const IS_CLEAN: u32 = 1;
/// The system has found that something is wrong.
const IS_DAMAGED: u32 = 2;
/// The directory has an index, which is wrong after blocks were changed. It works without it.
const FLAG_INDEX: u32 = 0x1000;
/// Flags of inodes that ext2 and ext3 know.
const KNOWN_FLAGS: u32 = 0x3_d0ff;
const ATTRIBUTES: u32 = 0xea02_0000;
const LOST: &[u8] = b"lost+found";

#[derive(Debug, Default)]
pub struct Report {
    /// One line for each problem.
    pub problems: Vec<String>,
    /// How many are not repaired.
    pub left: usize,
    pub files: u32,
    pub directories: u32,
    pub used: u32,
    pub blocks: u32,
}

#[derive(Debug)]
pub enum Failure {
    Io(io::Error),
    /// This is no such volume.
    Unknown,
    /// It has features that only ext4 has.
    Unsupported,
    Damaged(&'static str),
}

impl From<io::Error> for Failure {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => f.write_str(&crate::describe(err)),
            Self::Unknown => f.write_str("no volume with ext2 or ext3"),
            Self::Unsupported => f.write_str("it has features of ext4, which are not known here"),
            Self::Damaged(what) => write!(f, "too damaged to be repaired: {what}"),
        }
    }
}

type Result<T> = std::result::Result<T, Failure>;

/// A bit for each block.
struct Claims(Vec<u64>);

impl Claims {
    fn has(&self, block: u32) -> bool {
        self.0[block as usize / 64] >> (block % 64) & 1 != 0
    }

    fn add(&mut self, block: u32) {
        self.0[block as usize / 64] |= 1 << (block % 64);
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Kind {
    #[default]
    Free,
    File,
    Directory,
    Symlink,
    Character,
    Block,
    Fifo,
    Socket,
}

impl Kind {
    fn of(mode: u32) -> Option<Self> {
        Some(match mode >> 12 {
            1 => Self::Fifo,
            2 => Self::Character,
            4 => Self::Directory,
            6 => Self::Block,
            8 => Self::File,
            10 => Self::Symlink,
            12 => Self::Socket,
            _ => return None,
        })
    }

    /// The number that directories have for it.
    fn number(self) -> u8 {
        match self {
            Self::Free => 0,
            Self::File => 1,
            Self::Directory => 2,
            Self::Character => 3,
            Self::Block => 4,
            Self::Fifo => 5,
            Self::Socket => 6,
            Self::Symlink => 7,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Node {
    kind: Kind,
    links: u16,
    /// How many names lead there.
    found: u16,
    /// It takes no room, so nothing is lost without it.
    is_empty: bool,
}

#[derive(Default)]
struct Directory {
    blocks: Vec<u32>,
    parent: Option<u32>,
    /// What `..` says.
    above: u32,
}

/// A pointer to a block: where it is on the disk, and how many levels are below it.
#[derive(Clone, Copy)]
struct Pointer {
    place: u64,
    depth: u32,
    /// The number of the first block of the file below it.
    index: u64,
}

/// What an inode has.
#[derive(Default)]
struct Contents {
    /// Blocks with pointers count, too.
    count: u32,
    first: Option<u32>,
    /// The number of the last block in the file.
    last: Option<u64>,
    /// Only for directories: data blocks by their number, and pointers that lead nowhere.
    blocks: BTreeMap<u64, u32>,
    holes: Vec<Pointer>,
}

struct Round<'a> {
    disk: &'a Disk,
    shape: Shape,
    superblock: &'a [u8],
    descriptors: &'a [u8],
    repairs: bool,
    problems: Vec<String>,
    claims: Claims,
    /// Blocks that belong to the volume itself.
    own: Claims,
    nodes: Vec<Node>,
    directories: BTreeMap<u32, Directory>,
    /// Pointers to blocks that something else has already.
    twice: Vec<(u64, u32)>,
    /// Attributes can belong to several files.
    attributes: BTreeMap<u32, u32>,
    /// Pointers that directories need, because they cannot have holes.
    holes: Vec<(u32, Pointer)>,
    next: u32,
}

/// Checks everything. Without `repairs`, nothing is written.
pub fn check(disk: &Disk, repairs: bool) -> Result<Report> {
    let mut report = Report::default();
    let (mut superblock, shape) = read_superblock(disk, repairs, &mut report)?;
    check_superblock(disk, &shape, &mut superblock, repairs, &mut report)?;
    let mut descriptors = read_descriptors(disk, &shape, repairs, &mut report)?;
    let mut needs_journal = check_journal(
        disk,
        &shape,
        &mut descriptors,
        &mut superblock,
        repairs,
        &mut report,
    )?;
    if get(&superblock, 58, 2) & IS_DAMAGED != 0 {
        report
            .problems
            .push("the system has found damage before".to_owned());
    }
    if get(&superblock, 58, 2) & IS_CLEAN == 0 {
        report
            .problems
            .push("it was in use when the computer stopped".to_owned());
    }
    let start = report.problems.len();
    for number in 0..ROUNDS {
        superblock = match number {
            0 => superblock,
            // This one needs what the last one has written.
            _ => disk.read(START, SUPERBLOCK)?,
        };
        if number > 0 {
            let place = u64::from(shape.first + 1) * shape.block as u64;
            descriptors = disk.read(place, descriptors.len())?;
        }
        let mut round = Round::new(disk, shape, &superblock, &descriptors, repairs);
        round.run()?;
        let count = |kind| round.nodes.iter().filter(|node| node.kind == kind).count() as u32;
        report.directories = count(Kind::Directory);
        report.files = round.nodes[FIRST as usize..]
            .iter()
            .filter(|node| node.kind != Kind::Free)
            .count() as u32;
        report.used = (shape.first..shape.blocks)
            .filter(|block| round.claims.has(*block))
            .count() as u32;
        report.blocks = shape.blocks;
        if round.problems.is_empty() && needs_journal {
            needs_journal = false;
            if round.add_journal()? {
                // Its blocks are not in the lists yet, which is no damage.
                Round::renew(disk, shape, repairs)?;
                continue;
            }
            round.add("there is no room for a journal".to_owned());
            let room = MOST_LINES.saturating_sub(report.problems.len());
            report
                .problems
                .extend(round.problems.into_iter().take(room));
            break;
        }
        report.left = round.problems.len();
        let room = MOST_LINES.saturating_sub(report.problems.len());
        report
            .problems
            .extend(round.problems.into_iter().take(room));
        if report.left == 0 || !repairs {
            break;
        }
    }
    if !repairs {
        report.left += start;
    } else if report.left == 0 && !report.problems.is_empty() {
        put(&mut superblock, 58, 2, IS_CLEAN);
        put(&mut superblock, 52, 2, 0);
        put(&mut superblock, 64, 4, now());
        put(&mut superblock, 232, 4, 0);
        disk.write(START, &superblock)?;
        disk.file.sync_all()?;
    }
    Ok(report)
}

/// Whether a superblock has only features that this knows.
fn is_known(superblock: &[u8]) -> bool {
    let field = |at| get(superblock, at, 4);
    field(92) & !KNOWN_COMPAT == 0
        && field(96) & !(INCOMPAT_FILETYPE | INCOMPAT_RECOVER) == 0
        && field(100) & !(RO_COMPAT_SPARSE | RO_COMPAT_LARGE) == 0
}

/// Takes one of the copies if the first superblock is damaged.
fn read_superblock(disk: &Disk, repairs: bool, report: &mut Report) -> Result<(Vec<u8>, Shape)> {
    if disk.len < START + SUPERBLOCK as u64 {
        return Err(Failure::Unknown);
    }
    let first = disk.read(START, SUPERBLOCK)?;
    let shape = Shape::read(&first, disk.len);
    if let Some(shape) = shape.filter(|_| is_known(&first)) {
        return Ok((first, shape));
    }
    for (block, group) in [1024u64, 2048, 4096]
        .into_iter()
        .flat_map(|block| [1u64, 3, 5, 7, 9].map(|group| (block, group)))
    {
        let place = (group * block * 8 + u64::from(block == 1024)) * block;
        if place + SUPERBLOCK as u64 > disk.len {
            continue;
        }
        let mut copy = disk.read(place, SUPERBLOCK)?;
        let Some(shape) = Shape::read(&copy, disk.len) else {
            continue;
        };
        if shape.block as u64 != block || get(&copy, 90, 2) != group as u32 || !is_known(&copy) {
            continue;
        }
        report
            .problems
            .push("the first superblock is damaged, and there is a copy".to_owned());
        put(&mut copy, 90, 2, 0);
        if repairs {
            disk.write(START, &copy)?;
        }
        return Ok((copy, shape));
    }
    match shape {
        Some(_) => Err(Failure::Unsupported),
        None => Err(Failure::Unknown),
    }
}

/// Whether the parts of a group are where they can be.
fn is_right(shape: &Shape, group: u32, entry: &[u8]) -> bool {
    let start = shape.group_start(group);
    let end = start + shape.blocks_in(group);
    let copies = if shape.has_copy(group) {
        1 + shape.descriptor_blocks()
    } else {
        0
    };
    let [blocks, inodes, table] = [0, 4, 8].map(|at| get(entry, at, 4));
    let table_end = table.saturating_add(shape.table_blocks());
    let is_inside = |block| (start + copies..end).contains(&block);
    is_inside(blocks)
        && is_inside(inodes)
        && blocks != inodes
        && is_inside(table)
        && table_end <= end
        && !(table..table_end).contains(&blocks)
        && !(table..table_end).contains(&inodes)
}

/// Where the parts of a group are if nobody chose other places. There must be inodes.
fn usual_places(disk: &Disk, shape: &Shape, group: u32) -> Result<Vec<u8>> {
    let superblock = disk.read(START, SUPERBLOCK)?;
    let reserved = match get(&superblock, 92, 4) & COMPAT_RESIZE {
        0 => 0,
        _ => get(&superblock, 206, 2),
    };
    let copies = match shape.has_copy(group) {
        true => 1 + shape.descriptor_blocks() + reserved,
        false => 0,
    };
    let start = shape.group_start(group).saturating_add(copies);
    let mut entry = vec![0; DESCRIPTOR];
    for (at, block) in [(0, start), (4, start + 1), (8, start + 2)] {
        put(&mut entry, at, 4, block);
    }
    let has_inodes = || -> Result<bool> {
        let len = shape.inodes_per_group as usize * shape.inode;
        let table = disk.read(u64::from(start + 2) * shape.block as u64, len)?;
        let mut inodes = table.chunks(shape.inode);
        // All of them, or free ones, except for a few that are damaged, too.
        let is_none =
            |inode: &&[u8]| get(inode, 26, 2) != 0 && Kind::of(get(inode, 0, 2)).is_none();
        let root = &table[shape.inode * (ROOT as usize - 1)..];
        let has_root = group != 0 || Kind::of(get(root, 0, 2)) == Some(Kind::Directory);
        Ok(has_root && inodes.by_ref().filter(is_none).count() < 8)
    };
    match is_right(shape, group, &entry) && has_inodes()? {
        true => Ok(entry),
        false => Err(Failure::Damaged("the list of groups")),
    }
}

fn read_descriptors(
    disk: &Disk,
    shape: &Shape,
    repairs: bool,
    report: &mut Report,
) -> Result<Vec<u8>> {
    let len = shape.descriptor_blocks() as usize * shape.block;
    let place = |group| u64::from(shape.group_start(group) + 1) * shape.block as u64;
    let mut found = disk.read(place(0), len)?;
    let entry = |group: u32| group as usize * DESCRIPTOR..(group as usize + 1) * DESCRIPTOR;
    let groups = || 0..shape.groups();
    if groups().all(|group| is_right(shape, group, &found[entry(group)])) {
        return Ok(found);
    }
    report
        .problems
        .push("the list of groups is damaged".to_owned());
    for copy in groups().skip(1).filter(|group| shape.has_copy(*group)) {
        let Ok(other) = disk.read(place(copy), len) else {
            continue;
        };
        for group in groups() {
            if !is_right(shape, group, &found[entry(group)])
                && is_right(shape, group, &other[entry(group)])
            {
                found[entry(group)].copy_from_slice(&other[entry(group)]);
            }
        }
    }
    for group in groups() {
        if !is_right(shape, group, &found[entry(group)]) {
            let usual = usual_places(disk, shape, group)?;
            found[entry(group)].copy_from_slice(&usual);
        }
    }
    if repairs {
        disk.write(place(0), &found)?;
    }
    Ok(found)
}

fn inode_place(shape: &Shape, descriptors: &[u8], number: u32) -> u64 {
    let group = (number - 1) / shape.inodes_per_group;
    let index = u64::from((number - 1) % shape.inodes_per_group);
    let table = get(descriptors, group as usize * DESCRIPTOR + 8, 4);
    u64::from(table) * shape.block as u64 + index * shape.inode as u64
}

/// Fields that say something about the volume without changing its shape.
fn check_superblock(
    disk: &Disk,
    shape: &Shape,
    superblock: &mut [u8],
    repairs: bool,
    report: &mut Report,
) -> Result<()> {
    let before = superblock.to_vec();
    let mut set = |at, len, is_right: fn(u32, &Shape) -> bool, value| {
        if !is_right(get(superblock, at, len), shape) {
            put(superblock, at, len, value);
        }
    };
    let extra_is_right = |extra: u32, shape: &Shape| {
        extra % 4 == 0 && extra as usize <= shape.inode.saturating_sub(128)
    };
    let extra = if shape.inode > 128 { 32 } else { 0 };
    // What is reserved, and how large clusters are, which are blocks.
    set(8, 4, |it, shape| it <= shape.blocks / 2, 0);
    let shift = shape.block.trailing_zeros() - 10;
    set(
        28,
        4,
        |it, shape| 1024usize.checked_shl(it) == Some(shape.block),
        shift,
    );
    set(
        36,
        4,
        |it, shape| it == shape.blocks_per_group,
        shape.blocks_per_group,
    );
    // Who made it: one system had something else in some fields.
    set(72, 4, |it, _| it != 1 && it < 5, 0);
    // The size of descriptors, the first group with others, and flags for tests.
    set(254, 2, |it, _| matches!(it, 0 | 32 | 64), 0);
    set(260, 4, |it, _| it == 0, 0);
    set(352, 4, |it, _| it & !3 == 0, 1);
    set(348, 2, extra_is_right, extra);
    set(350, 2, extra_is_right, extra);
    let compat = get(superblock, 92, 4);
    let has_features = [92, 96, 100].iter().any(|at| get(superblock, *at, 4) != 0);
    if has_features || shape.inode != 128 || get(superblock, 76, 4) != 0 {
        put(superblock, 76, 4, 1);
        put(superblock, 84, 4, FIRST);
    }
    let reserved = get(superblock, 206, 2) as usize;
    if compat & COMPAT_RESIZE == 0 || reserved > shape.block / 4 {
        put(superblock, 206, 2, 0);
    }
    // Inodes with magic, which nobody ever used.
    put(superblock, 92, 4, compat & !COMPAT_IMAGIC);
    let journal = if compat & COMPAT_JOURNAL != 0 {
        JOURNAL
    } else {
        0
    };
    put(superblock, 224, 4, journal);
    // Neither is it on another disk.
    superblock[208..224].fill(0);
    put(superblock, 228, 4, 0);
    if superblock != before {
        report
            .problems
            .push("the superblock has fields that cannot be".to_owned());
        if repairs {
            disk.write(START, superblock)?;
        }
    }
    Ok(())
}

/// The blocks of the journal, up to the first that is missing.
fn journal_blocks(disk: &Disk, shape: &Shape, inode: &[u8]) -> Result<Vec<u32>> {
    let is_file = Kind::of(get(inode, 0, 2)) == Some(Kind::File) && get(inode, 26, 2) > 0;
    let is_block = |block: u32| (shape.first + 1..shape.blocks).contains(&block);
    let each = shape.block / 4;
    let mut blocks = Vec::new();
    if !is_file {
        return Ok(blocks);
    }
    let read = |block: u32| -> Result<Vec<u32>> {
        if !is_block(block) {
            return Ok(Vec::new());
        }
        let data = disk.read(u64::from(block) * shape.block as u64, shape.block)?;
        let pointers = (0..each).map(|index| get(&data, index * 4, 4));
        Ok(pointers.take_while(|block| is_block(*block)).collect())
    };
    let direct = (0..DIRECT).map(|index| get(inode, 40 + index * 4, 4));
    blocks.extend(direct.take_while(|block| is_block(*block)));
    if blocks.len() == DIRECT {
        blocks.extend(read(get(inode, 40 + DIRECT * 4, 4))?);
    }
    if blocks.len() == DIRECT + each {
        for block in read(get(inode, 44 + DIRECT * 4, 4))? {
            let more = read(block)?;
            let is_last = more.len() < each;
            blocks.extend(more);
            if is_last {
                break;
            }
        }
    }
    blocks.truncate(get(inode, 4, 4) as usize / shape.block);
    Ok(blocks)
}

/// Takes what is only in the journal to its place. Returns whether the volume needs a new journal.
fn check_journal(
    disk: &Disk,
    shape: &Shape,
    descriptors: &mut Vec<u8>,
    superblock: &mut Vec<u8>,
    repairs: bool,
    report: &mut Report,
) -> Result<bool> {
    let is_open = get(superblock, 96, 4) & INCOMPAT_RECOVER != 0;
    let has_journal = get(superblock, 92, 4) & COMPAT_JOURNAL != 0;
    let place = inode_place(shape, descriptors, JOURNAL);
    let inode = disk.read(place, shape.inode)?;
    if !has_journal {
        if is_open || get(&inode, 26, 2) != 0 {
            report
                .problems
                .push("there is something of a journal, but none".to_owned());
        }
        if repairs {
            disk.write(place, &vec![0; shape.inode])?;
        }
    } else {
        let blocks = journal_blocks(disk, shape, &inode)?;
        let result = journal::replay(disk, &blocks, shape.block, shape.blocks, repairs)?;
        match result {
            Replay::Done(count) if is_open => report
                .problems
                .push(format!("{count} blocks were only in the journal")),
            Replay::Done(_) => return Ok(false),
            Replay::Damaged => report
                .problems
                .push("the journal is damaged, and starts anew".to_owned()),
        }
        if matches!(result, Replay::Damaged) && repairs {
            disk.write(place, &vec![0; shape.inode])?;
            // The next one is made when everything else is right.
            let mut superblock = disk.read(START, SUPERBLOCK)?;
            let features = get(&superblock, 92, 4) & !COMPAT_JOURNAL;
            put(&mut superblock, 92, 4, features);
            put(&mut superblock, 224, 4, 0);
            disk.write(START, &superblock)?;
        }
        if !repairs {
            return Ok(false);
        }
        let needs_journal = matches!(result, Replay::Damaged);
        close_journal(disk, superblock)?;
        *descriptors = read_descriptors(disk, shape, repairs, report)?;
        return Ok(needs_journal);
    }
    if repairs && is_open {
        close_journal(disk, superblock)?;
    }
    Ok(false)
}

/// Nothing is left to be taken from the journal.
fn close_journal(disk: &Disk, superblock: &mut Vec<u8>) -> Result<()> {
    *superblock = disk.read(START, SUPERBLOCK)?;
    let features = get(superblock, 96, 4) & !INCOMPAT_RECOVER;
    put(superblock, 96, 4, features);
    disk.write(START, superblock)?;
    Ok(())
}

impl<'a> Round<'a> {
    fn new(
        disk: &'a Disk,
        shape: Shape,
        superblock: &'a [u8],
        descriptors: &'a [u8],
        repairs: bool,
    ) -> Self {
        let words = shape.blocks as usize / 64 + 1;
        Self {
            disk,
            shape,
            superblock,
            descriptors,
            repairs,
            problems: Vec::new(),
            claims: Claims(vec![0; words]),
            own: Claims(vec![0; words]),
            nodes: vec![Node::default(); shape.inodes as usize + 1],
            directories: BTreeMap::new(),
            twice: Vec::new(),
            attributes: BTreeMap::new(),
            holes: Vec::new(),
            next: shape.first,
        }
    }

    fn run(&mut self) -> Result<()> {
        self.claim_own();
        self.check_inodes()?;
        self.fill_holes()?;
        self.separate()?;
        self.check_directories()?;
        self.check_tree()?;
        // Everything else can change with what was just repaired.
        if self.repairs && !self.problems.is_empty() {
            return Ok(());
        }
        self.check_attributes()?;
        self.check_links()?;
        self.check_free()
    }

    /// Looks at everything once more, only to write the lists of what is free.
    fn renew(disk: &Disk, shape: Shape, repairs: bool) -> Result<()> {
        let superblock = disk.read(START, SUPERBLOCK)?;
        let place = u64::from(shape.first + 1) * shape.block as u64;
        let len = shape.descriptor_blocks() as usize * shape.block;
        let descriptors = disk.read(place, len)?;
        Round::new(disk, shape, &superblock, &descriptors, repairs).run()
    }

    fn add_journal(&self) -> Result<bool> {
        let tables = (0..self.shape.groups() as usize)
            .map(|group| get(self.descriptors, group * DESCRIPTOR + 8, 4))
            .collect();
        let uuid = self.superblock[104..120].try_into().unwrap_or_default();
        let is_used = |block| self.claims.has(block);
        if !make::add_journal(self.disk, self.shape, is_used, tables, uuid)? {
            return Ok(false);
        }
        let mut superblock = self.superblock.to_vec();
        let features = get(&superblock, 92, 4) | COMPAT_JOURNAL;
        put(&mut superblock, 92, 4, features);
        put(&mut superblock, 224, 4, JOURNAL);
        self.write(START, &superblock)?;
        Ok(true)
    }

    fn add(&mut self, text: String) {
        self.problems.push(text);
    }

    fn write(&self, place: u64, data: &[u8]) -> Result<()> {
        if self.repairs {
            self.disk.write(place, data)?;
        }
        Ok(())
    }

    fn place(&self, block: u32) -> u64 {
        u64::from(block) * self.shape.block as u64
    }

    fn read_block(&self, block: u32) -> Result<Vec<u8>> {
        Ok(self.disk.read(self.place(block), self.shape.block)?)
    }

    fn inode_place(&self, number: u32) -> u64 {
        inode_place(&self.shape, self.descriptors, number)
    }

    fn put_inode(&self, number: u32, at: usize, len: usize, value: u32) -> Result<()> {
        let bytes = value.to_le_bytes();
        self.write(self.inode_place(number) + at as u64, &bytes[..len])
    }

    fn clear_inode(&self, number: u32) -> Result<()> {
        self.write(self.inode_place(number), &vec![0; self.shape.inode])
    }

    fn drop_index(&self, number: u32) -> Result<()> {
        let inode = self.disk.read(self.inode_place(number), 128)?;
        self.put_inode(number, 32, 4, get(&inode, 32, 4) & !FLAG_INDEX)
    }

    /// How many blocks each list of groups can grow by.
    fn reserved(&self) -> u32 {
        match get(self.superblock, 92, 4) & COMPAT_RESIZE {
            0 => 0,
            _ => get(self.superblock, 206, 2),
        }
    }

    /// The inode with the blocks that the lists of groups can grow into: one block leads to those
    /// of the first group, and each of them to its copies. If something is wrong there, the volume
    /// can do without.
    fn check_resize(&mut self, inode: &[u8]) -> Result<()> {
        let shape = self.shape;
        let reserved = self.reserved();
        let each = shape.block / 4;
        let block = get(inode, 40 + (DIRECT + 1) * 4, 4);
        let copies: Vec<u32> = (1..shape.groups())
            .filter(|group| shape.has_copy(*group))
            .collect();
        let count = 1 + reserved * (1 + copies.len() as u32);
        let mut is_right = self.is_block(block)
            && get(inode, 28, 4) == count * (shape.block as u32 / 512)
            && (0..POINTERS).all(|at| at == DIRECT + 1 || get(inode, 40 + at * 4, 4) == 0)
            && get(inode, 26, 2) == 1
            && Kind::of(get(inode, 0, 2)) == Some(Kind::File)
            && self.has_no_ext4(inode);
        if is_right {
            let start = shape.first + 1 + shape.descriptor_blocks();
            let mut wanted = vec![0; shape.block];
            for number in 0..reserved {
                let at = (shape.descriptor_blocks() + number) as usize % each;
                put(&mut wanted, at * 4, 4, start + number);
            }
            is_right = self.read_block(block)? == wanted;
            for number in 0..reserved {
                let mut wanted = vec![0; shape.block];
                for (at, group) in copies.iter().take(each).enumerate() {
                    let copy = start + number + group * shape.blocks_per_group;
                    put(&mut wanted, at * 4, 4, copy);
                }
                is_right = is_right && self.read_block(start + number)? == wanted;
            }
        }
        if is_right {
            self.claims.add(block);
            return Ok(());
        }
        self.add("the room for growing is damaged, and is given up".to_owned());
        self.clear_inode(RESIZE)?;
        let mut superblock = self.disk.read(START, SUPERBLOCK)?;
        let features = get(&superblock, 92, 4) & !COMPAT_RESIZE;
        put(&mut superblock, 92, 4, features);
        put(&mut superblock, 206, 2, 0);
        self.write(START, &superblock)
    }

    /// Fields that only ext4 uses, or nobody.
    fn has_no_ext4(&self, inode: &[u8]) -> bool {
        get(inode, 32, 4) & !KNOWN_FLAGS == 0 && get(inode, 112, 4) == 0 && get(inode, 116, 4) == 0
    }

    /// Brings fields in order that say nothing about blocks.
    fn check_fields(&mut self, number: u32, kind: Kind, inode: &mut [u8]) {
        const HAS_INDEXES: u32 = 0x20;
        // It cannot have been deleted.
        let mut is_wrong = !self.has_no_ext4(inode) || get(inode, 20, 4) != 0;
        put(inode, 20, 4, 0);
        let mut known = KNOWN_FLAGS;
        if kind != Kind::Directory || get(self.superblock, 92, 4) & HAS_INDEXES == 0 {
            known &= !FLAG_INDEX;
        }
        let flags = get(inode, 32, 4);
        is_wrong |= flags & !known != 0;
        put(inode, 32, 4, flags & known);
        put(inode, 112, 4, 0);
        put(inode, 116, 4, 0);
        if kind != Kind::File && get(inode, 108, 4) != 0 {
            is_wrong = true;
            put(inode, 108, 4, 0);
        }
        if inode.len() > 128 {
            let extra = get(inode, 128, 2) as usize;
            if extra % 4 != 0 || 128 + extra > inode.len() {
                is_wrong = true;
                inode[128..].fill(0);
                put(inode, 128, 2, 32);
            } else if extra > 0 && !has_sound_attributes(&inode[128 + extra..]) {
                is_wrong = true;
                inode[128 + extra..].fill(0);
            }
        }
        if is_wrong {
            self.add(format!("inode {number} has fields that cannot be"));
        }
    }

    /// The copies, bitmaps, and tables of all groups.
    fn claim_own(&mut self) {
        let shape = self.shape;
        let reserved = self.reserved();
        for block in 0..=shape.first {
            self.own.add(block);
        }
        for group in 0..shape.groups() {
            let start = shape.group_start(group);
            if shape.has_copy(group) {
                let count = 1 + shape.descriptor_blocks() + reserved;
                let end = start + count.min(shape.blocks_in(group));
                (start..end).for_each(|block| self.own.add(block));
            }
            let entry = &self.descriptors[group as usize * DESCRIPTOR..];
            let table = get(entry, 8, 4);
            for block in [get(entry, 0, 4), get(entry, 4, 4)] {
                self.own.add(block);
            }
            (table..table + shape.table_blocks()).for_each(|block| self.own.add(block));
        }
        self.claims.0.copy_from_slice(&self.own.0);
    }

    /// Files that had no name any more, but were still open.
    fn nameless(&self) -> Result<HashSet<u32>> {
        let mut found = HashSet::new();
        let mut next = get(self.superblock, 232, 4);
        while (FIRST..=self.shape.inodes).contains(&next) && found.insert(next) {
            next = get(&self.disk.read(self.inode_place(next), 128)?, 20, 4);
        }
        Ok(found)
    }

    // Inodes and their blocks

    fn check_inodes(&mut self) -> Result<()> {
        let nameless = self.nameless()?;
        if !nameless.is_empty() {
            let mut superblock = self.disk.read(START, SUPERBLOCK)?;
            put(&mut superblock, 232, 4, 0);
            self.write(START, &superblock)?;
        }
        let size = self.shape.inode;
        for group in 0..self.shape.groups() {
            let first = group * self.shape.inodes_per_group + 1;
            let len = self.shape.inodes_per_group as usize * size;
            let table = self.disk.read(self.inode_place(first), len)?;
            for (number, inode) in (first..).zip(table.chunks(size)) {
                if number == ROOT || number == JOURNAL || number >= FIRST {
                    let is_nameless = nameless.contains(&number);
                    self.check_inode(number, inode.to_vec(), is_nameless)?;
                } else if number == RESIZE && self.reserved() > 0 {
                    self.check_resize(inode)?;
                } else if [0, 26, 28].iter().any(|at| get(inode, *at, 2) != 0)
                    || inode[40..40 + POINTERS * 4] != [0; POINTERS * 4]
                {
                    self.add(format!("inode {number} is reserved, and has something"));
                    self.clear_inode(number)?;
                }
            }
        }
        Ok(())
    }

    fn check_inode(&mut self, number: u32, mut inode: Vec<u8>, is_nameless: bool) -> Result<()> {
        let (mode, links) = (get(&inode, 0, 2), get(&inode, 26, 2));
        if links == 0 {
            if is_nameless {
                self.add(format!(
                    "inode {number} was deleted while it was still open"
                ));
                self.put_inode(number, 20, 4, now())?;
                self.clear_inode(number)?;
            } else if get(&inode, 20, 4) < self.shape.inodes
                && (mode != 0 || get(&inode, 20, 4) != 0)
            {
                // A small number there is the next one in a list of files without names.
                self.add(format!("inode {number} was deleted at no time"));
                self.put_inode(number, 20, 4, now())?;
            }
            return Ok(());
        }
        let Some(kind) = Kind::of(mode) else {
            self.add(format!("inode {number} is none"));
            return self.clear_inode(number);
        };
        // Devices have their number there, and nothing else.
        let is_special = !matches!(kind, Kind::File | Kind::Directory | Kind::Symlink);
        let number_end = 40 + 2 * 4;
        let has_more = inode[number_end..40 + POINTERS * 4]
            .iter()
            .any(|byte| *byte != 0);
        if is_special && (get(&inode, 4, 4) != 0 || has_more) {
            self.add(format!("inode {number} is none"));
            return self.clear_inode(number);
        }
        let before = inode.clone();
        self.check_fields(number, kind, &mut inode);
        let mut contents = Contents::default();
        let attributes = get(&inode, 104, 4);
        if attributes != 0 {
            if !self.has_attributes(attributes)? {
                self.add(format!("inode {number} has damaged attributes"));
                put(&mut inode, 104, 4, 0);
            } else {
                self.claims.add(attributes);
                *self.attributes.entry(attributes).or_default() += 1;
                contents.count += 1;
            }
        }
        let size = u64::from(get(&inode, 4, 4));
        // Short links have their target where others have pointers.
        let is_short = kind == Kind::Symlink
            && get(&inode, 28, 4) == contents.count * (self.shape.block as u32 / 512);
        let has_blocks = matches!(kind, Kind::File | Kind::Directory | Kind::Symlink) && !is_short;
        if has_blocks {
            self.walk_inode(number, &mut inode, kind, &mut contents)?;
        }
        let block = self.shape.block as u64;
        let end = contents.last.map_or(0, |last| (last + 1) * block);
        let is_lost = match kind {
            Kind::Directory => contents.blocks.is_empty(),
            Kind::Symlink if is_short => {
                let target = &inode[40..40 + POINTERS * 4];
                let len = target.iter().position(|byte| *byte == 0);
                len.is_none_or(|len| len == 0 || len as u64 != size)
            }
            Kind::Symlink => {
                let target = match contents.first {
                    Some(first) if end == block => self.read_block(first)?,
                    _ => vec![0],
                };
                let len = target.iter().position(|byte| *byte == 0);
                len.is_none_or(|len| len == 0 || len as u64 != size)
            }
            _ => false,
        };
        if is_lost {
            self.add(format!("inode {number} has lost its contents"));
            return self.clear_inode(number);
        }
        match kind {
            Kind::Directory if size != end => {
                self.add(format!("directory {number} has a wrong size"));
                put(&mut inode, 4, 4, end as u32);
            }
            Kind::File => {
                let size = size | u64::from(get(&inode, 108, 4)) << 32;
                // Counted in sectors, a file has to stay below 2 TiB.
                let each = block / 4;
                let most = (DIRECT as u64 + each + each.pow(2) + each.pow(3)) * block;
                let most = most.min((1 << 41) - (1 << 32));
                if size > most {
                    self.add(format!("inode {number} has an impossible size"));
                    put(&mut inode, 4, 4, end as u32);
                    put(&mut inode, 108, 4, (end >> 32) as u32);
                } else if size + block < end {
                    // One block too many is no damage.
                    self.add(format!("inode {number} has more blocks than its size says"));
                    put(&mut inode, 4, 4, end as u32);
                    put(&mut inode, 108, 4, (end >> 32) as u32);
                }
            }
            _ => {}
        }
        let sectors = contents.count * (self.shape.block as u32 / 512);
        if get(&inode, 28, 4) != sectors {
            self.add(format!("inode {number} counts its blocks wrong"));
            put(&mut inode, 28, 4, sectors);
        }
        if inode != before {
            self.write(self.inode_place(number), &inode)?;
        }
        self.nodes[number as usize] = Node {
            kind,
            links: links as u16,
            found: 0,
            is_empty: contents.count == 0 && kind == Kind::File,
        };
        if kind == Kind::Directory {
            let last = contents.last.unwrap_or(0);
            let holes = contents.holes.iter().filter(|hole| hole.index < last);
            self.holes.extend(holes.map(|hole| (number, *hole)));
            let directory = Directory {
                blocks: contents.blocks.into_values().collect(),
                ..Directory::default()
            };
            self.directories.insert(number, directory);
        }
        Ok(())
    }

    fn is_block(&self, block: u32) -> bool {
        (self.shape.first..self.shape.blocks).contains(&block) && !self.own.has(block)
    }

    fn has_attributes(&self, block: u32) -> Result<bool> {
        if self.attributes.contains_key(&block) {
            return Ok(true);
        }
        if !self.is_block(block) || self.claims.has(block) {
            return Ok(false);
        }
        let data = self.read_block(block)?;
        let is_head = get(&data, 0, 4) == ATTRIBUTES && get(&data, 8, 4) == 1;
        Ok(is_head && are_sound(&data, 32))
    }

    /// Each block with attributes says how many inodes use it.
    fn check_attributes(&mut self) -> Result<()> {
        for (block, count) in std::mem::take(&mut self.attributes) {
            let users = get(&self.read_block(block)?, 4, 4);
            if users != count {
                self.add(format!(
                    "the attributes in block {block} have {count} users, and say {users}"
                ));
                self.write(self.place(block) + 4, &count.to_le_bytes())?;
            }
        }
        Ok(())
    }

    fn walk_inode(
        &mut self,
        number: u32,
        inode: &mut [u8],
        kind: Kind,
        contents: &mut Contents,
    ) -> Result<()> {
        let each = self.shape.block as u64 / 4;
        let place = self.inode_place(number) + 40;
        let mut index = 0;
        for at in 0..POINTERS {
            let depth = (at + 1).saturating_sub(DIRECT) as u32;
            let pointer = Pointer {
                place: place + at as u64 * 4,
                depth,
                index,
            };
            let block = get(inode, 40 + at * 4, 4);
            if !self.walk(number, block, pointer, kind, contents)? {
                put(inode, 40 + at * 4, 4, 0);
            }
            index += each.pow(depth);
        }
        Ok(())
    }

    /// Looks at a pointer and what is below it. Returns false if it has to go.
    fn walk(
        &mut self,
        number: u32,
        block: u32,
        pointer: Pointer,
        kind: Kind,
        contents: &mut Contents,
    ) -> Result<bool> {
        if block == 0 {
            if kind == Kind::Directory {
                contents.holes.push(pointer);
            }
            return Ok(true);
        }
        if !self.is_block(block) {
            self.add(format!(
                "inode {number} has a block that cannot be: {block}"
            ));
            return Ok(false);
        }
        if self.claims.has(block) {
            self.add(format!(
                "inode {number} has a block of another one: {block}"
            ));
            self.twice.push((pointer.place, block));
        } else {
            self.claims.add(block);
        }
        contents.count += 1;
        let Pointer { depth, index, .. } = pointer;
        if depth == 0 {
            contents.first = contents.first.or(Some(block));
            contents.last = contents.last.max(Some(index));
            if kind == Kind::Directory {
                contents.blocks.insert(index, block);
            }
            return Ok(true);
        }
        let mut data = self.read_block(block)?;
        let pointers = || (0..data.len()).step_by(4).map(|at| get(&data, at, 4));
        let all = pointers().filter(|block| *block != 0).count();
        let wrong = pointers()
            .filter(|block| *block != 0 && !self.is_block(*block))
            .count();
        if wrong * 2 > all {
            // These were never pointers.
            self.add(format!("inode {number} has a damaged list of blocks"));
            if self.twice.last() == Some(&(pointer.place, block)) {
                self.twice.pop();
            }
            contents.count -= 1;
            return Ok(false);
        }
        let mut has_changed = false;
        let step = (data.len() as u64 / 4).pow(depth - 1);
        for at in 0..data.len() / 4 {
            let below = Pointer {
                place: self.place(block) + at as u64 * 4,
                depth: depth - 1,
                index: index + at as u64 * step,
            };
            let next = get(&data, at * 4, 4);
            if !self.walk(number, next, below, kind, contents)? {
                put(&mut data, at * 4, 4, 0);
                has_changed = true;
            }
        }
        if has_changed {
            self.write(self.place(block), &data)?;
        }
        Ok(true)
    }

    fn take_block(&mut self) -> Result<u32> {
        let block = (self.next..self.shape.blocks).find(|block| !self.claims.has(*block));
        let block = block.ok_or(Failure::Damaged("there is no free block"))?;
        self.next = block + 1;
        self.claims.add(block);
        Ok(block)
    }

    /// An empty block of a directory.
    fn empty_block(&self) -> Vec<u8> {
        let mut data = vec![0; self.shape.block];
        put(&mut data, 4, 2, self.shape.block as u32);
        data
    }

    fn fill_holes(&mut self) -> Result<()> {
        for (number, hole) in std::mem::take(&mut self.holes) {
            self.add(format!("directory {number} has a hole"));
            if self.repairs {
                let block = self.take_block()?;
                let data = match hole.depth {
                    0 => self.empty_block(),
                    _ => vec![0; self.shape.block],
                };
                self.write(self.place(block), &data)?;
                self.write(hole.place, &block.to_le_bytes())?;
                self.drop_index(number)?;
            }
        }
        Ok(())
    }

    /// Gives files a block of their own instead of one that another file has, too.
    fn separate(&mut self) -> Result<()> {
        for (place, block) in std::mem::take(&mut self.twice) {
            if self.repairs {
                let data = self.read_block(block)?;
                let copy = self.take_block()?;
                self.write(self.place(copy), &data)?;
                self.write(place, &copy.to_le_bytes())?;
            }
        }
        Ok(())
    }

    // Directories

    fn check_directories(&mut self) -> Result<()> {
        let all: Vec<(u32, Vec<u32>)> = self
            .directories
            .iter()
            .map(|(number, directory)| (*number, directory.blocks.clone()))
            .collect();
        for (number, blocks) in all {
            self.check_index(number, &blocks)?;
            for (index, block) in blocks.into_iter().enumerate() {
                let before = self.read_block(block)?;
                let mut data = before.clone();
                self.check_block(number, index == 0, &mut data);
                if data != before {
                    self.write(self.place(block), &data)?;
                    if index == 0 {
                        self.drop_index(number)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Large directories can have an index for Linux, which leads to each block once. Without it,
    /// every name is still found.
    fn check_index(&mut self, number: u32, blocks: &[u32]) -> Result<()> {
        let inode = self.disk.read(self.inode_place(number), 128)?;
        if get(&inode, 32, 4) & FLAG_INDEX == 0 {
            return Ok(());
        }
        let root = self.read_block(blocks[0])?;
        let levels = root[30];
        let mut found = vec![false; blocks.len()];
        found[0] = true;
        let mut is_right = get(&root, 24, 4) == 0 && root[28] <= 5 && root[29] == 8 && levels <= 1;
        let mut nodes = vec![(root, 32, 0, u32::MAX)];
        for level in 0..=levels {
            for (data, start, from, to) in std::mem::take(&mut nodes) {
                let (limit, count) = (get(&data, start, 2), get(&data, start + 2, 2));
                is_right &=
                    limit as usize == (data.len() - start) / 8 && (1..=limit).contains(&count);
                if !is_right {
                    break;
                }
                let hash = |at: usize| get(&data, start + at * 8, 4);
                for at in 0..count as usize {
                    let low = if at == 0 { from } else { hash(at) };
                    let high = if at + 1 < count as usize {
                        hash(at + 1)
                    } else {
                        to
                    };
                    let block = get(&data, start + 4 + at * 8, 4) as usize;
                    is_right &= low <= high && found.get(block) == Some(&false);
                    if !is_right {
                        break;
                    }
                    found[block] = true;
                    if level < levels {
                        nodes.push((self.read_block(blocks[block])?, 8, low, high));
                    }
                }
            }
        }
        if !is_right || found.contains(&false) {
            self.add(format!("the index of directory {number} is damaged"));
            self.drop_index(number)?;
        }
        Ok(())
    }

    fn check_block(&mut self, number: u32, is_first: bool, data: &mut [u8]) {
        let end = data.len();
        let mut starts = Vec::new();
        let mut at = 0;
        while at < end {
            let len = if at + 8 <= end {
                get(data, at + 4, 2) as usize
            } else {
                0
            };
            let is_right = len >= 12
                && len % 4 == 0
                && at + len <= end
                && 8 + usize::from(data[at + 6]) <= len;
            if !is_right {
                self.add(format!("directory {number} has a damaged entry"));
                match starts.last() {
                    // Too small for an entry, so the one before gets it.
                    Some(last) if end - at < 12 => put(data, last + 4, 2, (end - last) as u32),
                    _ => {
                        data[at..].fill(0);
                        put(data, at + 4, 2, (end - at) as u32);
                        starts.push(at);
                    }
                }
                break;
            }
            starts.push(at);
            at += len;
        }
        if is_first {
            starts = self.check_first(number, starts, data);
        }
        for at in starts {
            self.check_entry(number, at, data);
        }
    }

    /// A directory begins with `.` and `..`. Returns where the other entries are.
    fn check_first(&mut self, number: u32, starts: Vec<usize>, data: &mut [u8]) -> Vec<usize> {
        let has = |at: Option<&usize>, name: &[u8]| {
            at.is_some_and(|at| {
                usize::from(data[at + 6]) == name.len()
                    && data[at + 8..][..name.len()] == *name
                    && get(data, *at, 4) != 0
            })
        };
        if !has(starts.first(), b".") || !has(starts.get(1), b"..") {
            self.add(format!("directory {number} has a damaged beginning"));
            // The files whose names were there come to `lost+found`.
            let rest = starts.iter().copied().find(|at| *at >= 24);
            let above = if has(starts.get(1), b"..") {
                get(data, starts[1], 4)
            } else {
                ROOT
            };
            let end = rest.unwrap_or(data.len());
            data[..24].fill(0);
            for (at, inode, len, name) in [(0, number, 12, &b"."[..]), (12, above, end - 12, b"..")]
            {
                put(data, at, 4, inode);
                put(data, at + 4, 2, len as u32);
                data[at + 6] = name.len() as u8;
                data[at + 7] = self.type_of(Kind::Directory);
                data[at + 8..][..name.len()].copy_from_slice(name);
            }
            self.nodes[number as usize].found += 1;
            self.above(number, above);
            return starts.into_iter().filter(|at| *at >= end).collect();
        }
        if get(data, 0, 4) != number {
            self.add(format!("directory {number} has another one as itself"));
            put(data, 0, 4, number);
        }
        self.nodes[number as usize].found += 1;
        self.above(number, get(data, starts[1], 4));
        starts[2..].to_vec()
    }

    fn above(&mut self, number: u32, above: u32) {
        if let Some(directory) = self.directories.get_mut(&number) {
            directory.above = above;
        }
    }

    fn type_of(&self, kind: Kind) -> u8 {
        match get(self.superblock, 96, 4) & INCOMPAT_FILETYPE {
            0 => 0,
            _ => kind.number(),
        }
    }

    fn check_entry(&mut self, number: u32, at: usize, data: &mut [u8]) {
        let target = get(data, at, 4);
        if target == 0 {
            return;
        }
        let len = usize::from(data[at + 6]);
        let name = data[at + 8..at + 8 + len].to_vec();
        let shown = String::from_utf8_lossy(&name).into_owned();
        let node = match target {
            JOURNAL => None,
            _ => self.nodes.get(target as usize).copied(),
        };
        let kind = node.map_or(Kind::Free, |node| node.kind);
        let has_name = match kind {
            Kind::Directory => {
                let directory = self.directories.get(&target);
                target == ROOT || directory.is_none_or(|directory| directory.parent.is_some())
            }
            _ => false,
        };
        let problem = if kind == Kind::Free {
            Some("leads to nothing")
        } else if name.is_empty() || name == b"." || name == b".." {
            Some("cannot have this name")
        } else if has_name {
            Some("leads to a directory that has a name already")
        } else {
            None
        };
        if let Some(problem) = problem {
            self.add(format!("'{shown}' in directory {number} {problem}"));
            put(data, at, 4, 0);
            return;
        }
        if name.iter().any(|byte| matches!(byte, 0 | b'/')) {
            self.add(format!(
                "a name in directory {number} has impossible letters"
            ));
            for byte in &mut data[at + 8..at + 8 + len] {
                if matches!(*byte, 0 | b'/') {
                    *byte = b'_';
                }
            }
        }
        if data[at + 7] != self.type_of(kind) {
            self.add(format!("'{shown}' in directory {number} has a wrong type"));
            data[at + 7] = self.type_of(kind);
        }
        let node = &mut self.nodes[target as usize];
        node.found = node.found.saturating_add(1);
        if let Some(directory) = self.directories.get_mut(&target) {
            directory.parent = Some(number);
        }
    }

    // The tree

    fn check_tree(&mut self) -> Result<()> {
        if self.nodes[ROOT as usize].kind != Kind::Directory {
            self.add("there is no root directory".to_owned());
            return self.make_directory(ROOT, ROOT);
        }
        let mut leads_up: HashMap<u32, bool> = HashMap::from([(ROOT, true)]);
        let numbers: Vec<u32> = self.directories.keys().copied().collect();
        for number in numbers {
            let mut way = Vec::new();
            let mut at = number;
            let is_right = loop {
                if let Some(known) = leads_up.get(&at) {
                    break *known;
                }
                // Those that lead back to themselves count as found from here on.
                if way.contains(&at) {
                    self.add(format!("directory {at} is inside of itself"));
                    self.remove_name(at)?;
                    self.attach(at)?;
                    break true;
                }
                way.push(at);
                match self.directories.get(&at).and_then(|it| it.parent) {
                    Some(parent) => at = parent,
                    None => {
                        self.add(format!("directory {at} has no name"));
                        self.attach(at)?;
                        break true;
                    }
                }
            };
            leads_up.extend(way.into_iter().map(|number| (number, is_right)));
        }
        self.check_above()?;
        for number in FIRST..=self.shape.inodes {
            let node = self.nodes[number as usize];
            let is_lost = !matches!(node.kind, Kind::Free | Kind::Directory) && node.found == 0;
            if is_lost && node.is_empty {
                self.add(format!("inode {number} is empty and has no name"));
                self.clear_inode(number)?;
            } else if is_lost {
                self.add(format!("inode {number} has no name"));
                self.attach(number)?;
            }
        }
        Ok(())
    }

    /// `..` has to lead to the directory with the name.
    fn check_above(&mut self) -> Result<()> {
        let all: Vec<(u32, u32, Option<u32>, u32)> = self
            .directories
            .iter()
            .map(|(number, it)| (*number, it.above, it.parent, it.blocks[0]))
            .collect();
        for (number, above, parent, block) in all {
            let parent = if number == ROOT { Some(ROOT) } else { parent };
            let Some(parent) = parent else {
                continue;
            };
            if let Some(node) = self.nodes.get_mut(parent as usize) {
                node.found = node.found.saturating_add(1);
            }
            if above != parent {
                self.add(format!("directory {number} has a wrong directory above it"));
                let mut data = self.read_block(block)?;
                let at = get(&data, 4, 2) as usize;
                if at + 12 <= data.len() {
                    put(&mut data, at, 4, parent);
                    self.write(self.place(block), &data)?;
                }
            }
        }
        Ok(())
    }

    /// Calls `f` with each block of a directory until it says that it has changed one.
    fn change_directory(&self, number: u32, mut f: impl FnMut(&mut [u8]) -> bool) -> Result<bool> {
        let blocks = self.directories.get(&number).map(|it| it.blocks.clone());
        for block in blocks.unwrap_or_default() {
            let mut data = self.read_block(block)?;
            if f(&mut data) {
                self.write(self.place(block), &data)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn remove_name(&mut self, number: u32) -> Result<()> {
        let parent = self
            .directories
            .get_mut(&number)
            .and_then(|it| it.parent.take());
        if let Some(parent) = parent {
            self.change_directory(parent, |data| {
                let wanted = entries(data).find(|at| {
                    get(data, *at, 4) == number
                        && !matches!(&data[at + 8..at + 10], [b'.', b'.' | 0])
                });
                wanted.is_some_and(|at| {
                    put(data, at, 4, 0);
                    true
                })
            })?;
        }
        Ok(())
    }

    /// The directory for what has no name. Nothing if it had to be made first.
    fn lost_and_found(&mut self) -> Result<Option<u32>> {
        let mut found = None;
        self.change_directory(ROOT, |data| {
            let mut all = entries(data).filter(|at| get(data, *at, 4) != 0);
            let is_it = |at: &usize| {
                usize::from(data[at + 6]) == LOST.len() && data[at + 8..][..LOST.len()] == *LOST
            };
            found = found.or(all.find(is_it).map(|at| get(data, at, 4)));
            false
        })?;
        let is_directory = |number: &u32| self.directories.contains_key(number);
        if let Some(number) = found.filter(is_directory) {
            return Ok(Some(number));
        }
        if !self.repairs || found.is_some() {
            return Ok(None);
        }
        let free = (FIRST..=self.shape.inodes)
            .find(|number| self.nodes[*number as usize].kind == Kind::Free);
        let free = free.ok_or(Failure::Damaged("there is no free inode"))?;
        self.make_directory(free, ROOT)?;
        self.add_name(ROOT, free, LOST, Kind::Directory)?;
        self.nodes[free as usize].kind = Kind::Directory;
        Ok(None)
    }

    /// Gives something a name in `lost+found`. If there is no such directory yet, the next round
    /// does it.
    fn attach(&mut self, number: u32) -> Result<()> {
        if !self.repairs {
            return Ok(());
        }
        let Some(lost) = self.lost_and_found()? else {
            return Ok(());
        };
        if lost == number {
            return self.add_name(ROOT, number, LOST, Kind::Directory).map(drop);
        }
        let name = format!("#{number}");
        let kind = self.nodes[number as usize].kind;
        if !self.add_name(lost, number, name.as_bytes(), kind)? {
            self.grow_directory(lost)?;
        } else if let Some(directory) = self.directories.get_mut(&number) {
            directory.parent = Some(lost);
        }
        Ok(())
    }

    /// Returns false if there is no room.
    fn add_name(&self, directory: u32, target: u32, name: &[u8], kind: Kind) -> Result<bool> {
        let needed = (8 + name.len()).next_multiple_of(4);
        let number = self.type_of(kind);
        self.change_directory(directory, |data| {
            let used = |data: &[u8], at: usize| match get(data, at, 4) {
                0 => 0,
                _ => (8 + usize::from(data[at + 6])).next_multiple_of(4).max(12),
            };
            let room = entries(data)
                .map(|at| (at, used(data, at), get(data, at + 4, 2) as usize))
                .find(|(_, used, len)| len - used >= needed);
            let Some((at, used, len)) = room else {
                return false;
            };
            if used > 0 {
                put(data, at + 4, 2, used as u32);
            }
            let new = at + used;
            data[new..new + needed].fill(0);
            put(data, new, 4, target);
            put(data, new + 4, 2, (len - used) as u32);
            data[new + 6] = name.len() as u8;
            data[new + 7] = number;
            data[new + 8..][..name.len()].copy_from_slice(name);
            true
        })
    }

    /// One more block for a directory, if it needs no list of blocks for that.
    fn grow_directory(&mut self, number: u32) -> Result<()> {
        let count = self.directories[&number].blocks.len();
        if count >= DIRECT {
            return Ok(());
        }
        let block = self.take_block()?;
        self.write(self.place(block), &self.empty_block())?;
        self.put_inode(number, 40 + count * 4, 4, block)?;
        if let Some(directory) = self.directories.get_mut(&number) {
            directory.blocks.push(block);
        }
        // The next round sets the size, and uses it.
        self.drop_index(number)
    }

    fn make_directory(&mut self, number: u32, parent: u32) -> Result<()> {
        if !self.repairs {
            return Ok(());
        }
        let block = self.take_block()?;
        let mut data = vec![0; self.shape.block];
        let kind = self.type_of(Kind::Directory);
        let rest = self.shape.block - 12;
        for (at, inode, len, name) in [(0, number, 12, &b"."[..]), (12, parent, rest, b"..")] {
            put(&mut data, at, 4, inode);
            put(&mut data, at + 4, 2, len as u32);
            data[at + 6] = name.len() as u8;
            data[at + 7] = kind;
            data[at + 8..][..name.len()].copy_from_slice(name);
        }
        self.write(self.place(block), &data)?;
        let mut inode = vec![0; self.shape.inode];
        put(
            &mut inode,
            0,
            2,
            if number == ROOT { 0o040_755 } else { 0o040_700 },
        );
        put(&mut inode, 4, 4, self.shape.block as u32);
        for at in [8, 12, 16] {
            put(&mut inode, at, 4, now());
        }
        put(&mut inode, 26, 2, 2);
        put(&mut inode, 28, 4, self.shape.block as u32 / 512);
        put(&mut inode, 40, 4, block);
        if self.shape.inode > 128 {
            put(&mut inode, 128, 2, 32);
        }
        self.write(self.inode_place(number), &inode)
    }

    // Counts

    fn check_links(&mut self) -> Result<()> {
        for number in 1..=self.shape.inodes {
            let node = self.nodes[number as usize];
            let has_names = number == ROOT || number >= FIRST;
            if has_names && node.kind != Kind::Free && node.found > 0 && node.links != node.found {
                self.add(format!(
                    "inode {number} has {} names, and says {}",
                    node.found, node.links
                ));
                self.put_inode(number, 26, 2, node.found.into())?;
            }
        }
        Ok(())
    }

    fn check_free(&mut self) -> Result<()> {
        let shape = self.shape;
        let mut descriptors = self.descriptors.to_vec();
        let mut wrong = [0; 3];
        let mut free = [0; 2];
        for group in 0..shape.groups() {
            let at = group as usize * DESCRIPTOR;
            let start = shape.group_start(group);
            let first = group * shape.inodes_per_group + 1;
            let is_used = |kind: usize, bit: u32| match kind {
                0 => bit >= shape.blocks_in(group) || self.claims.has(start + bit),
                _ => {
                    bit >= shape.inodes_per_group
                        || first + bit < FIRST
                        || self.nodes[(first + bit) as usize].kind != Kind::Free
                }
            };
            for kind in 0..2 {
                let place = self.place(get(&descriptors, at + kind * 4, 4));
                let mut wanted = vec![0u8; shape.block];
                let mut count = 0;
                for bit in 0..shape.block as u32 * 8 {
                    match is_used(kind, bit) {
                        true => wanted[bit as usize / 8] |= 1 << (bit % 8),
                        false => count += 1,
                    }
                }
                if self.disk.read(place, shape.block)? != wanted {
                    wrong[kind] += 1;
                    self.write(place, &wanted)?;
                }
                free[kind] += count;
                if get(&descriptors, at + 12 + kind * 2, 2) != count {
                    wrong[2] += 1;
                    put(&mut descriptors, at + 12 + kind * 2, 2, count);
                }
            }
            let numbers = first..first + shape.inodes_per_group;
            let directories = self.directories.range(numbers).count() as u32;
            if get(&descriptors, at + 16, 2) != directories {
                wrong[2] += 1;
                put(&mut descriptors, at + 16, 2, directories);
            }
        }
        let texts = [
            "the lists of free blocks are wrong",
            "the lists of free inodes are wrong",
            "the counts of what is free are wrong",
        ];
        let is_same = [12, 16]
            .iter()
            .zip(free)
            .all(|(at, free)| get(self.superblock, *at, 4) == free);
        wrong[2] += u32::from(!is_same);
        for (count, text) in wrong.into_iter().zip(texts) {
            if count > 0 {
                self.add(text.to_owned());
            }
        }
        if wrong[2] > 0 {
            let mut superblock = self.superblock.to_vec();
            put(&mut superblock, 12, 4, free[0]);
            put(&mut superblock, 16, 4, free[1]);
            self.write(START, &superblock)?;
            self.write(self.place(shape.first + 1), &descriptors)?;
        }
        Ok(())
    }
}

/// Whether attributes that are in an inode itself lead to nowhere else.
fn has_sound_attributes(data: &[u8]) -> bool {
    data.len() < 8 || get(data, 0, 4) != ATTRIBUTES || are_sound(&data[4..], 0)
}

/// Whether a list of attributes that begins at `at` stays where it is.
fn are_sound(data: &[u8], mut at: usize) -> bool {
    while at + 4 <= data.len() && get(data, at, 4) != 0 {
        if at + 16 > data.len() {
            return false;
        }
        let (start, len) = (get(data, at + 2, 2) as usize, get(data, at + 8, 4) as usize);
        let next = at + (16 + usize::from(data[at])).next_multiple_of(4);
        let is_inside = start.checked_add(len).is_some_and(|end| end <= data.len());
        if get(data, at + 4, 4) != 0 || !is_inside || next > data.len() || len > 0 && start < next {
            return false;
        }
        at = next;
    }
    true
}

/// Where the entries of a block with sound lengths begin.
fn entries(data: &[u8]) -> impl Iterator<Item = usize> + use<> {
    let mut starts = Vec::new();
    let mut at = 0;
    while at + 12 <= data.len() {
        let len = get(data, at + 4, 2) as usize;
        if len < 12 || at + len > data.len() {
            break;
        }
        starts.push(at);
        at += len;
    }
    starts.into_iter()
}
