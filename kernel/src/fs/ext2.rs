use alloc::{collections::BTreeMap, format, string::String, vec, vec::Vec};

use crate::{
    security::{Access, Credentials, FileMetadata, FileMode},
    storage::block,
};

/// File types in directory entries.
const SUPPORTED_INCOMPAT: u32 = 0x2;
/// Superblock copies in only some groups, and files over 2 GiB.
const SUPPORTED_RO_COMPAT: u32 = 0x1 | 0x2;
const EXT2_MAGIC: u16 = 0xEF53;
const EXT2_ROOT_INO: u32 = 2;
const EXT2_N_BLOCKS: usize = 15;
const EXT2_DIRECT_BLOCKS: usize = 12;
const EXT2_S_IFMT: u16 = 0o170000;
const EXT2_S_IFREG: u16 = 0o100000;
const EXT2_S_IFDIR: u16 = 0o040000;
const EXT2_S_IFLNK: u16 = 0o120000;
const EXT2_FT_REG_FILE: u8 = 1;
const EXT2_FT_DIR: u8 = 2;
const EXT2_FT_SYMLINK: u8 = 7;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Ext2Error {
    InvalidSuperblock,
    NotFound,
    PermissionDenied,
    NotDirectory,
    NotFile,
    AlreadyExists,
    TooManyLinks,
    NoSpace,
    DirectoryFull,
    OutOfMemory,
    IoError,
    Unsupported,
}

#[derive(Clone)]
pub struct Ext2Fs {
    start_sector: u64,
    block_size: usize,
    blocks_count: u32,
    /// Where the first group starts: 1 with 1 KiB blocks, otherwise 0.
    first_block: u32,
    inodes_count: u32,
    blocks_per_group: u32,
    inodes_per_group: u32,
    inode_size: usize,
    groups: Vec<BlockGroup>,
    /// All groups before this one are full.
    first_free_group: usize,
    /// First and last group whose counts differ from the disk.
    changed_groups: Option<(usize, usize)>,
    root_ino: u32,
    /// How often each file or directory is open. One that is deleted while open
    /// keeps its contents until it is closed.
    open: BTreeMap<u32, usize>,
}

#[derive(Clone, Copy)]
struct BlockGroup {
    block_bitmap: u32,
    inode_bitmap: u32,
    inode_table: u32,
    free_blocks: u16,
    free_inodes: u16,
    directories: u16,
}

#[derive(Clone)]
struct Inode {
    mode: u16,
    uid: u32,
    gid: u32,
    size: u64,
    atime: u32,
    ctime: u32,
    mtime: u32,
    links: u16,
    blocks: [u32; EXT2_N_BLOCKS],
}

impl Inode {
    fn unused() -> Self {
        Self {
            mode: 0,
            uid: 0,
            gid: 0,
            size: 0,
            atime: 0,
            ctime: 0,
            mtime: 0,
            links: 0,
            blocks: [0; EXT2_N_BLOCKS],
        }
    }

    fn empty_file(uid: u32, gid: u32, mode: u16) -> Self {
        let now = current_ext2_time();
        Self {
            mode: EXT2_S_IFREG | (mode & 0o7777),
            uid,
            gid,
            size: 0,
            atime: now,
            ctime: now,
            mtime: now,
            links: 1,
            blocks: [0; EXT2_N_BLOCKS],
        }
    }

    fn empty_dir(uid: u32, gid: u32, mode: u16, block: u32, block_size: usize) -> Self {
        let mut blocks = [0; EXT2_N_BLOCKS];
        blocks[0] = block;
        let now = current_ext2_time();
        Self {
            mode: EXT2_S_IFDIR | (mode & 0o7777),
            uid,
            gid,
            size: block_size as u64,
            atime: now,
            ctime: now,
            mtime: now,
            links: 2,
            blocks,
        }
    }

    fn empty_symlink(uid: u32, gid: u32) -> Self {
        let now = current_ext2_time();
        Self {
            mode: EXT2_S_IFLNK | 0o777,
            uid,
            gid,
            size: 0,
            atime: now,
            ctime: now,
            mtime: now,
            links: 1,
            blocks: [0; EXT2_N_BLOCKS],
        }
    }
}

fn increment_links(inode: &mut Inode) -> Result<(), Ext2Error> {
    inode.links = inode.links.checked_add(1).ok_or(Ext2Error::TooManyLinks)?;
    inode.ctime = current_ext2_time();
    Ok(())
}

#[derive(Clone)]
struct DirEntry {
    ino: u32,
    name: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ext2NodeKind {
    File,
    Directory,
    Symlink,
}

#[derive(Clone, Copy, Debug)]
pub struct Ext2Metadata {
    pub kind: Ext2NodeKind,
    pub metadata: FileMetadata,
    pub size: u64,
    pub links: u16,
    pub mtime: u64,
}

impl Ext2Fs {
    pub fn mount() -> Result<Self, Ext2Error> {
        Self::mount_at(0)
    }

    pub fn mount_at(start_sector: u64) -> Result<Self, Ext2Error> {
        let mut superblock = [0u8; 1024];
        block::read_sectors(start_sector + 2, 2, &mut superblock)
            .map_err(|_| Ext2Error::IoError)?;
        let magic = le_u16(&superblock, 56);
        if magic != EXT2_MAGIC {
            crate::println!("Ext2 superblock magic read {:#x}.", magic);
            return Err(Ext2Error::InvalidSuperblock);
        }

        let inodes_count = le_u32(&superblock, 0);
        let blocks_count = le_u32(&superblock, 4);
        let log_block_size = le_u32(&superblock, 24);
        if log_block_size > 2 {
            return Err(Ext2Error::Unsupported);
        }
        let block_size = 1024usize << log_block_size;
        let blocks_per_group = le_u32(&superblock, 32);
        let inodes_per_group = le_u32(&superblock, 40);
        let first_block = le_u32(&superblock, 20);
        // A bitmap fills one block at most.
        let bits_per_block = block_size as u32 * 8;
        if !(1..=bits_per_block).contains(&blocks_per_group)
            || !(1..=bits_per_block).contains(&inodes_per_group)
            || first_block >= blocks_count
        {
            crate::println!(
                "Ext2 superblock invalid groups: blocks/group {}, inodes/group {}.",
                blocks_per_group,
                inodes_per_group
            );
            return Err(Ext2Error::InvalidSuperblock);
        }
        let rev_level = le_u32(&superblock, 76);
        // Writing to a filesystem with unknown features, such as ext4, would
        // damage it.
        if rev_level >= 1
            && (le_u32(&superblock, 96) & !SUPPORTED_INCOMPAT != 0
                || le_u32(&superblock, 100) & !SUPPORTED_RO_COMPAT != 0)
        {
            crate::println!("Ext2: the filesystem uses unsupported features; not mounted.");
            return Err(Ext2Error::Unsupported);
        }
        let inode_size = if rev_level >= 1 {
            le_u16(&superblock, 88).max(128) as usize
        } else {
            128
        };

        let group_count = (blocks_count - first_block).div_ceil(blocks_per_group) as usize;
        let desc_table_block = first_block + 1;
        let desc_bytes = group_count * 32;
        let desc_blocks = desc_bytes.div_ceil(block_size);
        let mut desc_data = Vec::new();
        for block in 0..desc_blocks {
            let mut bytes = vec![0u8; block_size];
            read_block_sized(
                start_sector,
                desc_table_block as u64 + block as u64,
                block_size,
                &mut bytes,
            )?;
            desc_data.extend_from_slice(&bytes);
        }

        let mut groups = Vec::with_capacity(group_count);
        for group in 0..group_count {
            let offset = group * 32;
            groups.push(BlockGroup {
                block_bitmap: le_u32(&desc_data, offset),
                inode_bitmap: le_u32(&desc_data, offset + 4),
                inode_table: le_u32(&desc_data, offset + 8),
                free_blocks: le_u16(&desc_data, offset + 12),
                free_inodes: le_u16(&desc_data, offset + 14),
                directories: le_u16(&desc_data, offset + 16),
            });
        }

        Ok(Self {
            start_sector,
            block_size,
            blocks_count,
            first_block,
            inodes_count,
            blocks_per_group,
            inodes_per_group,
            inode_size,
            groups,
            first_free_group: 0,
            changed_groups: None,
            root_ino: EXT2_ROOT_INO,
            open: BTreeMap::new(),
        })
    }

