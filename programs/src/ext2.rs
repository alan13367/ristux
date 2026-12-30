//! Volumes with ext2 and ext3, for the programs that make and check them. The kernel has code of its
//! own, which also has to work while others use the volume.

pub mod check;
mod journal;
pub mod make;
#[cfg(test)]
mod model;

use std::{fs::File, io, os::unix::fs::FileExt};

pub const MAGIC: u16 = 0xef53;
pub const ROOT: u32 = 2;
pub const JOURNAL: u32 = 8;
/// The first inode that a file can have.
pub const FIRST: u32 = 11;
/// Where the superblock is, and how large it is.
pub const START: u64 = 1024;
pub const SUPERBLOCK: usize = 1024;
pub const DESCRIPTOR: usize = 32;
/// Pointers in an inode: some to data, and one each to blocks with pointers of three depths.
pub const POINTERS: usize = 15;
pub const DIRECT: usize = 12;

pub const COMPAT_JOURNAL: u32 = 0x4;
pub const INCOMPAT_FILETYPE: u32 = 0x2;
pub const INCOMPAT_RECOVER: u32 = 0x4;
pub const RO_COMPAT_SPARSE: u32 = 0x1;
pub const RO_COMPAT_LARGE: u32 = 0x2;

/// The little-endian number of up to `len` bytes at `at`. What is past the end of `bytes` reads as 0.
pub fn get(bytes: &[u8], at: usize, len: usize) -> u32 {
    let all = bytes.get(at..).unwrap_or_default();
    let found = &all[..len.min(all.len())];
    found.iter().rev().fold(0, |value, byte| value << 8 | u32::from(*byte))
}

/// Puts the little-endian number of up to `len` bytes at `at`. What is past the end of `bytes` stays.
pub fn put(bytes: &mut [u8], at: usize, len: usize, value: u32) {
    let all = bytes.get_mut(at..).unwrap_or_default();
    let count = len.min(all.len());
    all[..count].copy_from_slice(&value.to_le_bytes()[..count]);
}

/// The numbers in a superblock that say where everything is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Shape {
    pub block: usize,
    pub blocks: u32,
    pub inodes: u32,
    /// The block with the superblock: 1 if blocks have 1024 bytes, or 0.
    pub first: u32,
    pub blocks_per_group: u32,
    pub inodes_per_group: u32,
    pub inode: usize,
    pub is_sparse: bool,
}

impl Shape {
    /// Nothing if the numbers make no sense for a disk of this size.
    pub fn read(superblock: &[u8], len: u64) -> Option<Self> {
        let field = |at, len| get(superblock, at, len);
        let shift = field(24, 4);
        if field(56, 2) != u32::from(MAGIC) || shift > 2 {
            return None;
        }
        // The first version has neither features nor another size of inodes.
        let is_new = [76, 88, 92, 96, 100].iter().any(|at| field(*at, 4) != 0);
        let shape = Self {
            block: 1024 << shift,
            blocks: field(4, 4),
            inodes: field(0, 4),
            first: field(20, 4),
            blocks_per_group: field(32, 4),
            inodes_per_group: field(40, 4),
            inode: if is_new { field(88, 2) as usize } else { 128 },
            is_sparse: is_new && field(100, 4) & RO_COMPAT_SPARSE != 0,
        };
        let bits = shape.block as u32 * 8;
        let is_right = shape.first == u32::from(shape.block == 1024)
            && (8..=bits).contains(&shape.blocks_per_group)
            && (8..=bits).contains(&shape.inodes_per_group)
            && shape.inodes_per_group % 8 == 0
            && shape.blocks > shape.first
            && u64::from(shape.blocks) * shape.block as u64 <= len
            && shape.inode.is_power_of_two()
            && (128..=shape.block).contains(&shape.inode)
            && u64::from(shape.inodes)
                == u64::from(shape.groups()) * u64::from(shape.inodes_per_group)
            && shape.inodes > FIRST;
        is_right.then_some(shape)
    }

    pub fn groups(&self) -> u32 {
        (self.blocks - self.first).div_ceil(self.blocks_per_group)
    }

    pub fn group_start(&self, group: u32) -> u32 {
        self.first + group * self.blocks_per_group
    }

    /// How many blocks a group has. The last one can be smaller.
    pub fn blocks_in(&self, group: u32) -> u32 {
        (self.blocks - self.group_start(group)).min(self.blocks_per_group)
    }

