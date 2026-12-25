use std::{
    collections::BTreeMap,
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

mod manifest_vars;
mod package_archive;

use package_archive::Content;

const BLOCK_SIZE: usize = 4096;
const DISK_SIZE: usize = 1536 * 1024 * 1024;
const BLOCKS_COUNT: u32 = (DISK_SIZE / BLOCK_SIZE) as u32;
const BLOCKS_PER_GROUP: u32 = 32768;
const INODES_PER_GROUP: u32 = 2048;
const INODE_SIZE: usize = 256;
const GROUP_COUNT: u32 = BLOCKS_COUNT / BLOCKS_PER_GROUP;
const INODES_COUNT: u32 = GROUP_COUNT * INODES_PER_GROUP;
const INODE_TABLE_BLOCKS: u32 = (INODES_PER_GROUP * INODE_SIZE as u32) / BLOCK_SIZE as u32;
const ROOT_INODE: u32 = 2;
const FIRST_NORMAL_INODE: u32 = 11;
const POINTERS_PER_BLOCK: usize = BLOCK_SIZE / 4;
const POINTERS_PER_DOUBLE: usize = POINTERS_PER_BLOCK * POINTERS_PER_BLOCK;

/// Free blocks after each copy of the group table. The table can grow into them
/// when the installer extends the filesystem to a larger partition: each block
/// describes 16 GiB.
const GROUP_TABLE_ROOM: u32 = 255;

fn group_descriptor_blocks() -> u32 {
    ((GROUP_COUNT as usize * 32).div_ceil(BLOCK_SIZE)) as u32
}

/// Whether a group starts with a copy of the superblock and the group table, by
/// the rule of the `sparse_super` feature: groups 0, 1, and powers of 3, 5 and 7.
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

/// Block bitmap, inode bitmap and start of the inode table.
fn group_metadata_blocks(group: u32) -> (u32, u32, u32) {
    let mut first = group * BLOCKS_PER_GROUP;
    if has_superblock(group) {
        first += 1 + group_descriptor_blocks() + GROUP_TABLE_ROOM;
    }
    (first, first + 1, first + 2)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum EntryKind {
    File,
    Directory,
    /// A symbolic link. Its data is the path that it stands for.
    Link,
}

/// Longer paths of links are in a block instead of the inode.
const SHORT_LINK: usize = 60;

struct Entry {
    kind: EntryKind,
    data: Vec<u8>,
    mode: u16,
    uid: u16,
    gid: u16,
    /// When it was changed, in seconds since 1970.
    time: u32,
    inode: u32,
    data_blocks: Vec<u32>,
    indirect_block: Option<u32>,
    double_indirect_block: Option<u32>,
    triple_indirect_block: Option<u32>,
}

impl Entry {
    fn directory(mode: u16, uid: u16, gid: u16) -> Self {
        Self {
            kind: EntryKind::Directory,
            data: Vec::new(),
            mode,
            uid,
            gid,
            time: 1,
            inode: 0,
            data_blocks: Vec::new(),
            indirect_block: None,
            double_indirect_block: None,
            triple_indirect_block: None,
        }
    }

    fn link(target: &str) -> Self {
        assert!(
            target.len() < BLOCK_SIZE,
            "the target of a link is too long: {target}"
        );
        Self {
            kind: EntryKind::Link,
            ..Self::file(target.as_bytes().to_vec(), 0o777, 0, 0)
        }
    }

    fn file(data: Vec<u8>, mode: u16, uid: u16, gid: u16) -> Self {
        Self {
            kind: EntryKind::File,
            data,
            mode,
            uid,
            gid,
            time: 1,
            inode: 0,
            data_blocks: Vec::new(),
            indirect_block: None,
            double_indirect_block: None,
            triple_indirect_block: None,
        }
    }
}

struct Builder {
    image: Vec<u8>,
    entries: BTreeMap<String, Entry>,
    children: BTreeMap<String, Vec<String>>,
    block_used: Vec<bool>,
    inode_used: Vec<bool>,
    next_free_block: usize,
}

struct PackageEntry {
    name: String,
    version: String,
    path: String,
    dependencies: Vec<String>,
    post_install: String,
}

impl Builder {
    fn new() -> Self {
        let mut builder = Self {
            image: vec![0; DISK_SIZE],
            entries: BTreeMap::new(),
            children: BTreeMap::new(),
            block_used: vec![false; BLOCKS_COUNT as usize],
            inode_used: vec![false; INODES_COUNT as usize],
            next_free_block: 0,
        };
        builder.reserve_metadata();
        for inode in 1..FIRST_NORMAL_INODE {
            builder.mark_inode(inode);
        }
        builder
            .entries
            .insert(String::from("/"), Entry::directory(0o755, 0, 0));
        builder
    }

    fn reserve_metadata(&mut self) {
        for group in 0..GROUP_COUNT {
            let (block_bitmap, _, inode_table) = group_metadata_blocks(group);
            for block in block_bitmap..inode_table + INODE_TABLE_BLOCKS {
                self.mark_block(block);
            }
            if has_superblock(group) {
                let first = group * BLOCKS_PER_GROUP;
                for block in first..=first + group_descriptor_blocks() {
                    self.mark_block(block);
                }
            }
        }
    }

    /// Data stays out of the room for the group table, which remains free.
    fn is_group_table_room(block: usize) -> bool {
        let group = block as u32 / BLOCKS_PER_GROUP;
        has_superblock(group) && (block as u32) < group_metadata_blocks(group).0
    }

    fn mark_block(&mut self, block: u32) {
        self.block_used[block as usize] = true;
    }

    fn mark_inode(&mut self, inode: u32) {
        self.inode_used[(inode - 1) as usize] = true;
    }

    fn ensure_dir(&mut self, path: &str, mode: u16, uid: u16, gid: u16) {
        if path == "/" {
            return;
        }
        let parent = parent_path(path);
        self.ensure_dir(&parent, 0o755, 0, 0);
        self.entries
            .entry(String::from(path))
            .or_insert_with(|| Entry::directory(mode, uid, gid));
    }

    fn add_file(&mut self, path: &str, data: Vec<u8>, mode: u16, uid: u16, gid: u16) {
        let parent = parent_path(path);
        self.ensure_dir(&parent, 0o755, 0, 0);
        self.entries
            .insert(String::from(path), Entry::file(data, mode, uid, gid));
    }

    fn add_link(&mut self, path: &str, target: &str) {
        self.ensure_dir(&parent_path(path), 0o755, 0, 0);
        self.entries.insert(String::from(path), Entry::link(target));
    }

    /// Adds what an archive has, with its owners, rights, and times.
    fn add_archive(&mut self, prefix: &str, source: &Path) {
        for member in package_archive::members(source) {
            let path = format!("{}/{}", prefix.trim_end_matches('/'), member.path);
            self.ensure_dir(&parent_path(&path), 0o755, 0, 0);
            let (mode, uid, gid) = (member.mode, member.uid, member.gid);
            let mut entry = match member.content {
                Content::File(data) => Entry::file(data, mode, uid, gid),
                Content::Directory => Entry::directory(mode, uid, gid),
                Content::Link(target) => Entry::link(&target),
            };
            entry.time = member.time;
            self.entries.insert(path, entry);
        }
    }

    fn assign_inodes(&mut self) {
        if let Some(root) = self.entries.get_mut("/") {
            root.inode = ROOT_INODE;
        }
        self.mark_inode(ROOT_INODE);

        let paths = self
            .entries
            .keys()
            .filter(|path| path.as_str() != "/")
            .cloned()
            .collect::<Vec<_>>();
        let mut next = FIRST_NORMAL_INODE;
        for path in paths {
            while self.inode_used[(next - 1) as usize] {
                next += 1;
            }
            self.entries.get_mut(&path).expect("entry vanished").inode = next;
            self.mark_inode(next);
            next += 1;
        }
    }

    fn rebuild_children(&mut self) {
        self.children.clear();
        for path in self.entries.keys() {
            if path == "/" {
                continue;
            }
            self.children
                .entry(parent_path(path))
                .or_insert_with(Vec::new)
                .push(path.clone());
        }
    }

    fn allocate_payload_blocks(&mut self) {
        let paths = self.entries.keys().cloned().collect::<Vec<_>>();
        for path in paths {
            let kind = self.entries[&path].kind;
            // The target of a short link is in the inode.
            if kind == EntryKind::Link && self.entries[&path].data.len() < SHORT_LINK {
                continue;
            }
            let mut directory_data = Vec::new();
            let mut blocks = if kind == EntryKind::Directory {
                directory_data = self.directory_payload(&path);
                self.allocate_data_blocks(&directory_data)
            } else {
                self.allocate_file_blocks(&path)
            };
            if blocks.is_empty() {
                let block = self.alloc_block();
                blocks.push(block);
            }
            let indirect_count = blocks.len().saturating_sub(12).min(POINTERS_PER_BLOCK);
            let indirect = if indirect_count > 0 {
                let indirect = self.alloc_block();
                let mut block_data = [0u8; BLOCK_SIZE];
                for (index, block) in blocks.iter().skip(12).take(indirect_count).enumerate() {
                    let offset = index * 4;
                    block_data[offset..offset + 4].copy_from_slice(&block.to_le_bytes());
                }
                self.write_block(indirect, &block_data);
                Some(indirect)
            } else {
                None
            };
            let double_start = 12 + indirect_count;
            let double_count = blocks
                .len()
                .saturating_sub(double_start)
                .min(POINTERS_PER_DOUBLE);
            let double_indirect = if double_count > 0 {
                let double_indirect = self.alloc_block();
                let mut double_data = [0u8; BLOCK_SIZE];
                let double_end = double_start + double_count;
                for (index, chunk) in blocks[double_start..double_end]
                    .chunks(POINTERS_PER_BLOCK)
                    .enumerate()
                {
                    let indirect = self.alloc_block();
                    let mut indirect_data = [0u8; BLOCK_SIZE];
                    for (block_index, block) in chunk.iter().enumerate() {
                        let offset = block_index * 4;
                        indirect_data[offset..offset + 4].copy_from_slice(&block.to_le_bytes());
                    }
                    self.write_block(indirect, &indirect_data);
                    let offset = index * 4;
                    double_data[offset..offset + 4].copy_from_slice(&indirect.to_le_bytes());
                }
                self.write_block(double_indirect, &double_data);
                Some(double_indirect)
            } else {
                None
            };
            let triple_start = double_start + double_count;
            let triple_indirect = if blocks.len() > triple_start {
                let triple_indirect = self.alloc_block();
                let mut triple_data = [0u8; BLOCK_SIZE];
                for (double_index, double_chunk) in blocks[triple_start..]
                    .chunks(POINTERS_PER_DOUBLE)
                    .enumerate()
                {
                    if double_index >= POINTERS_PER_BLOCK {
                        panic!("file {} too large for triple-indirect ext2 builder", path);
                    }
                    let double_indirect = self.alloc_block();
                    let mut double_data = [0u8; BLOCK_SIZE];
                    for (indirect_index, chunk) in
                        double_chunk.chunks(POINTERS_PER_BLOCK).enumerate()
                    {
                        let indirect = self.alloc_block();
                        let mut indirect_data = [0u8; BLOCK_SIZE];
                        for (block_index, block) in chunk.iter().enumerate() {
                            let offset = block_index * 4;
                            indirect_data[offset..offset + 4].copy_from_slice(&block.to_le_bytes());
                        }
                        self.write_block(indirect, &indirect_data);
                        let offset = indirect_index * 4;
                        double_data[offset..offset + 4].copy_from_slice(&indirect.to_le_bytes());
                    }
                    self.write_block(double_indirect, &double_data);
                    let offset = double_index * 4;
                    triple_data[offset..offset + 4].copy_from_slice(&double_indirect.to_le_bytes());
                }
                self.write_block(triple_indirect, &triple_data);
                Some(triple_indirect)
            } else {
                None
            };
            let entry = self.entries.get_mut(&path).expect("entry vanished");
            if kind == EntryKind::Directory {
                entry.data = directory_data;
            }
            entry.data_blocks = blocks;
            entry.indirect_block = indirect;
            entry.double_indirect_block = double_indirect;
            entry.triple_indirect_block = triple_indirect;
        }
    }

    fn allocate_data_blocks(&mut self, data: &[u8]) -> Vec<u32> {
        let mut blocks = Vec::new();
        for chunk in data.chunks(BLOCK_SIZE) {
            let block = self.alloc_block();
            self.write_block_prefix(block, chunk);
            blocks.push(block);
        }
        blocks
    }

    fn allocate_file_blocks(&mut self, path: &str) -> Vec<u32> {
        let data_len = self.entries[path].data.len();
        let mut blocks = Vec::new();
        let mut offset = 0usize;
        while offset < data_len {
            let end = (offset + BLOCK_SIZE).min(data_len);
            let chunk_len = end - offset;
            let mut chunk = [0u8; BLOCK_SIZE];
            {
                let data = &self.entries[path].data;
                chunk[..chunk_len].copy_from_slice(&data[offset..end]);
            }
            // Zeros need no block.
            let block = if chunk.iter().any(|byte| *byte != 0) {
                let block = self.alloc_block();
                self.write_block_prefix(block, &chunk[..chunk_len]);
                block
            } else {
                0
            };
            blocks.push(block);
            offset = end;
        }
        blocks
    }

    fn directory_payload(&self, path: &str) -> Vec<u8> {
        let mut records = Vec::new();
        let self_inode = self.entries[path].inode;
        let parent_inode = if path == "/" {
            ROOT_INODE
        } else {
            self.entries[&parent_path(path)].inode
        };
        records.push((self_inode, String::from("."), EntryKind::Directory));
        records.push((parent_inode, String::from(".."), EntryKind::Directory));

        if let Some(children) = self.children.get(path) {
            for child_path in children {
                let child = self.entries.get(child_path).expect("child entry missing");
                records.push((child.inode, file_name(child_path), child.kind));
            }
        }

        let mut data = Vec::new();
        let mut block_start = 0usize;
        let mut last_rec_len_offset = None;
        for (inode, name, kind) in records.iter() {
            let min_len = align4(8 + name.len());
            if data.len() - block_start + min_len > BLOCK_SIZE {
                if let Some(offset) = last_rec_len_offset {
                    let current = u16::from_le_bytes([data[offset], data[offset + 1]]) as usize;
                    let extra = BLOCK_SIZE - (data.len() - block_start);
                    put_u16(&mut data, offset, (current + extra) as u16);
                }
                while data.len() % BLOCK_SIZE != 0 {
                    data.push(0);
                }
                block_start = data.len();
            }
            let rec_len = min_len;
            data.extend_from_slice(&inode.to_le_bytes());
            let rec_len_offset = data.len();
            data.extend_from_slice(&(rec_len as u16).to_le_bytes());
            data.push(name.len() as u8);
            data.push(match kind {
                EntryKind::File => 1,
                EntryKind::Directory => 2,
                EntryKind::Link => 7,
            });
            data.extend_from_slice(name.as_bytes());
            while data.len() % 4 != 0 {
                data.push(0);
            }
            last_rec_len_offset = Some(rec_len_offset);
        }
        if let Some(offset) = last_rec_len_offset {
            let current = u16::from_le_bytes([data[offset], data[offset + 1]]) as usize;
            let extra = BLOCK_SIZE - (data.len() - block_start);
            put_u16(&mut data, offset, (current + extra) as u16);
        }
        while data.len() % BLOCK_SIZE != 0 {
            data.push(0);
        }
        data
    }

    fn alloc_block(&mut self) -> u32 {
        while self.next_free_block < self.block_used.len()
            && (self.block_used[self.next_free_block]
                || Self::is_group_table_room(self.next_free_block))
        {
            self.next_free_block += 1;
        }
        if self.next_free_block >= self.block_used.len() {
            panic!("disk image ran out of blocks");
        }
        let block = self.next_free_block as u32;
        self.mark_block(block);
        self.next_free_block += 1;
        block
    }

    fn write_block_prefix(&mut self, block: u32, data: &[u8]) {
        let offset = block as usize * BLOCK_SIZE;
        self.image[offset..offset + data.len()].copy_from_slice(data);
    }

    fn write_block(&mut self, block: u32, data: &[u8; BLOCK_SIZE]) {
        let offset = block as usize * BLOCK_SIZE;
        self.image[offset..offset + BLOCK_SIZE].copy_from_slice(data);
    }

    fn write_metadata(&mut self) {
        self.write_superblocks();
        self.write_group_descriptors();
        self.write_bitmaps();
        self.write_inodes();
    }

    fn write_superblocks(&mut self) {
        let mut sb = [0u8; 1024];
        let free_blocks = self.block_used.iter().filter(|used| !**used).count() as u32;
        let free_inodes = self.inode_used.iter().filter(|used| !**used).count() as u32;

        put_u32(&mut sb, 0, INODES_COUNT);
        put_u32(&mut sb, 4, BLOCKS_COUNT);
        put_u32(&mut sb, 8, 0);
        put_u32(&mut sb, 12, free_blocks);
        put_u32(&mut sb, 16, free_inodes);
        put_u32(&mut sb, 20, 0);
        put_u32(&mut sb, 24, BLOCK_SIZE.ilog2() - 10);
        put_u32(&mut sb, 28, BLOCK_SIZE.ilog2() - 10);
        put_u32(&mut sb, 32, BLOCKS_PER_GROUP);
        put_u32(&mut sb, 36, BLOCKS_PER_GROUP);
        put_u32(&mut sb, 40, INODES_PER_GROUP);
        put_u16(&mut sb, 52, 0);
        put_u16(&mut sb, 54, 0xffff);
        put_u16(&mut sb, 56, 0xef53);
        put_u16(&mut sb, 58, 1);
        put_u16(&mut sb, 60, 1);
        put_u32(&mut sb, 76, 1);
        put_u32(&mut sb, 84, FIRST_NORMAL_INODE);
        put_u16(&mut sb, 88, INODE_SIZE as u16);
        put_u32(&mut sb, 96, 0x2);
        put_u32(&mut sb, 100, 0x1);
        for group in (0..GROUP_COUNT).filter(|group| has_superblock(*group)) {
            // The number of the group that holds the copy.
            put_u16(&mut sb, 90, group as u16);
            let start = group as usize * BLOCKS_PER_GROUP as usize * BLOCK_SIZE;
            // Block 0 starts with room for a boot sector.
            let start = if group == 0 { 1024 } else { start };
            self.image[start..start + sb.len()].copy_from_slice(&sb);
        }
    }

    fn write_group_descriptors(&mut self) {
        let desc_blocks = group_descriptor_blocks();
        let mut gdt = vec![0u8; desc_blocks as usize * BLOCK_SIZE];
        for group in 0..GROUP_COUNT {
            let desc = group as usize * 32;
            let first = group * BLOCKS_PER_GROUP;
            let (block_bitmap, inode_bitmap, inode_table) = group_metadata_blocks(group);
            let block_start = first as usize;
            let block_end = block_start + BLOCKS_PER_GROUP as usize;
            let free_blocks = self.block_used[block_start..block_end]
                .iter()
                .filter(|used| !**used)
                .count() as u16;
            let inode_start = (group * INODES_PER_GROUP) as usize;
            let inode_end = inode_start + INODES_PER_GROUP as usize;
            let free_inodes = self.inode_used[inode_start..inode_end]
                .iter()
                .filter(|used| !**used)
                .count() as u16;
            let used_dirs = self
                .entries
                .values()
                .filter(|entry| {
                    entry.kind == EntryKind::Directory
                        && (entry.inode - 1) / INODES_PER_GROUP == group
                })
                .count() as u16;

            put_u32(&mut gdt, desc, block_bitmap);
            put_u32(&mut gdt, desc + 4, inode_bitmap);
            put_u32(&mut gdt, desc + 8, inode_table);
            put_u16(&mut gdt, desc + 12, free_blocks);
            put_u16(&mut gdt, desc + 14, free_inodes);
            put_u16(&mut gdt, desc + 16, used_dirs);
        }
        for group in (0..GROUP_COUNT).filter(|group| has_superblock(*group)) {
            self.write_block_prefix(group * BLOCKS_PER_GROUP + 1, &gdt);
        }
    }

    fn write_bitmaps(&mut self) {
        for group in 0..GROUP_COUNT {
            let first = group * BLOCKS_PER_GROUP;
            let (block_bitmap, inode_bitmap, _) = group_metadata_blocks(group);

            let mut blocks = [0u8; BLOCK_SIZE];
            for index in 0..BLOCKS_PER_GROUP as usize {
                if self.block_used[first as usize + index] {
                    set_bitmap_bit(&mut blocks, index);
                }
            }
            self.write_block(block_bitmap, &blocks);

            // Bits beyond the last inode are set, as if in use.
            let mut inodes = [0xffu8; BLOCK_SIZE];
            inodes[..INODES_PER_GROUP as usize / 8].fill(0);
            let inode_start = (group * INODES_PER_GROUP) as usize;
            for index in 0..INODES_PER_GROUP as usize {
                if self.inode_used[inode_start + index] {
                    set_bitmap_bit(&mut inodes, index);
                }
            }
            self.write_block(inode_bitmap, &inodes);
        }
    }

    fn write_inodes(&mut self) {
        for (path, entry) in &self.entries {
            let group = (entry.inode - 1) / INODES_PER_GROUP;
            let index = (entry.inode - 1) % INODES_PER_GROUP;
            let (_, _, table_block) = group_metadata_blocks(group);
            let offset = table_block as usize * BLOCK_SIZE + index as usize * INODE_SIZE;
            let type_bits = match entry.kind {
                EntryKind::File => 0o100000,
                EntryKind::Directory => 0o040000,
                EntryKind::Link => 0o120000,
            };
            let size = entry.data.len() as u32;
            let links = match entry.kind {
                EntryKind::File | EntryKind::Link => 1,
                EntryKind::Directory => 2 + self.immediate_subdir_count(path) as u16,
            };
            let data_blocks = entry.data_blocks.iter().filter(|block| **block != 0);
            let sectors =
                ((data_blocks.count() + metadata_block_count(entry)) * (BLOCK_SIZE / 512)) as u32;
            let mode = type_bits | entry.mode;
            let uid = entry.uid;
            let gid = entry.gid;
            let data_blocks = entry.data_blocks.clone();
            let is_link = entry.kind == EntryKind::Link && entry.data.len() < SHORT_LINK;
            let time = entry.time;
            let indirect_block = entry.indirect_block;
            let double_indirect_block = entry.double_indirect_block;
            let triple_indirect_block = entry.triple_indirect_block;

            let inode = &mut self.image[offset..offset + INODE_SIZE];
            put_u16(inode, 0, mode);
            put_u16(inode, 2, uid);
            put_u32(inode, 4, size);
            put_u32(inode, 8, time);
            put_u32(inode, 12, time);
            put_u32(inode, 16, time);
            put_u16(inode, 24, gid);
            put_u16(inode, 26, links);
            put_u32(inode, 28, sectors);
            // Room for nanoseconds.
            put_u16(inode, 128, 32);
            for (i, block) in data_blocks.iter().take(12).enumerate() {
                put_u32(inode, 40 + i * 4, *block);
            }
            if let Some(indirect) = indirect_block {
                put_u32(inode, 40 + 12 * 4, indirect);
            }
            if let Some(double_indirect) = double_indirect_block {
                put_u32(inode, 40 + 13 * 4, double_indirect);
            }
            if let Some(triple_indirect) = triple_indirect_block {
                put_u32(inode, 40 + 14 * 4, triple_indirect);
            }
            if is_link {
                inode[40..40 + entry.data.len()].copy_from_slice(&entry.data);
            }
        }
    }

    fn immediate_subdir_count(&self, path: &str) -> usize {
        self.children
            .get(path)
            .map(|children| {
                children
                    .iter()
                    .filter(|child_path| {
                        self.entries
                            .get(*child_path)
                            .map(|child| child.kind == EntryKind::Directory)
                            .unwrap_or(false)
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    fn finish(mut self, output: &Path) {
        self.assign_inodes();
        self.rebuild_children();
        self.allocate_payload_blocks();
        self.write_metadata();
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent).expect("create disk output directory");
        }
        let mut file = fs::File::create(output).expect("create ext2 disk image");
        file.write_all(&self.image).expect("write ext2 disk image");
    }
}

fn main() {
    let args = env::args().collect::<Vec<_>>();
    if !matches!(args.len(), 3 | 6..) {
        eprintln!(
            "usage: build_ext2_disk <output-disk> <manifest> [kernel initrd grub-cfg [manifest]...]"
        );
        std::process::exit(2);
    }

    let output = PathBuf::from(&args[1]);
    let manifest_path = PathBuf::from(&args[2]);
    let manifest_dir = manifest_path.parent().unwrap_or(Path::new("."));
    let mut manifest = fs::read_to_string(&manifest_path).expect("read rootfs manifest");
    // More files, whose paths are relative to the first manifest.
    for more in args.iter().skip(6) {
        manifest.push_str(&fs::read_to_string(more).expect("read another manifest"));
    }

    let mut builder = Builder::new();
    builder.ensure_dir("/bin", 0o755, 0, 0);
    builder.ensure_dir("/sbin", 0o755, 0, 0);
    builder.ensure_dir("/etc", 0o755, 0, 0);
    builder.ensure_dir("/home", 0o755, 0, 0);
    builder.ensure_dir("/home/alice", 0o755, 1000, 1000);
    builder.ensure_dir("/root", 0o700, 0, 0);
    builder.ensure_dir("/tmp", 0o777, 0, 0);
    builder.ensure_dir("/dev", 0o755, 0, 0);
    builder.ensure_dir("/pkg", 0o755, 0, 0);
    builder.ensure_dir("/proc", 0o755, 0, 0);
    builder.ensure_dir("/sys", 0o755, 0, 0);
    builder.ensure_dir("/initrd", 0o755, 0, 0);
    builder.ensure_dir("/boot", 0o755, 0, 0);
    builder.ensure_dir("/boot/grub", 0o755, 0, 0);

    let mut init_data = None;
    let mut installed_file_checksums = BTreeMap::new();
    let mut packages = Vec::new();
    for (line_index, line) in manifest.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = manifest_vars::expand_manifest_line(line);
        let parts = line.split_whitespace().collect::<Vec<_>>();
        match parts.as_slice() {
            ["file", path, source] => {
                let source = manifest_dir.join(source);
                let data = fs::read(&source).unwrap_or_else(|err| {
                    panic!("read rootfs source {}: {}", source.display(), err)
                });
                if *path == "/bin/init" {
                    init_data = Some(data.clone());
                }
                add_manifest_file(&mut builder, &mut installed_file_checksums, path, data);
            }
            ["archive", path, source] => {
                builder.add_archive(path, &manifest_dir.join(source));
            }
            ["link", path, target] => {
                builder.add_link(path, target);
            }
            ["package", name, version, path, options @ ..] => {
                let (dependencies, post_install) = parse_package_options(options);
                packages.push(PackageEntry {
                    name: (*name).to_owned(),
                    version: (*version).to_owned(),
                    path: (*path).to_owned(),
                    dependencies,
                    post_install,
                });
            }
            [
                "package-archive",
                name,
                version,
                source,
                prefix,
                options @ ..,
            ] => {
                let (dependencies, post_install) = parse_package_options(options);
                let source = manifest_dir.join(source);
                for file in package_archive::extract_package_archive(&source, prefix) {
                    let path = file.path;
                    let data = file.data;
                    add_manifest_file(&mut builder, &mut installed_file_checksums, &path, data);
                    packages.push(PackageEntry {
                        name: (*name).to_owned(),
                        version: (*version).to_owned(),
                        path,
                        dependencies: dependencies.clone(),
                        post_install: post_install.clone(),
                    });
                }
            }
            ["package-tree", name, version, source, prefix, options @ ..] => {
                let (dependencies, post_install) = parse_package_options(options);
                let source = manifest_dir.join(source);
                for (path, data) in collect_tree_files(&source, prefix) {
                    add_manifest_file(&mut builder, &mut installed_file_checksums, &path, data);
                    packages.push(PackageEntry {
                        name: (*name).to_owned(),
                        version: (*version).to_owned(),
                        path,
                        dependencies: dependencies.clone(),
                        post_install: post_install.clone(),
                    });
                }
            }
            _ => panic!("invalid rootfs manifest line {}: {}", line_index + 1, line),
        }
    }

    builder.add_file(
        "/pkg/packages.txt",
        package_index(&packages, &installed_file_checksums).into_bytes(),
        0o644,
        0,
        0,
    );
    add_package_metadata(&mut builder, &packages);
    if let Some(data) = init_data {
        builder.add_file("/sbin/init", data, 0o755, 0, 0);
    }
    builder.add_file(
        "/etc/passwd",
        b"root:x:0:0:root:/root:/bin/bash\ngreeter:x:60:60:Login screen:/:/bin/false\nmodels:x:61:61:Model service:/:/bin/false\nsshd:x:62:62:SSH connections:/:/bin/false\nalice:x:1000:1000:Alice:/home/alice:/bin/bash\n"
            .to_vec(),
        0o644,
        0,
        0,
    );
    builder.add_file(
        "/etc/group",
        b"root:x:0:\nadm:x:4:alice\nsudo:x:27:alice\naudio:x:29:alice\nshadow:x:42:\ngreeter:x:60:\nmodels:x:61:\nsshd:x:62:\nalice:x:1000:\n".to_vec(),
        0o644,
        0,
        0,
    );
    builder.add_file(
        "/etc/shadow",
        b"root:::0:99999:7:::\ngreeter:!::0:99999:7:::\nmodels:!::0:99999:7:::\nsshd:!::0:99999:7:::\nalice:::0:99999:7:::\n".to_vec(),
        0o640,
        0,
        42,
    );
    builder.add_file("/etc/hostname", b"ristux\n".to_vec(), 0o644, 0, 0);
    builder.add_file(
        "/etc/profile",
        b"# Ristux system profile\nexport system_profile=profile-system\n\
          export YAWL_SHELL=/bin/agent-sh\n\
          # What people install for themselves, such as with pip.\n\
          [ \"$HOME\" = / ] || PATH=\"$HOME/.local/bin:$PATH\"\n\
          alias ls='ls --color=auto' grep='grep --color=auto'\n"
            .to_vec(),
        0o644,
        0,
        0,
    );
    builder.add_file(
        "/root/.profile",
        b"# Ristux root profile\nexport user_profile=profile-root\n".to_vec(),
        0o600,
        0,
        0,
    );
    builder.add_file(
        "/home/alice/.profile",
        b"# Ristux user profile\nexport user_profile=profile-alice\n".to_vec(),
        0o644,
        1000,
        1000,
    );
    if args.len() >= 6 {
        builder.add_file(
            "/boot/ristux.elf",
            fs::read(&args[3]).expect("read installed kernel"),
            0o644,
            0,
            0,
        );
        builder.add_file(
            "/boot/initrd.bin",
            fs::read(&args[4]).expect("read installed initrd"),
            0o644,
            0,
            0,
        );
        builder.add_file(
            "/boot/grub/grub.cfg",
            fs::read(&args[5]).expect("read installed grub cfg"),
            0o644,
            0,
            0,
        );
    }

    builder.finish(&output);
}

fn add_manifest_file(
    builder: &mut Builder,
    installed_file_checksums: &mut BTreeMap<String, u64>,
    path: &str,
    data: Vec<u8>,
) {
    let mode = manifest_file_mode(path);
    installed_file_checksums.insert(String::from(path), checksum(&data));
    builder.add_file(path, data, mode, 0, 0);
}

fn manifest_file_mode(path: &str) -> u16 {
    if ["/bin/su", "/bin/sudo", "/bin/passwd"].contains(&path) {
        0o4755
    } else if path.contains("/bin/")
        || path.contains("/sbin/")
        || (path.starts_with("/lib/") && path.contains(".so"))
    {
        0o755
    } else {
        0o644
    }
}

fn collect_tree_files(source: &Path, prefix: &str) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    collect_tree_files_inner(source, source, prefix.trim_end_matches('/'), &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

fn collect_tree_files_inner(
    root: &Path,
    current: &Path,
    prefix: &str,
    files: &mut Vec<(String, Vec<u8>)>,
) {
    let mut entries = fs::read_dir(current)
        .unwrap_or_else(|err| panic!("read package tree {}: {}", current.display(), err))
        .map(|entry| entry.expect("read package tree entry"))
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.path());
    for entry in entries {
        let path = entry.path();
        let kind = entry
            .file_type()
            .unwrap_or_else(|err| panic!("stat package tree {}: {}", path.display(), err));
        if kind.is_dir() {
            collect_tree_files_inner(root, &path, prefix, files);
        } else if kind.is_file() {
            let relative = path
                .strip_prefix(root)
                .expect("package tree path escaped root")
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            let target = if prefix.is_empty() {
                format!("/{}", relative)
            } else {
                format!("{}/{}", prefix, relative)
            };
            files.push((
                target,
                fs::read(&path)
                    .unwrap_or_else(|err| panic!("read package tree {}: {}", path.display(), err)),
            ));
        }
    }
}

fn metadata_block_count(entry: &Entry) -> usize {
    let indirect_data = entry.data_blocks.len().saturating_sub(12);
    let single = usize::from(entry.indirect_block.is_some());
    let double_data = indirect_data
        .saturating_sub(POINTERS_PER_BLOCK)
        .min(POINTERS_PER_DOUBLE);
    let double = usize::from(entry.double_indirect_block.is_some());
    let double_children = double_data.div_ceil(POINTERS_PER_BLOCK);
    let triple_data = indirect_data
        .saturating_sub(POINTERS_PER_BLOCK)
        .saturating_sub(POINTERS_PER_DOUBLE);
    let triple = usize::from(entry.triple_indirect_block.is_some());
    let triple_double_children = triple_data.div_ceil(POINTERS_PER_DOUBLE);
    let triple_indirect_children = triple_data.div_ceil(POINTERS_PER_BLOCK);
    single + double + double_children + triple + triple_double_children + triple_indirect_children
}

fn parse_package_options(options: &[&str]) -> (Vec<String>, String) {
    let mut dependencies = Vec::new();
    let mut post_install = String::new();
    for option in options {
        if let Some(value) = option.strip_prefix("deps=") {
            dependencies = value
                .split(',')
                .filter(|dep| !dep.is_empty())
                .map(str::to_owned)
                .collect();
        } else if let Some(value) = option.strip_prefix("post-install=") {
            post_install = value.to_owned();
        } else {
            panic!("unknown package option {}", option);
        }
    }
    (dependencies, post_install)
}

fn add_package_metadata(builder: &mut Builder, packages: &[PackageEntry]) {
    let mut names = packages
        .iter()
        .map(|package| package.name.clone())
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();

    for name in names {
        let mut entries = packages
            .iter()
            .filter(|package| package.name == name)
            .collect::<Vec<_>>();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let first = entries[0];
        let version = &first.version;
        let dependencies = &first.dependencies;
        let post_install = &first.post_install;

        let mut file_list = String::new();
        for entry in &entries {
            if entry.version != *version {
                panic!("package {} has mixed versions", name);
            }
            if entry.dependencies != *dependencies {
                panic!("package {} has mixed dependencies", name);
            }
            if entry.post_install != *post_install {
                panic!("package {} has mixed post-install hooks", name);
            }
            file_list.push_str(&entry.path);
            file_list.push('\n');
        }

        let mut dependency_list = String::new();
        for dependency in dependencies {
            dependency_list.push_str(dependency);
            dependency_list.push('\n');
        }

        let base = format!("/pkg/db/{}", name);
        builder.add_file(
            &format!("{}/version", base),
            format!("{}\n", version).into_bytes(),
            0o644,
            0,
            0,
        );
        builder.add_file(
            &format!("{}/files", base),
            file_list.into_bytes(),
            0o644,
            0,
            0,
        );
        builder.add_file(
            &format!("{}/dependencies", base),
            dependency_list.into_bytes(),
            0o644,
            0,
            0,
        );
        builder.add_file(
            &format!("{}/post-install", base),
            format!("{}\n", post_install).into_bytes(),
            0o644,
            0,
            0,
        );
    }
}

fn package_index(packages: &[PackageEntry], files: &BTreeMap<String, u64>) -> String {
    let mut output = String::from("# name version path checksum\n");
    for package in packages {
        let checksum = files.get(&package.path).unwrap_or_else(|| {
            panic!(
                "package {} references missing {}",
                package.name, package.path
            )
        });
        output.push_str(&format!(
            "{} {} {} {:016x}\n",
            package.name, package.version, package.path, *checksum
        ));
    }
    output
}

fn checksum(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

fn put_u16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn set_bitmap_bit(buf: &mut [u8], index: usize) {
    buf[index / 8] |= 1 << (index % 8);
}

fn align4(value: usize) -> usize {
    (value + 3) & !3
}

fn parent_path(path: &str) -> String {
    if path == "/" {
        return String::from("/");
    }
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => String::from("/"),
        Some(index) => String::from(&trimmed[..index]),
    }
}

fn file_name(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .to_owned()
}