    /// Finds a file or directory and keeps it until `release`. An open file must
    /// be used by its number: another file may take its path.
    pub fn open(&mut self, path: &str) -> Result<u32, Ext2Error> {
        let (ino, _) = self.lookup_path(path)?;
        self.retain(ino);
        Ok(ino)
    }

    pub fn retain(&mut self, ino: u32) {
        *self.open.entry(ino).or_insert(0) += 1;
    }

    pub fn release(&mut self, ino: u32) -> Result<(), Ext2Error> {
        let Some(count) = self.open.get_mut(&ino) else {
            return Ok(());
        };
        *count -= 1;
        if *count > 0 {
            return Ok(());
        }
        self.open.remove(&ino);
        let inode = self.read_inode(ino)?;
        if inode.links == 0 {
            self.remove_inode(ino, inode)?;
        }
        Ok(())
    }

    /// Deletes a file or directory that has no name any more, or leaves that to
    /// `release` if it is open.
    fn remove_inode(&mut self, ino: u32, mut inode: Inode) -> Result<(), Ext2Error> {
        if self.open.contains_key(&ino) {
            inode.links = 0;
            return self.write_inode(ino, &inode);
        }
        self.free_inode_blocks(&inode)?;
        self.free_inode(ino, inode.is_dir())
    }

    pub fn read_file(&self, path: &str) -> Result<Vec<u8>, Ext2Error> {
        self.read_open_file(self.lookup_path(path)?.0)
    }

    pub fn read_open_file(&self, ino: u32) -> Result<Vec<u8>, Ext2Error> {
        let inode = self.read_inode(ino)?;
        if !inode.is_file() {
            return Err(Ext2Error::NotFile);
        }
        self.read_inode_data(&inode)
    }

    pub fn read_open_file_range(
        &self,
        ino: u32,
        offset: usize,
        output: &mut [u8],
    ) -> Result<usize, Ext2Error> {
        let inode = self.read_inode(ino)?;
        if !inode.is_file() {
            return Err(Ext2Error::NotFile);
        }
        self.read_inode_range(&inode, offset, output)
    }

    pub fn write_open_file(&mut self, ino: u32, data: &[u8]) -> Result<(), Ext2Error> {
        let mut inode = self.read_inode(ino)?;
        if !inode.is_file() {
            return Err(Ext2Error::NotFile);
        }
        self.write_inode_data(ino, &mut inode, data)?;
        self.write_inode(ino, &inode)
    }

    pub fn list_dir(&self, path: &str) -> Result<Vec<String>, Ext2Error> {
        self.list_open_dir(self.lookup_path(path)?.0)
    }

    pub fn list_open_dir(&self, ino: u32) -> Result<Vec<String>, Ext2Error> {
        let names = self.open_dir_entries(ino)?.into_iter();
        Ok(names.map(|entry| entry.name).collect())
    }

    /// Names in a directory, and what they are.
    pub fn list_open_dir_kinds(&self, ino: u32) -> Result<Vec<(String, Ext2NodeKind)>, Ext2Error> {
        self.open_dir_entries(ino)?
            .into_iter()
            .map(|entry| Ok((entry.name, self.open_metadata(entry.ino)?.kind)))
            .collect()
    }

    fn open_dir_entries(&self, ino: u32) -> Result<Vec<DirEntry>, Ext2Error> {
        let inode = self.read_inode(ino)?;
        if !inode.is_dir() {
            return Err(Ext2Error::NotDirectory);
        }
        let mut entries = self.read_dir_entries(&inode)?;
        entries.retain(|entry| entry.name != "." && entry.name != "..");
        Ok(entries)
    }

    pub fn metadata(&self, path: &str) -> Result<Ext2Metadata, Ext2Error> {
        self.metadata_inner(path, true)
    }

    pub fn lstat_metadata(&self, path: &str) -> Result<Ext2Metadata, Ext2Error> {
        self.metadata_inner(path, false)
    }

    fn metadata_inner(&self, path: &str, follow_symlink: bool) -> Result<Ext2Metadata, Ext2Error> {
        let (_ino, inode) = if follow_symlink {
            self.lookup_path(path)?
        } else {
            self.lookup_path_no_follow(path)?
        };
        Self::describe(&inode)
    }

    pub fn open_metadata(&self, ino: u32) -> Result<Ext2Metadata, Ext2Error> {
        Self::describe(&self.read_inode(ino)?)
    }

    fn describe(inode: &Inode) -> Result<Ext2Metadata, Ext2Error> {
        let kind = if inode.is_dir() {
            Ext2NodeKind::Directory
        } else if inode.is_file() {
            Ext2NodeKind::File
        } else if inode.is_symlink() {
            Ext2NodeKind::Symlink
        } else {
            return Err(Ext2Error::Unsupported);
        };
        Ok(Ext2Metadata {
            kind,
            metadata: inode.metadata(),
            size: inode.size,
            links: inode.links,
            mtime: u64::from(inode.mtime),
        })
    }

    pub fn symlink(
        &mut self,
        target: &str,
        link_path: &str,
        uid: u32,
        gid: u32,
    ) -> Result<(), Ext2Error> {
        if self.lookup_path_no_follow(link_path).is_ok() {
            return Err(Ext2Error::AlreadyExists);
        }
        let (parent_path, name) = split_parent_name(link_path)?;
        let (parent_ino, parent) = self.lookup_path(&parent_path)?;
        if !parent.is_dir() {
            return Err(Ext2Error::NotDirectory);
        }

        let ino = self.allocate_inode(false)?;
        let mut inode = Inode::empty_symlink(uid, gid);
        if let Err(err) = self.write_inode_data(ino, &mut inode, target.as_bytes()) {
            let _ = self.free_inode(ino, false);
            return Err(err);
        }
        if let Err(err) = self.write_inode(ino, &inode) {
            let _ = self.free_inode_blocks(&inode);
            let _ = self.free_inode(ino, false);
            return Err(err);
        }
        if let Err(err) = self.insert_dir_entry(parent_ino, &parent, ino, &name, EXT2_FT_SYMLINK) {
            let _ = self.free_inode_blocks(&inode);
            let _ = self.free_inode(ino, false);
            return Err(err);
        }
        Ok(())
    }

    pub fn readlink(&self, path: &str) -> Result<Vec<u8>, Ext2Error> {
        let (_ino, inode) = self.lookup_path_no_follow(path)?;
        if !inode.is_symlink() {
            return Err(Ext2Error::NotFile);
        }
        self.read_inode_data(&inode)
    }

    pub fn create_file(
        &mut self,
        path: &str,
        uid: u32,
        gid: u32,
        mode: u16,
    ) -> Result<(), Ext2Error> {
        if self.lookup_path(path).is_ok() {
            return Err(Ext2Error::AlreadyExists);
        }
        let (parent_path, name) = split_parent_name(path)?;
        let (parent_ino, parent) = self.lookup_path(&parent_path)?;
        if !parent.is_dir() {
            return Err(Ext2Error::NotDirectory);
        }

        let ino = self.allocate_inode(false)?;
        let inode = Inode::empty_file(uid, gid, mode);
        self.write_inode(ino, &inode)?;
        if let Err(err) = self.insert_dir_entry(parent_ino, &parent, ino, &name, EXT2_FT_REG_FILE) {
            let _ = self.free_inode(ino, false);
            return Err(err);
        }
        Ok(())
    }