    pub fn table_blocks(&self) -> u32 {
        (self.inodes_per_group as usize * self.inode).div_ceil(self.block) as u32
    }

    pub fn descriptor_blocks(&self) -> u32 {
        (self.groups() as usize * DESCRIPTOR).div_ceil(self.block) as u32
    }

    /// Whether a group begins with copies of the superblock and the descriptors.
    pub fn has_copy(&self, group: u32) -> bool {
        let is_power = |base: u32| {
            let mut power = base;
            while power < group {
                power = power.saturating_mul(base);
            }
            power == group
        };
        !self.is_sparse || group <= 1 || [3, 5, 7].into_iter().any(is_power)
    }
}

/// What a disk or an image is read and written with.
pub struct Disk {
    pub file: File,
    pub len: u64,
}

impl Disk {
    pub fn new(file: File) -> io::Result<Self> {
        use std::io::Seek;
        let len = (&file).seek(io::SeekFrom::End(0))?;
        Ok(Self { file, len })
    }

    pub fn read(&self, place: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut data = vec![0; len];
        self.file.read_exact_at(&mut data, place)?;
        Ok(data)
    }

    pub fn write(&self, place: u64, data: &[u8]) -> io::Result<()> {
        self.file.write_all_at(data, place)
    }
}

/// The time now, as an inode has it.
pub fn now() -> u32 {
    crate::dates::now().clamp(0, i64::from(u32::MAX)) as u32
}

/// Whether a volume says that nothing is wrong with it.
pub fn is_complete(file: &File) -> bool {
    let mut superblock = [0; SUPERBLOCK];
    let has_magic = file.read_exact_at(&mut superblock, START).is_ok()
        && get(&superblock, 56, 2) == u32::from(MAGIC);
    has_magic
        && get(&superblock, 58, 2) == 1
        && get(&superblock, 96, 4) & INCOMPAT_RECOVER == 0
        && get(&superblock, 232, 4) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers that look random and are the same each time.
    fn next(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn volume(name: &str, block: usize, has_journal: bool) -> Disk {
        let path = std::env::temp_dir().join(format!("ristux-ext2-{name}-{}", std::process::id()));
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(path).unwrap();
        file.set_len(24 << 20).unwrap();
        let disk = Disk::new(file).unwrap();
        let wanted = make::Wanted {
            block: Some(block),
            has_journal,
            ..Default::default()
        };
        make::make(&disk, &wanted).unwrap();
        disk
    }

    #[test]
    fn numbers_work_past_the_end() {
        let bytes = [0x01, 0x02, 0x03];
        assert_eq!(get(&bytes, 0, 4), 0x030201);
        assert_eq!(get(&bytes, 1, 2), 0x0302);
        assert_eq!(get(&bytes, 2, 4), 0x03);
        assert_eq!(get(&bytes, 5, 2), 0);
        let mut out = [0xff; 4];
        put(&mut out, 1, 4, 0x1234_5678);
        assert_eq!(out, [0xff, 0x78, 0x56, 0x34]);
        put(&mut out, 6, 2, 1);
        assert_eq!(out[3], 0x34);
    }

    #[test]
    fn new_volumes_are_in_order() {
        for (block, has_journal) in [(1024, false), (2048, true), (4096, false), (4096, true)] {
            let disk = volume("new", block, has_journal);
            let report = check::check(&disk, false).unwrap();
            assert_eq!(report.problems, [""; 0]);
            assert_eq!(report.directories, 2);
            assert!(is_complete(&disk.file));
        }
    }

    #[test]
    fn one_repair_is_enough() {
        let mut state = 0x1234_5678_9abc_def1;
        let mut repaired = 0;
        for round in 0..150 {
            let disk = volume("damage", [1024, 4096][round % 2], round % 3 == 0);
            for _ in 0..1 + next(&mut state) % 40 {
                // Everything that is not empty is near the start.
                let place = START + next(&mut state) % (300 * 1024);
                let bytes = next(&mut state).to_le_bytes();
                let len = 1 + next(&mut state) as usize % 8;
                disk.write(place, &bytes[..len]).unwrap();
            }
            let Ok(report) = check::check(&disk, true) else {
                continue;
            };
            repaired += usize::from(!report.problems.is_empty());
            assert_eq!(report.left, 0, "{:?}", report.problems);
            let again = check::check(&disk, false).unwrap();
            assert_eq!(again.problems, [""; 0], "after {:?}", report.problems);
        }
        assert!(repaired > 50, "{repaired}");
    }
}
