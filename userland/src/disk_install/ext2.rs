//! Copies the ext2 root image to its partition and extends it to fill it.

use alloc::{vec, vec::Vec};

use super::{Disk, Source};

const BLOCK: usize = 4096;
const BLOCKS_PER_GROUP: u32 = 32768;
const DESCRIPTOR: usize = 32;
const DESCRIPTORS_PER_BLOCK: u32 = (BLOCK / DESCRIPTOR) as u32;
const INODE_SIZE: u16 = 256;
const SUPERBLOCK: usize = 1024;
/// Blocks copied at a time.
const CHUNK: u32 = 256;
/// How much only root may fill: this part, but no more than 4 GiB.
const RESERVED_SHARE: u32 = 20;
const MOST_RESERVED: u32 = 4 * ((1 << 30) / BLOCK as u32);
/// A last group with less room for data than this is left out.
const MIN_DATA_BLOCKS: u32 = 64;

/// How many of so many blocks are only for root.
fn reserved(blocks: u32) -> u32 {
    (blocks / RESERVED_SHARE).min(MOST_RESERVED)
}

pub struct Image {
    superblock: [u8; SUPERBLOCK],
    /// Descriptors of the image's groups, later also of the new ones.
    descriptors: Vec<u8>,
    old_groups: u32,
    old_table_blocks: u32,
    groups: u32,
    table_blocks: u32,
    blocks: u32,
    inodes_per_group: u32,
    inode_table_blocks: u32,
    /// Reused, because programs on Ristux cannot free memory yet.
    buffer: Vec<u8>,
}

impl Image {
    /// Checks that the image fits, and works out the new size.
    pub fn open(disk: &mut impl Disk, partition_bytes: u64) -> Result<Self, &'static str> {
        const UNEXPECTED: &str = "the root image has an unexpected format";
        let mut superblock = [0; SUPERBLOCK];
        disk.read(Source::Root, SUPERBLOCK as u64, &mut superblock)?;
        let old_blocks = get_u32(&superblock, 4);
        let inodes_per_group = get_u32(&superblock, 40);
        if get_u16(&superblock, 56) != 0xef53
            || get_u32(&superblock, 24) != 2
            || get_u32(&superblock, 32) != BLOCKS_PER_GROUP
            || get_u16(&superblock, 88) != INODE_SIZE
            // Features: file types in directories, and few superblock copies.
            || [92, 96, 100].map(|offset| get_u32(&superblock, offset)) != [0, 2, 1]
            || inodes_per_group > CHUNK * 16
            || old_blocks == 0
            || !old_blocks.is_multiple_of(BLOCKS_PER_GROUP)
        {
            return Err(UNEXPECTED);
        }
        let old_groups = old_blocks / BLOCKS_PER_GROUP;
        let old_table_blocks = old_groups.div_ceil(DESCRIPTORS_PER_BLOCK);
        let mut descriptors = vec![0; old_table_blocks as usize * BLOCK];
        disk.read(Source::Root, BLOCK as u64, &mut descriptors)?;

        // The image keeps blocks free after each copy of the group table.
        let max_table_blocks = (0..old_groups)
            .filter(|group| has_superblock(*group))
            .map(|group| get_u32(&descriptors, group as usize * DESCRIPTOR))
            .zip((0..old_groups).filter(|group| has_superblock(*group)))
            .map(|(bitmap, group)| bitmap - group * BLOCKS_PER_GROUP - 1)
            .min()
            .ok_or(UNEXPECTED)?;
        let max_blocks =
            u64::from(max_table_blocks) * u64::from(DESCRIPTORS_PER_BLOCK * BLOCKS_PER_GROUP);
        let mut blocks = (partition_bytes / BLOCK as u64)
            .min(max_blocks)
            .min(u64::from(u32::MAX)) as u32;