    pub fn create_dir(
        &mut self,
        path: &str,
        uid: u32,
        gid: u32,
        mode: u16,
    ) -> Result<(), Ext2Error> {
        if self.lookup_path(path).is_ok() {
            return Err(Ext2Error::AlreadyExists);
        }
        let (parent_path, name) = split_parent_name(path)?;
        let (parent_ino, mut parent) = self.lookup_path(&parent_path)?;
        if !parent.is_dir() {
            return Err(Ext2Error::NotDirectory);
        }
        increment_links(&mut parent)?;

        let ino = self.allocate_inode(true)?;
        let block = match self.allocate_block() {
            Ok(block) => block,
            Err(err) => {
                let _ = self.free_inode(ino, true);
                return Err(err);
            }
        };
        if let Err(err) = self.write_dir_block(block, ino, parent_ino) {
            let _ = self.free_block(block);
            let _ = self.free_inode(ino, true);
            return Err(err);
        }
        let inode = Inode::empty_dir(uid, gid, mode, block, self.block_size);
        if let Err(err) = self.write_inode(ino, &inode) {
            let _ = self.free_block(block);
            let _ = self.free_inode(ino, true);
            return Err(err);
        }
        if let Err(err) = self.insert_dir_entry(parent_ino, &parent, ino, &name, EXT2_FT_DIR) {
            let _ = self.free_inode_blocks(&inode);
            let _ = self.free_inode(ino, true);
            return Err(err);
        }
        self.write_inode(parent_ino, &parent)
    }

    pub fn truncate_file(&mut self, path: &str) -> Result<(), Ext2Error> {
        self.write_file(path, &[])
    }

    pub fn link(&mut self, old_path: &str, new_path: &str) -> Result<(), Ext2Error> {
        if self.lookup_path_no_follow(new_path).is_ok() {
            return Err(Ext2Error::AlreadyExists);
        }
        let (source_ino, mut source) = self.lookup_path(old_path)?;
        if !source.is_file() {
            return Err(Ext2Error::NotFile);
        }
        increment_links(&mut source)?;
        let (parent_path, name) = split_parent_name(new_path)?;
        let (parent_ino, parent) = self.lookup_path(&parent_path)?;
        if !parent.is_dir() {
            return Err(Ext2Error::NotDirectory);
        }
        self.insert_dir_entry(parent_ino, &parent, source_ino, &name, EXT2_FT_REG_FILE)?;
        self.write_inode(source_ino, &source)
    }

    pub fn unlink(&mut self, path: &str) -> Result<(), Ext2Error> {
        let (parent_path, name) = split_parent_name(path)?;
        let (_ino, mut inode) = self.lookup_path_no_follow(path)?;
        if !inode.is_file() && !inode.is_symlink() {
            return Err(Ext2Error::NotFile);
        }
        let (_parent_ino, parent) = self.lookup_path(&parent_path)?;
        if !parent.is_dir() {
            return Err(Ext2Error::NotDirectory);
        }
        let removed_ino = self.remove_dir_entry(&parent, &name)?;
        if inode.links > 1 {
            inode.links -= 1;
            inode.ctime = current_ext2_time();
            self.write_inode(removed_ino, &inode)
        } else {
            self.remove_inode(removed_ino, inode)
        }
    }

    pub fn rmdir(&mut self, path: &str) -> Result<(), Ext2Error> {
        if path == "/" {
            return Err(Ext2Error::Unsupported);
        }
        let (parent_path, name) = split_parent_name(path)?;
        let (ino, inode) = self.lookup_path(path)?;
        if !inode.is_dir() {
            return Err(Ext2Error::NotDirectory);
        }
        if !self.is_empty_dir(&inode)? {
            return Err(Ext2Error::Unsupported);
        }
        let (parent_ino, mut parent) = self.lookup_path(&parent_path)?;
        if !parent.is_dir() {
            return Err(Ext2Error::NotDirectory);
        }
        let removed_ino = self.remove_dir_entry(&parent, &name)?;
        if removed_ino != ino {
            return Err(Ext2Error::IoError);
        }
        self.remove_inode(ino, inode)?;
        parent.links = parent.links.saturating_sub(1).max(2);
        self.write_inode(parent_ino, &parent)
    }

    pub fn rename(&mut self, old_path: &str, new_path: &str) -> Result<(), Ext2Error> {
        if old_path == new_path {
            return Ok(());
        }
        if old_path == "/" || new_path == "/" {
            return Err(Ext2Error::Unsupported);
        }
        if self.lookup_path_no_follow(new_path).is_ok() {
            let (old_ino, _old_inode) = self.lookup_path_no_follow(old_path)?;
            let (new_ino, new_inode) = self.lookup_path_no_follow(new_path)?;
            if new_ino == old_ino {
                let (old_parent_path, old_name) = split_parent_name(old_path)?;
                let (_old_parent_ino, old_parent) = self.lookup_path(&old_parent_path)?;
                let _ = self.remove_dir_entry(&old_parent, &old_name)?;
                return Ok(());
            }
            if !new_inode.is_file() && !new_inode.is_symlink() {
                return Err(Ext2Error::NotFile);
            }
            self.unlink(new_path)?;
        }

        let (old_parent_path, old_name) = split_parent_name(old_path)?;
        let (new_parent_path, new_name) = split_parent_name(new_path)?;
        let (old_ino, old_inode) = self.lookup_path_no_follow(old_path)?;
        if old_inode.is_dir() && old_parent_path != new_parent_path {
            return Err(Ext2Error::Unsupported);
        }
        let (_old_parent_ino, old_parent) = self.lookup_path(&old_parent_path)?;
        let (new_parent_ino, new_parent) = self.lookup_path(&new_parent_path)?;
        if !old_parent.is_dir() || !new_parent.is_dir() {
            return Err(Ext2Error::NotDirectory);
        }
        let file_type = if old_inode.is_dir() {
            EXT2_FT_DIR
        } else if old_inode.is_file() {
            EXT2_FT_REG_FILE
        } else if old_inode.is_symlink() {
            EXT2_FT_SYMLINK
        } else {
            return Err(Ext2Error::Unsupported);
        };
        self.insert_dir_entry(new_parent_ino, &new_parent, old_ino, &new_name, file_type)?;
        let removed_ino = self.remove_dir_entry(&old_parent, &old_name)?;
        if removed_ino == old_ino {
            Ok(())
        } else {
            Err(Ext2Error::IoError)
        }
    }

    pub fn chmod(&mut self, path: &str, mode: u16) -> Result<(), Ext2Error> {
        self.chmod_open(self.lookup_path(path)?.0, mode)
    }

    pub fn chmod_open(&mut self, ino: u32, mode: u16) -> Result<(), Ext2Error> {
        let mut inode = self.read_inode(ino)?;
        inode.mode = (inode.mode & EXT2_S_IFMT) | (mode & 0o7777);
        inode.ctime = current_ext2_time();
        self.write_inode(ino, &inode)
    }

    pub fn chown(&mut self, path: &str, uid: u32, gid: u32) -> Result<(), Ext2Error> {
        self.chown_open(self.lookup_path(path)?.0, uid, gid)
    }

    pub fn chown_open(&mut self, ino: u32, uid: u32, gid: u32) -> Result<(), Ext2Error> {
        let mut inode = self.read_inode(ino)?;
        if uid != u32::MAX {
            inode.uid = uid;
        }
        if gid != u32::MAX {
            inode.gid = gid;
        }
        if inode.is_file() {
            inode.mode = inode.mode & EXT2_S_IFMT | inode.metadata().without_privileges();
        }
        inode.ctime = current_ext2_time();
        self.write_inode(ino, &inode)
    }

    pub fn set_mtime(&mut self, path: &str, mtime: u64) -> Result<(), Ext2Error> {
        let (ino, mut inode) = self.lookup_path(path)?;
        inode.mtime = mtime.min(u64::from(u32::MAX)) as u32;
        inode.ctime = current_ext2_time();
        self.write_inode(ino, &inode)
    }

    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<(), Ext2Error> {
        self.write_open_file(self.lookup_path(path)?.0, data)
    }

    fn write_inode_data(
        &mut self,
        _ino: u32,
        inode: &mut Inode,
        data: &[u8],
    ) -> Result<(), Ext2Error> {
        self.free_inode_blocks(inode)?;
        let blocks_needed = data.len().div_ceil(self.block_size);
        let pointers_per_block = self.block_size / 4;
        let pointers_per_double = pointers_per_block * pointers_per_block;
        let max_blocks = EXT2_DIRECT_BLOCKS
            + pointers_per_block
            + pointers_per_double
            + pointers_per_double * pointers_per_block;
        if blocks_needed > max_blocks {
            return Err(Ext2Error::Unsupported);
        }

        let mut data_blocks = Vec::with_capacity(blocks_needed);
        for index in 0..blocks_needed {
            let block = self.allocate_block()?;
            let start = index * self.block_size;
            let end = (start + self.block_size).min(data.len());
            self.write_data_block(block, &data[start..end])?;
            data_blocks.push(block);
        }

        inode.blocks = [0; EXT2_N_BLOCKS];
        for (index, block) in data_blocks.iter().take(EXT2_DIRECT_BLOCKS).enumerate() {
            inode.blocks[index] = *block;
        }
        let indirect_count = data_blocks
            .len()
            .saturating_sub(EXT2_DIRECT_BLOCKS)
            .min(pointers_per_block);
        if indirect_count > 0 {
            let indirect = self.allocate_block()?;
            let mut indirect_data = vec![0u8; self.block_size];
            for (index, block) in data_blocks
                .iter()
                .skip(EXT2_DIRECT_BLOCKS)
                .take(indirect_count)
                .enumerate()
            {
                put_u32(&mut indirect_data, index * 4, *block);
            }
            self.write_block_sized(indirect as u64, &indirect_data)?;
            inode.blocks[12] = indirect;
        }
        let double_start = EXT2_DIRECT_BLOCKS + indirect_count;
        let double_count = data_blocks
            .len()
            .saturating_sub(double_start)
            .min(pointers_per_double);
        if double_count > 0 {
            let double_indirect = self.allocate_block()?;
            let mut double_data = vec![0u8; self.block_size];
            let double_end = double_start + double_count;
            for (index, chunk) in data_blocks[double_start..double_end]
                .chunks(pointers_per_block)
                .enumerate()
            {
                let indirect = self.allocate_block()?;
                let mut indirect_data = vec![0u8; self.block_size];
                for (block_index, block) in chunk.iter().enumerate() {
                    put_u32(&mut indirect_data, block_index * 4, *block);
                }
                self.write_block_sized(indirect as u64, &indirect_data)?;
                put_u32(&mut double_data, index * 4, indirect);
            }
            self.write_block_sized(double_indirect as u64, &double_data)?;
            inode.blocks[13] = double_indirect;
        }
        let triple_start = double_start + double_count;
        if data_blocks.len() > triple_start {
            let triple_indirect = self.allocate_block()?;
            let mut triple_data = vec![0u8; self.block_size];
            for (double_index, double_chunk) in data_blocks[triple_start..]
                .chunks(pointers_per_double)
                .enumerate()
            {
                let double_indirect = self.allocate_block()?;
                let mut double_data = vec![0u8; self.block_size];
                for (indirect_index, chunk) in double_chunk.chunks(pointers_per_block).enumerate() {
                    let indirect = self.allocate_block()?;
                    let mut indirect_data = vec![0u8; self.block_size];
                    for (block_index, block) in chunk.iter().enumerate() {
                        put_u32(&mut indirect_data, block_index * 4, *block);
                    }
                    self.write_block_sized(indirect as u64, &indirect_data)?;
                    put_u32(&mut double_data, indirect_index * 4, indirect);
                }
                self.write_block_sized(double_indirect as u64, &double_data)?;
                put_u32(&mut triple_data, double_index * 4, double_indirect);
            }
            self.write_block_sized(triple_indirect as u64, &triple_data)?;
            inode.blocks[14] = triple_indirect;
        }
        inode.size = data.len() as u64;
        let now = current_ext2_time();
        inode.mtime = now;
        inode.ctime = now;
        Ok(())
    }

    pub fn stats(&self) -> Ext2Stats {
        Ext2Stats {
            block_size: self.block_size,
            blocks_count: self.blocks_count,
            inodes_count: self.inodes_count,
            free_blocks_count: self.free_blocks(),
            free_inodes_count: self.free_inodes(),
            groups: self.groups.len(),
        }
    }

    fn lookup_path(&self, path: &str) -> Result<(u32, Inode), Ext2Error> {
        self.lookup_path_inner(path, true, None, 0)
    }

    /// Whether a user may pass through all directories that lead to a path. A
    /// path that does not exist is not an error here.
    pub fn check_search(
        &self,
        path: &str,
        follow_final_symlink: bool,
        user: Credentials,
    ) -> Result<(), Ext2Error> {
        match self.lookup_path_inner(path, follow_final_symlink, Some(user), 0) {
            Err(Ext2Error::PermissionDenied) => Err(Ext2Error::PermissionDenied),
            _ => Ok(()),
        }
    }

    fn lookup_path_no_follow(&self, path: &str) -> Result<(u32, Inode), Ext2Error> {
        self.lookup_path_inner(path, false, None, 0)
    }