        let inode_table_blocks = inodes_per_group * u32::from(INODE_SIZE) / BLOCK as u32;
        let rest = blocks % BLOCKS_PER_GROUP;
        let table_blocks = blocks
            .div_ceil(BLOCKS_PER_GROUP)
            .div_ceil(DESCRIPTORS_PER_BLOCK);
        if rest < 1 + table_blocks + 2 + inode_table_blocks + MIN_DATA_BLOCKS {
            blocks -= rest;
        }
        if blocks < old_blocks {
            return Err("the disk is too small");
        }
        let groups = blocks.div_ceil(BLOCKS_PER_GROUP);
        Ok(Self {
            superblock,
            descriptors,
            old_groups,
            old_table_blocks,
            groups,
            table_blocks: groups.div_ceil(DESCRIPTORS_PER_BLOCK),
            blocks,
            inodes_per_group,
            inode_table_blocks,
            buffer: vec![0; CHUNK as usize * BLOCK],
        })
    }

    pub fn copy_to(
        &mut self,
        disk: &mut impl Disk,
        start: u64,
        id: [u8; 16],
    ) -> Result<(), &'static str> {
        let used = self.old_groups * BLOCKS_PER_GROUP - get_u32(&self.superblock, 12);
        let group_overhead = 2 + self.inode_table_blocks;
        let total =
            u64::from(used) + u64::from(self.groups - self.old_groups) * u64::from(group_overhead);
        let mut done = 0;

        for group in 0..self.old_groups {
            self.copy_group(disk, start, group, &mut done, total)?;
        }
        self.descriptors
            .resize(self.table_blocks as usize * BLOCK, 0);
        for group in self.old_groups..self.groups {
            self.create_group(disk, start, group)?;
            done += u64::from(group_overhead);
            disk.progress(done, total);
        }

        let sum = |offset: usize| {
            self.descriptors
                .chunks(DESCRIPTOR)
                .map(|descriptor| u32::from(get_u16(descriptor, offset)))
                .sum::<u32>()
        };
        let (free_blocks, free_inodes) = (sum(12), sum(14));
        let superblock = &mut self.superblock;
        put_u32(superblock, 0, self.groups * self.inodes_per_group);
        put_u32(superblock, 4, self.blocks);
        put_u32(superblock, 8, reserved(self.blocks));
        put_u32(superblock, 12, free_blocks);
        put_u32(superblock, 16, free_inodes);
        superblock[104..120].copy_from_slice(&id);
        // The one that counts goes last.
        for group in (0..self.groups)
            .rev()
            .filter(|group| has_superblock(*group))
        {
            let first = start + u64::from(group) * u64::from(BLOCKS_PER_GROUP) * BLOCK as u64;
            disk.write(first + BLOCK as u64, &self.descriptors)?;
            put_u16(superblock, 90, group as u16);
            // Block 0 starts with room for a boot sector.
            let offset = if group == 0 { SUPERBLOCK as u64 } else { 0 };
            disk.write(first + offset, superblock)?;
        }
        Ok(())
    }

    /// Copies the used blocks of a group, and reserves those that the larger
    /// group table will use.
    fn copy_group(
        &mut self,
        disk: &mut impl Disk,
        start: u64,
        group: u32,
        done: &mut u64,
        total: u64,
    ) -> Result<(), &'static str> {
        let first = group * BLOCKS_PER_GROUP;
        let descriptor = group as usize * DESCRIPTOR;
        let bitmap_block = get_u32(&self.descriptors, descriptor);
        let mut bitmap = vec![0; BLOCK];
        disk.read(Source::Root, byte_offset(bitmap_block), &mut bitmap)?;

        let mut next = 0;
        while next < BLOCKS_PER_GROUP {
            if !bit(&bitmap, next) {
                next += 1;
                continue;
            }
            let end = (next..BLOCKS_PER_GROUP.min(next + CHUNK))
                .find(|block| !bit(&bitmap, *block))
                .unwrap_or(BLOCKS_PER_GROUP.min(next + CHUNK));
            let data = &mut self.buffer[..(end - next) as usize * BLOCK];
            let offset = byte_offset(first + next);
            disk.read(Source::Root, offset, data)?;
            disk.write(start + offset, data)?;
            *done += u64::from(end - next);
            disk.progress(*done, total);
            next = end;
        }

        if has_superblock(group) {
            for block in 1 + self.old_table_blocks..1 + self.table_blocks {
                if bit(&bitmap, block) {
                    return Err("the root image has no room for a larger group table");
                }
                set_bit(&mut bitmap, block);
            }
            let free = get_u16(&self.descriptors, descriptor + 12);
            let added = self.table_blocks - self.old_table_blocks;
            put_u16(&mut self.descriptors, descriptor + 12, free - added as u16);
            disk.write(start + byte_offset(bitmap_block), &bitmap)?;
        }
        Ok(())
    }

    fn create_group(
        &mut self,
        disk: &mut impl Disk,
        start: u64,
        group: u32,
    ) -> Result<(), &'static str> {
        let first = group * BLOCKS_PER_GROUP;
        let size = BLOCKS_PER_GROUP.min(self.blocks - first);
        let before = if has_superblock(group) {
            1 + self.table_blocks
        } else {
            0
        };
        let used = before + 2 + self.inode_table_blocks;

        // Block bitmap, inode bitmap, and an empty inode table.
        let data = &mut self.buffer[..(2 + self.inode_table_blocks) as usize * BLOCK];
        data.fill(0);
        // Bits beyond the end count as used.
        for block in (0..used).chain(size..BLOCKS_PER_GROUP) {
            set_bit(data, block);
        }
        data[BLOCK..2 * BLOCK][self.inodes_per_group as usize / 8..].fill(0xff);
        disk.write(start + byte_offset(first + before), data)?;

        let descriptor = &mut self.descriptors[group as usize * DESCRIPTOR..][..DESCRIPTOR];
        put_u32(descriptor, 0, first + before);
        put_u32(descriptor, 4, first + before + 1);
        put_u32(descriptor, 8, first + before + 2);
        put_u16(descriptor, 12, (size - used) as u16);
        put_u16(descriptor, 14, self.inodes_per_group as u16);
        Ok(())
    }
}

/// The rule of the `sparse_super` feature: groups 0, 1, and powers of 3, 5 and 7.
fn has_superblock(group: u32) -> bool {
    let is_power = |base: u32| {
        let mut power = base;
        while power < group {
            power *= base;
        }
        power == group
    };
    group <= 1 || is_power(3) || is_power(5) || is_power(7)
}

fn byte_offset(block: u32) -> u64 {
    u64::from(block) * BLOCK as u64
}

fn bit(bitmap: &[u8], index: u32) -> bool {
    bitmap[index as usize / 8] & 1 << (index % 8) != 0
}

fn set_bit(bitmap: &mut [u8], index: u32) {
    bitmap[index as usize / 8] |= 1 << (index % 8);
}

fn get_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn get_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from(get_u16(bytes, offset)) | u32::from(get_u16(bytes, offset + 2)) << 16
}

fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_has_some_blocks_for_itself() {
        let gib = |size: u32| size * ((1 << 30) / BLOCK as u32);
        assert_eq!(reserved(gib(20)), gib(1));
        assert_eq!(reserved(gib(80)), gib(4));
        assert_eq!(reserved(gib(500)), gib(4));
        assert_eq!(reserved(u32::MAX), gib(4));
    }
}