    fn lookup_path_inner(
        &self,
        path: &str,
        follow_final_symlink: bool,
        searcher: Option<Credentials>,
        depth: usize,
    ) -> Result<(u32, Inode), Ext2Error> {
        if depth >= 8 {
            return Err(Ext2Error::NotFound);
        }
        let normalized = normalize_ext2_path(path)?;
        let mut ino = self.root_ino;
        let mut inode = self.read_inode(ino)?;
        let trimmed = normalized.trim_matches('/');
        if trimmed.is_empty() {
            return Ok((ino, inode));
        }

        let components = trimmed
            .split('/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        let mut walked = Vec::new();
        for (index, component) in components.iter().enumerate() {
            if !inode.is_dir() {
                return Err(Ext2Error::NotDirectory);
            }
            if searcher.is_some_and(|user| !inode.metadata().can_access(user, Access::Execute)) {
                return Err(Ext2Error::PermissionDenied);
            }
            let entries = self.read_dir_entries(&inode)?;
            let next = entries
                .iter()
                .find(|entry| entry.name == *component)
                .map(|entry| entry.ino)
                .ok_or(Ext2Error::NotFound)?;
            ino = next;
            inode = self.read_inode(ino)?;
            if inode.is_symlink() && (follow_final_symlink || index + 1 < components.len()) {
                let target = self.read_symlink_string(&inode)?;
                let parent = components_to_path(&walked);
                let mut next_path = if target.starts_with('/') {
                    String::from(target.as_str())
                } else {
                    join_ext2_path(&parent, target.as_str())
                };
                let remaining = components_to_path(&components[index + 1..]);
                if remaining != "/" {
                    next_path = join_ext2_path(&next_path, remaining.trim_start_matches('/'));
                }
                let next_path = normalize_ext2_path(&next_path)?;
                return self.lookup_path_inner(
                    &next_path,
                    follow_final_symlink,
                    searcher,
                    depth + 1,
                );
            }
            walked.push(*component);
        }

        Ok((ino, inode))
    }

    fn read_symlink_string(&self, inode: &Inode) -> Result<String, Ext2Error> {
        let bytes = self.read_inode_data(inode)?;
        core::str::from_utf8(&bytes)
            .map(String::from)
            .map_err(|_| Ext2Error::Unsupported)
    }

    fn read_inode(&self, ino: u32) -> Result<Inode, Ext2Error> {
        if ino == 0 || ino > self.inodes_count {
            return Err(Ext2Error::NotFound);
        }
        let index = ino - 1;
        let group_index = (index / self.inodes_per_group) as usize;
        let group = self.groups.get(group_index).ok_or(Ext2Error::NotFound)?;
        let local_index = (index % self.inodes_per_group) as usize;
        let byte_offset = local_index * self.inode_size;
        let block = group.inode_table as u64 + (byte_offset / self.block_size) as u64;
        let offset = byte_offset % self.block_size;
        let mut data = vec![0u8; self.block_size];
        self.read_block_sized(block, &mut data)?;
        if offset + 128 > data.len() {
            return Err(Ext2Error::IoError);
        }
        let raw = &data[offset..offset + 128];

        let mut blocks = [0u32; EXT2_N_BLOCKS];
        for (i, slot) in blocks.iter_mut().enumerate() {
            *slot = le_u32(raw, 40 + i * 4);
        }

        let size_low = le_u32(raw, 4) as u64;
        let size_high = if (le_u16(raw, 0) & EXT2_S_IFMT) == EXT2_S_IFREG {
            le_u32(raw, 108) as u64
        } else {
            0
        };
        let uid = u32::from(le_u16(raw, 2)) | (u32::from(le_u16(raw, 120)) << 16);
        let gid = u32::from(le_u16(raw, 24)) | (u32::from(le_u16(raw, 122)) << 16);

        Ok(Inode {
            mode: le_u16(raw, 0),
            uid,
            gid,
            size: size_low | (size_high << 32),
            atime: le_u32(raw, 8),
            ctime: le_u32(raw, 12),
            mtime: le_u32(raw, 16),
            links: le_u16(raw, 26),
            blocks,
        })
    }

    fn read_inode_data(&self, inode: &Inode) -> Result<Vec<u8>, Ext2Error> {
        let total_len = inode.size as usize;
        if total_len as u64 != inode.size {
            return Err(Ext2Error::Unsupported);
        }
        let mut out = Vec::new();
        out.try_reserve_exact(total_len)
            .map_err(|_| Ext2Error::OutOfMemory)?;
        out.resize(total_len, 0);
        let mut written = 0;
        if total_len == 0 {
            return Ok(out);
        }

        for block in inode.blocks[..EXT2_DIRECT_BLOCKS]
            .iter()
            .copied()
            .filter(|block| *block != 0)
        {
            self.read_data_block(block, &mut written, &mut out)?;
            if written == total_len {
                return Ok(out);
            }
        }

        if written < total_len && inode.blocks[12] != 0 {
            let mut indirect = vec![0u8; self.block_size];
            self.read_block_sized(inode.blocks[12] as u64, &mut indirect)?;
            for offset in (0..self.block_size).step_by(4) {
                let block = le_u32(&indirect, offset);
                if block == 0 {
                    continue;
                }
                self.read_data_block(block, &mut written, &mut out)?;
                if written == total_len {
                    return Ok(out);
                }
            }
        }
        if written < total_len && inode.blocks[13] != 0 {
            for indirect in self.read_indirect_blocks(inode.blocks[13])? {
                for block in self.read_indirect_blocks(indirect)? {
                    self.read_data_block(block, &mut written, &mut out)?;
                    if written == total_len {
                        return Ok(out);
                    }
                }
            }
        }
        if written < total_len && inode.blocks[14] != 0 {
            for double_indirect in self.read_indirect_blocks(inode.blocks[14])? {
                for indirect in self.read_indirect_blocks(double_indirect)? {
                    for block in self.read_indirect_blocks(indirect)? {
                        self.read_data_block(block, &mut written, &mut out)?;
                        if written == total_len {
                            return Ok(out);
                        }
                    }
                }
            }
        }

        if written == total_len {
            Ok(out)
        } else {
            Err(Ext2Error::Unsupported)
        }
    }

    fn read_inode_range(
        &self,
        inode: &Inode,
        offset: usize,
        output: &mut [u8],
    ) -> Result<usize, Ext2Error> {
        let total_len = inode.size as usize;
        if total_len as u64 != inode.size {
            return Err(Ext2Error::Unsupported);
        }
        if output.is_empty() || offset >= total_len {
            return Ok(0);
        }
        let target_len = output.len().min(total_len - offset);
        let target_end = offset
            .checked_add(target_len)
            .ok_or(Ext2Error::Unsupported)?;
        let mut logical_offset = 0usize;
        let mut copied = 0usize;

        for block in inode.blocks[..EXT2_DIRECT_BLOCKS].iter().copied() {
            if logical_offset >= target_end || copied == target_len {
                return Ok(copied);
            }
            self.copy_data_block_range(
                block,
                logical_offset,
                offset,
                target_len,
                &mut copied,
                output,
            )?;
            logical_offset = logical_offset
                .checked_add(self.block_size)
                .ok_or(Ext2Error::Unsupported)?;
        }

        for (block, level) in [
            (inode.blocks[12], 1u8),
            (inode.blocks[13], 2u8),
            (inode.blocks[14], 3u8),
        ] {
            if logical_offset >= target_end || copied == target_len {
                return Ok(copied);
            }
            self.copy_indirect_range(
                block,
                level,
                &mut logical_offset,
                offset,
                target_len,
                &mut copied,
                output,
            )?;
        }

        if copied == target_len {
            Ok(copied)
        } else {
            Err(Ext2Error::Unsupported)
        }
    }

    fn read_data_block(
        &self,
        block: u32,
        written: &mut usize,
        out: &mut [u8],
    ) -> Result<(), Ext2Error> {
        if *written >= out.len() {
            return Ok(());
        }
        let count = (out.len() - *written).min(self.block_size);
        if count == self.block_size {
            self.read_block_sized(block as u64, &mut out[*written..*written + count])?;
        } else {
            let mut data = Vec::new();
            data.try_reserve_exact(self.block_size)
                .map_err(|_| Ext2Error::OutOfMemory)?;
            data.resize(self.block_size, 0);
            self.read_block_sized(block as u64, &mut data)?;
            out[*written..*written + count].copy_from_slice(&data[..count]);
        }
        *written += count;
        Ok(())
    }

    fn copy_indirect_range(
        &self,
        block: u32,
        level: u8,
        logical_offset: &mut usize,
        read_offset: usize,
        target_len: usize,
        copied: &mut usize,
        output: &mut [u8],
    ) -> Result<(), Ext2Error> {
        if level == 0 {
            return Err(Ext2Error::Unsupported);
        }
        let target_end = read_offset
            .checked_add(target_len)
            .ok_or(Ext2Error::Unsupported)?;
        if *logical_offset >= target_end || *copied == target_len {
            return Ok(());
        }
        if block == 0 {
            *logical_offset = (*logical_offset)
                .checked_add(self.indirect_span_bytes(level)?)
                .ok_or(Ext2Error::Unsupported)?;
            return Ok(());
        }

        let entries = self.read_indirect_entries(block)?;
        for entry in entries {
            if *logical_offset >= target_end || *copied == target_len {
                return Ok(());
            }
            if level == 1 {
                self.copy_data_block_range(
                    entry,
                    *logical_offset,
                    read_offset,
                    target_len,
                    copied,
                    output,
                )?;
                *logical_offset = (*logical_offset)
                    .checked_add(self.block_size)
                    .ok_or(Ext2Error::Unsupported)?;
            } else if entry == 0 {
                *logical_offset = (*logical_offset)
                    .checked_add(self.indirect_span_bytes(level - 1)?)
                    .ok_or(Ext2Error::Unsupported)?;
            } else {
                self.copy_indirect_range(
                    entry,
                    level - 1,
                    logical_offset,
                    read_offset,
                    target_len,
                    copied,
                    output,
                )?;
            }
        }
        Ok(())
    }

    fn copy_data_block_range(
        &self,
        block: u32,
        block_start: usize,
        read_offset: usize,
        target_len: usize,
        copied: &mut usize,
        output: &mut [u8],
    ) -> Result<(), Ext2Error> {
        let target_end = read_offset
            .checked_add(target_len)
            .ok_or(Ext2Error::Unsupported)?;
        let block_end = block_start
            .checked_add(self.block_size)
            .ok_or(Ext2Error::Unsupported)?;
        if block_end <= read_offset || block_start >= target_end {
            return Ok(());
        }

        let source_start = if read_offset > block_start {
            read_offset - block_start
        } else {
            0
        };
        let source_end = if target_end < block_end {
            target_end - block_start
        } else {
            self.block_size
        };
        if source_end <= source_start {
            return Ok(());
        }
        let count = source_end - source_start;
        let output_offset = block_start
            .checked_add(source_start)
            .and_then(|absolute| absolute.checked_sub(read_offset))
            .ok_or(Ext2Error::Unsupported)?;
        let out = &mut output[output_offset..output_offset + count];

        if block == 0 {
            for byte in out.iter_mut() {
                *byte = 0;
            }
        } else if source_start == 0 && count == self.block_size {
            self.read_block_sized(block as u64, out)?;
        } else {
            let mut data = Vec::new();
            data.try_reserve_exact(self.block_size)
                .map_err(|_| Ext2Error::OutOfMemory)?;
            data.resize(self.block_size, 0);
            self.read_block_sized(block as u64, &mut data)?;
            out.copy_from_slice(&data[source_start..source_end]);
        }

        *copied = (*copied).checked_add(count).ok_or(Ext2Error::Unsupported)?;
        Ok(())
    }

    fn indirect_span_bytes(&self, level: u8) -> Result<usize, Ext2Error> {
        let entries_per_block = self.block_size / 4;
        let mut span = self.block_size;
        for _ in 0..level {
            span = span
                .checked_mul(entries_per_block)
                .ok_or(Ext2Error::Unsupported)?;
        }
        Ok(span)
    }

    fn read_indirect_entries(&self, block: u32) -> Result<Vec<u32>, Ext2Error> {
        let mut indirect = vec![0u8; self.block_size];
        self.read_block_sized(block as u64, &mut indirect)?;
        let entry_count = self.block_size / 4;
        let mut blocks = Vec::new();
        blocks
            .try_reserve_exact(entry_count)
            .map_err(|_| Ext2Error::OutOfMemory)?;
        for offset in (0..self.block_size).step_by(4) {
            blocks.push(le_u32(&indirect, offset));
        }
        Ok(blocks)
    }

    fn read_dir_entries(&self, inode: &Inode) -> Result<Vec<DirEntry>, Ext2Error> {
        let data = self.read_inode_data(inode)?;
        let mut entries = Vec::new();
        let mut offset = 0usize;
        let limit = data.len().min(inode.size as usize);
        while offset + 8 <= limit {
            let ino = le_u32(&data, offset);
            let rec_len = le_u16(&data, offset + 4) as usize;
            let name_len = data[offset + 6] as usize;
            if rec_len < 8 || offset + rec_len > limit {
                break;
            }
            if ino != 0 && name_len > 0 && name_len <= rec_len.saturating_sub(8) {
                let name_bytes = &data[offset + 8..offset + 8 + name_len];
                if let Ok(name) = core::str::from_utf8(name_bytes) {
                    entries.push(DirEntry {
                        ino,
                        name: String::from(name),
                    });
                }
            }
            offset += rec_len;
        }
        Ok(entries)
    }

    fn is_empty_dir(&self, inode: &Inode) -> Result<bool, Ext2Error> {
        if !inode.is_dir() {
            return Err(Ext2Error::NotDirectory);
        }
        Ok(self
            .read_dir_entries(inode)?
            .into_iter()
            .all(|entry| entry.name == "." || entry.name == ".."))
    }

    fn write_inode(&self, ino: u32, inode: &Inode) -> Result<(), Ext2Error> {
        if ino == 0 || ino > self.inodes_count {
            return Err(Ext2Error::NotFound);
        }
        let index = ino - 1;
        let group_index = (index / self.inodes_per_group) as usize;
        let group = self.groups.get(group_index).ok_or(Ext2Error::NotFound)?;
        let local_index = (index % self.inodes_per_group) as usize;
        let byte_offset = local_index * self.inode_size;
        let block = group.inode_table as u64 + (byte_offset / self.block_size) as u64;
        let offset = byte_offset % self.block_size;
        let mut data = vec![0u8; self.block_size];
        self.read_block_sized(block, &mut data)?;
        {
            let raw = &mut data[offset..offset + 128];
            raw.fill(0);
            put_u16(raw, 0, inode.mode);
            put_u16(raw, 2, inode.uid as u16);
            put_u32(raw, 4, inode.size as u32);
            put_u32(raw, 8, inode.atime);
            put_u32(raw, 12, inode.ctime);
            put_u32(raw, 16, inode.mtime);
            put_u16(raw, 24, inode.gid as u16);
            put_u16(raw, 26, inode.links);
            put_u32(raw, 28, self.inode_sector_count(inode));
            for (i, block) in inode.blocks.iter().enumerate() {
                put_u32(raw, 40 + i * 4, *block);
            }
            put_u32(raw, 108, (inode.size >> 32) as u32);
            put_u16(raw, 120, (inode.uid >> 16) as u16);
            put_u16(raw, 122, (inode.gid >> 16) as u16);
        }
        self.write_block_sized(block, &data)
    }

    fn inode_sector_count(&self, inode: &Inode) -> u32 {
        let mut blocks = inode.blocks[..EXT2_DIRECT_BLOCKS]
            .iter()
            .filter(|block| **block != 0)
            .count();
        if inode.blocks[12] != 0 {
            blocks += 1;
            if let Ok(indirect) = self.read_indirect_blocks(inode.blocks[12]) {
                blocks += indirect.len();
            }
        }
        if inode.blocks[13] != 0 {
            blocks += 1;
            if let Ok(double_indirect) = self.read_indirect_blocks(inode.blocks[13]) {
                for indirect_block in double_indirect {
                    blocks += 1;
                    if let Ok(indirect) = self.read_indirect_blocks(indirect_block) {
                        blocks += indirect.len();
                    }
                }
            }
        }
        if inode.blocks[14] != 0 {
            blocks += 1;
            if let Ok(triple_indirect) = self.read_indirect_blocks(inode.blocks[14]) {
                for double_indirect_block in triple_indirect {
                    blocks += 1;
                    if let Ok(double_indirect) = self.read_indirect_blocks(double_indirect_block) {
                        for indirect_block in double_indirect {
                            blocks += 1;
                            if let Ok(indirect) = self.read_indirect_blocks(indirect_block) {
                                blocks += indirect.len();
                            }
                        }
                    }
                }
            }
        }
        (blocks * (self.block_size / 512)) as u32
    }

    fn read_indirect_blocks(&self, block: u32) -> Result<Vec<u32>, Ext2Error> {
        let mut indirect = vec![0u8; self.block_size];
        self.read_block_sized(block as u64, &mut indirect)?;
        let mut blocks = Vec::new();
        for offset in (0..self.block_size).step_by(4) {
            let block = le_u32(&indirect, offset);
            if block != 0 {
                blocks.push(block);
            }
        }
        Ok(blocks)
    }

    fn free_inode_blocks(&mut self, inode: &Inode) -> Result<(), Ext2Error> {
        for block in inode.blocks[..EXT2_DIRECT_BLOCKS]
            .iter()
            .copied()
            .filter(|block| *block != 0)
        {
            self.free_block(block)?;
        }
        if inode.blocks[12] != 0 {
            for block in self.read_indirect_blocks(inode.blocks[12])? {
                self.free_block(block)?;
            }
            self.free_block(inode.blocks[12])?;
        }
        if inode.blocks[13] != 0 {
            for indirect in self.read_indirect_blocks(inode.blocks[13])? {
                for block in self.read_indirect_blocks(indirect)? {
                    self.free_block(block)?;
                }
                self.free_block(indirect)?;
            }
            self.free_block(inode.blocks[13])?;
        }
        if inode.blocks[14] != 0 {
            for double_indirect in self.read_indirect_blocks(inode.blocks[14])? {
                for indirect in self.read_indirect_blocks(double_indirect)? {
                    for block in self.read_indirect_blocks(indirect)? {
                        self.free_block(block)?;
                    }
                    self.free_block(indirect)?;
                }
                self.free_block(double_indirect)?;
            }
            self.free_block(inode.blocks[14])?;
        }
        Ok(())
    }

    fn insert_dir_entry(
        &mut self,
        _parent_ino: u32,
        parent: &Inode,
        child_ino: u32,
        name: &str,
        file_type: u8,
    ) -> Result<(), Ext2Error> {
        if name.is_empty() || name.len() > 255 {
            return Err(Ext2Error::Unsupported);
        }
        let block = parent.blocks[0];
        if block == 0 {
            return Err(Ext2Error::Unsupported);
        }
        let mut data = vec![0u8; self.block_size];
        self.read_block_sized(block as u64, &mut data)?;
        let needed = align4(8 + name.len());
        let mut offset = 0usize;
        while offset + 8 <= self.block_size {
            let rec_len = le_u16(&data, offset + 4) as usize;
            let name_len = data[offset + 6] as usize;
            if rec_len < 8 || offset + rec_len > self.block_size {
                break;
            }
            let actual = align4(8 + name_len);
            if rec_len >= actual + needed {
                put_u16(&mut data, offset + 4, actual as u16);
                let new_offset = offset + actual;
                let new_rec_len = rec_len - actual;
                put_u32(&mut data, new_offset, child_ino);
                put_u16(&mut data, new_offset + 4, new_rec_len as u16);
                data[new_offset + 6] = name.len() as u8;
                data[new_offset + 7] = file_type;
                data[new_offset + 8..new_offset + 8 + name.len()].copy_from_slice(name.as_bytes());
                self.write_block_sized(block as u64, &data)?;
                return Ok(());
            }
            offset += rec_len;
        }
        Err(Ext2Error::DirectoryFull)
    }

    fn remove_dir_entry(&mut self, parent: &Inode, name: &str) -> Result<u32, Ext2Error> {
        if name.is_empty() || name == "." || name == ".." {
            return Err(Ext2Error::Unsupported);
        }
        let block = parent.blocks[0];
        if block == 0 {
            return Err(Ext2Error::Unsupported);
        }
        let mut data = vec![0u8; self.block_size];
        self.read_block_sized(block as u64, &mut data)?;
        let mut offset = 0usize;
        let mut previous_offset = None;
        while offset + 8 <= self.block_size {
            let ino = le_u32(&data, offset);
            let rec_len = le_u16(&data, offset + 4) as usize;
            let name_len = data[offset + 6] as usize;
            if rec_len < 8 || offset + rec_len > self.block_size {
                break;
            }
            if ino != 0 && name_len > 0 && name_len <= rec_len.saturating_sub(8) {
                let name_bytes = &data[offset + 8..offset + 8 + name_len];
                if name_bytes == name.as_bytes() {
                    if let Some(previous_offset) = previous_offset {
                        let previous_len = le_u16(&data, previous_offset + 4) as usize;
                        put_u16(
                            &mut data,
                            previous_offset + 4,
                            (previous_len + rec_len) as u16,
                        );
                    } else {
                        put_u32(&mut data, offset, 0);
                    }
                    self.write_block_sized(block as u64, &data)?;
                    return Ok(ino);
                }
            }
            previous_offset = Some(offset);
            offset += rec_len;
        }
        Err(Ext2Error::NotFound)
    }

    fn write_dir_block(&self, block: u32, self_ino: u32, parent_ino: u32) -> Result<(), Ext2Error> {
        let mut data = vec![0u8; self.block_size];
        write_dir_record(&mut data, 0, self_ino, 12, ".", EXT2_FT_DIR);
        write_dir_record(
            &mut data,
            12,
            parent_ino,
            (self.block_size - 12) as u16,
            "..",
            EXT2_FT_DIR,
        );
        self.write_block_sized(block as u64, &data)
    }

    fn allocate_inode(&mut self, is_dir: bool) -> Result<u32, Ext2Error> {
        let mut bitmap = vec![0u8; self.block_size];
        for index in 0..self.groups.len() {
            let bitmap_block = u64::from(self.groups[index].inode_bitmap);
            self.read_block_sized(bitmap_block, &mut bitmap)?;
            // The first inodes are reserved, and marked as used.
            let Some(bit) = first_clear_bit(&bitmap, self.inodes_per_group as usize) else {
                continue;
            };
            let ino = index as u32 * self.inodes_per_group + bit as u32 + 1;
            if ino > self.inodes_count {
                break;
            }
            set_bitmap_bit(&mut bitmap, bit, true);
            self.write_block_sized(bitmap_block, &bitmap)?;
            self.change_counts(index, |group| {
                group.free_inodes = group.free_inodes.saturating_sub(1);
                group.directories = group.directories.saturating_add(is_dir.into());
            });
            return Ok(ino);
        }
        Err(Ext2Error::NoSpace)
    }

    fn free_inode(&mut self, ino: u32, is_dir: bool) -> Result<(), Ext2Error> {
        if ino == 0 || ino > self.inodes_count {
            return Err(Ext2Error::NotFound);
        }
        let index = ((ino - 1) / self.inodes_per_group) as usize;
        let bit = ((ino - 1) % self.inodes_per_group) as usize;
        let bitmap_block = u64::from(self.groups[index].inode_bitmap);
        let mut bitmap = vec![0u8; self.block_size];
        self.read_block_sized(bitmap_block, &mut bitmap)?;
        set_bitmap_bit(&mut bitmap, bit, false);
        self.write_block_sized(bitmap_block, &bitmap)?;
        // Checking tools take an inode with links for a lost file.
        self.write_inode(ino, &Inode::unused())?;
        self.change_counts(index, |group| {
            group.free_inodes = group.free_inodes.saturating_add(1);
            group.directories = group.directories.saturating_sub(is_dir.into());
        });
        Ok(())
    }

    fn change_counts(&mut self, index: usize, change: impl FnOnce(&mut BlockGroup)) {
        change(&mut self.groups[index]);
        let (first, last) = self.changed_groups.unwrap_or((index, index));
        self.changed_groups = Some((first.min(index), last.max(index)));
    }

    fn free_blocks(&self) -> u32 {
        self.groups.iter().map(|g| u32::from(g.free_blocks)).sum()
    }

    fn free_inodes(&self) -> u32 {
        self.groups.iter().map(|g| u32::from(g.free_inodes)).sum()
    }

    /// Writes the numbers of free blocks and inodes, if they changed. This runs
    /// once after each operation, not for each block.
    pub fn save_counts(&mut self) -> Result<(), Ext2Error> {
        const DESCRIPTOR: usize = 32;
        let Some((first, last)) = self.changed_groups else {
            return Ok(());
        };
        let per_block = self.block_size / DESCRIPTOR;
        let mut table = vec![0u8; self.block_size];
        for index in first / per_block..=last / per_block {
            let block = u64::from(self.first_block) + 1 + index as u64;
            self.read_block_sized(block, &mut table)?;
            let groups = self.groups.iter().skip(index * per_block);
            for (descriptor, group) in table.chunks_mut(DESCRIPTOR).zip(groups) {
                put_u16(descriptor, 12, group.free_blocks);
                put_u16(descriptor, 14, group.free_inodes);
                put_u16(descriptor, 16, group.directories);
            }
            self.write_block_sized(block, &table)?;
        }
        let sector = self.start_sector + 2;
        let mut superblock = [0u8; 1024];
        block::read_sectors(sector, 2, &mut superblock).map_err(|_| Ext2Error::IoError)?;
        put_u32(&mut superblock, 12, self.free_blocks());
        put_u32(&mut superblock, 16, self.free_inodes());
        block::write_sectors(sector, 2, &superblock).map_err(|_| Ext2Error::IoError)?;
        self.changed_groups = None;
        Ok(())
    }

    fn allocate_block(&mut self) -> Result<u32, Ext2Error> {
        let mut bitmap = vec![0u8; self.block_size];
        for index in self.first_free_group..self.groups.len() {
            let bitmap_block = u64::from(self.groups[index].block_bitmap);
            self.read_block_sized(bitmap_block, &mut bitmap)?;
            let Some(bit) = first_clear_bit(&bitmap, self.blocks_in_group(index)) else {
                continue;
            };
            set_bitmap_bit(&mut bitmap, bit, true);
            self.write_block_sized(bitmap_block, &bitmap)?;
            self.first_free_group = index;
            self.change_counts(index, |group| {
                group.free_blocks = group.free_blocks.saturating_sub(1);
            });
            return Ok(self.first_block + index as u32 * self.blocks_per_group + bit as u32);
        }
        self.first_free_group = self.groups.len();
        Err(Ext2Error::NoSpace)
    }

    /// The last group is usually shorter than the others.
    fn blocks_in_group(&self, index: usize) -> usize {
        let first = self.first_block + index as u32 * self.blocks_per_group;
        self.blocks_per_group.min(self.blocks_count - first) as usize
    }

    fn free_block(&mut self, block: u32) -> Result<(), Ext2Error> {
        if block < self.first_block || block >= self.blocks_count {
            return Err(Ext2Error::NotFound);
        }
        let index = ((block - self.first_block) / self.blocks_per_group) as usize;
        let bit = ((block - self.first_block) % self.blocks_per_group) as usize;
        let bitmap_block = u64::from(self.groups[index].block_bitmap);
        let mut bitmap = vec![0u8; self.block_size];
        self.read_block_sized(bitmap_block, &mut bitmap)?;
        set_bitmap_bit(&mut bitmap, bit, false);
        self.write_block_sized(bitmap_block, &bitmap)?;
        self.first_free_group = self.first_free_group.min(index);
        self.change_counts(index, |group| {
            group.free_blocks = group.free_blocks.saturating_add(1);
        });
        Ok(())
    }

    fn write_data_block(&self, block: u32, data: &[u8]) -> Result<(), Ext2Error> {
        let mut full = vec![0u8; self.block_size];
        let count = data.len().min(self.block_size);
        full[..count].copy_from_slice(&data[..count]);
        self.write_block_sized(block as u64, &full)
    }

    fn read_block_sized(&self, block: u64, output: &mut [u8]) -> Result<(), Ext2Error> {
        read_block_sized(self.start_sector, block, self.block_size, output)
    }

    fn write_block_sized(&self, block: u64, input: &[u8]) -> Result<(), Ext2Error> {
        write_block_sized(self.start_sector, block, self.block_size, input)
    }
}

impl Inode {
    fn metadata(&self) -> FileMetadata {
        FileMetadata {
            owner: self.uid,
            group: self.gid,
            mode: FileMode::new(self.mode & 0o7777),
        }
    }

    fn is_file(&self) -> bool {
        self.mode & EXT2_S_IFMT == EXT2_S_IFREG
    }

    fn is_dir(&self) -> bool {
        self.mode & EXT2_S_IFMT == EXT2_S_IFDIR
    }

    fn is_symlink(&self) -> bool {
        self.mode & EXT2_S_IFMT == EXT2_S_IFLNK
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Ext2Stats {
    pub block_size: usize,
    pub blocks_count: u32,
    pub inodes_count: u32,
    pub free_blocks_count: u32,
    pub free_inodes_count: u32,
    pub groups: usize,
}

fn read_block_sized(
    start_sector: u64,
    block: u64,
    block_size: usize,
    output: &mut [u8],
) -> Result<(), Ext2Error> {
    let sectors = block_size / 512;
    let bytes = output.get_mut(..block_size).ok_or(Ext2Error::IoError)?;
    let sector = start_sector + block * sectors as u64;
    block::read_sectors(sector, sectors as u32, bytes).map_err(|_| Ext2Error::IoError)
}

fn write_block_sized(
    start_sector: u64,
    block: u64,
    block_size: usize,
    input: &[u8],
) -> Result<(), Ext2Error> {
    let sectors = block_size / 512;
    let bytes = input.get(..block_size).ok_or(Ext2Error::IoError)?;
    let sector = start_sector + block * sectors as u64;
    block::write_sectors(sector, sectors as u32, bytes).map_err(|_| Ext2Error::IoError)
}

fn le_u16(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn le_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn put_u16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_dir_record(
    buf: &mut [u8],
    offset: usize,
    ino: u32,
    rec_len: u16,
    name: &str,
    file_type: u8,
) {
    put_u32(buf, offset, ino);
    put_u16(buf, offset + 4, rec_len);
    buf[offset + 6] = name.len() as u8;
    buf[offset + 7] = file_type;
    buf[offset + 8..offset + 8 + name.len()].copy_from_slice(name.as_bytes());
}

fn first_clear_bit(bitmap: &[u8], bits: usize) -> Option<usize> {
    let byte = bitmap.iter().position(|byte| *byte != 0xff)?;
    let bit = byte * 8 + bitmap[byte].trailing_ones() as usize;
    (bit < bits).then_some(bit)
}

fn set_bitmap_bit(buf: &mut [u8], bit: usize, used: bool) {
    if used {
        buf[bit / 8] |= 1 << (bit % 8);
    } else {
        buf[bit / 8] &= !(1 << (bit % 8));
    }
}

fn align4(value: usize) -> usize {
    (value + 3) & !3
}

fn current_ext2_time() -> u32 {
    crate::time::filesystem_timestamp().min(u64::from(u32::MAX)) as u32
}

fn normalize_ext2_path(path: &str) -> Result<String, Ext2Error> {
    if !path.starts_with('/') {
        return Err(Ext2Error::NotFound);
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    Ok(components_to_path(&parts))
}

fn components_to_path(parts: &[&str]) -> String {
    if parts.is_empty() {
        return String::from("/");
    }
    let mut out = String::from("/");
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            out.push('/');
        }
        out.push_str(part);
    }
    out
}

fn join_ext2_path(base: &str, leaf: &str) -> String {
    if leaf.is_empty() {
        return String::from(base);
    }
    if base == "/" {
        format!("/{}", leaf.trim_start_matches('/'))
    } else {
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            leaf.trim_start_matches('/')
        )
    }
}

fn split_parent_name(path: &str) -> Result<(String, String), Ext2Error> {
    let normalized = normalize_ext2_path(path)?;
    let trimmed = normalized.trim_end_matches('/');
    if !trimmed.starts_with('/') || trimmed == "/" {
        return Err(Ext2Error::NotFound);
    }
    let slash = trimmed.rfind('/').ok_or(Ext2Error::NotFound)?;
    let parent = if slash == 0 { "/" } else { &trimmed[..slash] };
    let name = &trimmed[slash + 1..];
    if name.is_empty() {
        return Err(Ext2Error::NotFound);
    }
    Ok((String::from(parent), String::from(name)))
}

pub fn self_test() -> Result<(), Ext2Error> {
    let mut saturated = Inode::empty_file(0, 0, 0o644);
    saturated.links = u16::MAX;
    if increment_links(&mut saturated) != Err(Ext2Error::TooManyLinks) {
        crate::println!("Ext2 self-test accepted saturated link count.");
        return Err(Ext2Error::TooManyLinks);
    }

    let fs = Ext2Fs::mount().inspect_err(|err| {
        crate::println!("Ext2 self-test mount failed: {:?}", err);
    })?;
    let stats = fs.stats();
    if !matches!(stats.block_size, 1024 | 2048 | 4096) || stats.groups == 0 {
        crate::println!(
            "Ext2 self-test invalid stats: block {}, groups {}.",
            stats.block_size,
            stats.groups
        );
        return Err(Ext2Error::InvalidSuperblock);
    }
    let data = fs.read_file("/etc/os-release").inspect_err(|err| {
        crate::println!("Ext2 self-test read /etc/os-release failed: {:?}", err);
    })?;
    if !data.starts_with(b"NAME=ristux") {
        crate::println!("Ext2 self-test read unexpected os-release contents.");
        return Err(Ext2Error::InvalidSuperblock);
    }
    let root = fs.list_dir("/").inspect_err(|err| {
        crate::println!("Ext2 self-test list / failed: {:?}", err);
    })?;
    if !root.iter().any(|entry| entry == "bin") || !root.iter().any(|entry| entry == "home") {
        crate::println!("Ext2 self-test root entries missing bin/home.");
        return Err(Ext2Error::NotFound);
    }
    Ok(())
}
