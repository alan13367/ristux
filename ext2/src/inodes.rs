//! What a volume knows about each file besides its names and contents.

use alloc::{boxed::Box, vec::Vec};

use super::{
    DIRECT, INODE_BYTES, NANOS, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK, le_u16,
    le_u32, put_u16, put_u32,
};
use crate::host::{Content, Error, Kind, New, Result};

pub(crate) const POINTERS: usize = DIRECT + 3;
const CTIME_EXTRA: usize = 132;
const MTIME_EXTRA: usize = 136;
const ATIME_EXTRA: usize = 140;
const FLAGS: usize = 32;
/// The directory has an index, which is wrong once a name is added without it.
const FLAG_INDEX: u32 = 0x1000;

#[derive(Clone)]
pub(crate) struct Inode {
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    /// Nanoseconds since 1970.
    pub atime: u64,
    pub ctime: u64,
    pub mtime: u64,
    pub links: u16,
    /// Blocks in use, also those with pointers, in units of 512 bytes.
    pub sectors: u32,
    pub blocks: [u32; POINTERS],
}

impl Inode {
    pub fn new(node: &New, now: u64) -> Self {
        let kind = match node.content {
            Content::File => S_IFREG,
            Content::Directory => S_IFDIR,
            Content::Symlink(_) => S_IFLNK,
            Content::Fifo => S_IFIFO,
            Content::Socket => S_IFSOCK,
        };
        Self {
            mode: kind | (node.mode & 0o7777),
            uid: node.owner,
            gid: node.group,
            size: 0,
            atime: now,
            ctime: now,
            mtime: now,
            links: 1,
            sectors: 0,
            blocks: [0; POINTERS],
        }
    }

    pub fn kind(&self) -> Result<Kind> {
        match self.mode & S_IFMT {
            S_IFREG => Ok(Kind::File),
            S_IFDIR => Ok(Kind::Directory),
            S_IFLNK => Ok(Kind::Symlink),
            S_IFIFO => Ok(Kind::Fifo),
            S_IFSOCK => Ok(Kind::Socket),
            // It was deleted after somebody had found it.
            _ if self.mode == 0 => Err(Error::Stale),
            _ => Err(Error::Unknown),
        }
    }

    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.mode & S_IFMT == S_IFREG
    }

    pub fn is_symlink(&self) -> bool {
        self.mode & S_IFMT == S_IFLNK
    }

    /// Whether the pointers are the text of a symbolic link.
    pub fn is_short_link(&self) -> bool {
        self.is_symlink() && self.sectors == 0
    }

    pub fn touch(&mut self, now: u64) {
        self.mtime = now;
        self.ctime = now;
    }

    /// Reads it as it is on the disk.
    pub fn read(raw: &[u8]) -> Self {
        let mode = le_u16(raw, 0);
        let mut blocks = [0; POINTERS];
        for (index, slot) in blocks.iter_mut().enumerate() {
            *slot = le_u32(raw, 40 + index * 4);
        }
        let high_size = if mode & S_IFMT == S_IFREG {
            le_u32(raw, 108)
        } else {
            0
        };
        Self {
            mode,
            uid: u32::from(le_u16(raw, 2)) | (u32::from(le_u16(raw, 120)) << 16),
            gid: u32::from(le_u16(raw, 24)) | (u32::from(le_u16(raw, 122)) << 16),
            size: u64::from(le_u32(raw, 4)) | (u64::from(high_size) << 32),
            atime: read_time(raw, 8, ATIME_EXTRA),
            ctime: read_time(raw, 12, CTIME_EXTRA),
            mtime: read_time(raw, 16, MTIME_EXTRA),
            links: le_u16(raw, 26),
            sectors: le_u32(raw, 28),
            blocks,
        }
    }

    /// Leaves fields alone that this does not know.
    pub fn write(&self, raw: &mut [u8]) {
        put_u16(raw, 0, self.mode);
        put_u16(raw, 2, self.uid as u16);
        put_u32(raw, 4, self.size as u32);
        put_time(raw, 8, ATIME_EXTRA, self.atime);
        put_time(raw, 12, CTIME_EXTRA, self.ctime);
        put_time(raw, 16, MTIME_EXTRA, self.mtime);
        put_u16(raw, 24, self.gid as u16);
        put_u16(raw, 26, self.links);
        put_u32(raw, 28, self.sectors);
        for (index, block) in self.blocks.iter().enumerate() {
            put_u32(raw, 40 + index * 4, *block);
        }
        if self.is_file() {
            put_u32(raw, 108, (self.size >> 32) as u32);
        }
        if self.is_dir() {
            let flags = le_u32(raw, FLAGS) & !FLAG_INDEX;
            put_u32(raw, FLAGS, flags);
        }
        put_u16(raw, 120, (self.uid >> 16) as u16);
        put_u16(raw, 122, (self.gid >> 16) as u16);
    }
}

/// Reads the seconds, and what an inode of more than 128 bytes stores besides:
/// two more bits of them, and the nanoseconds.
fn read_time(inode: &[u8], offset: usize, extra: usize) -> u64 {
    let seconds = i64::from(le_u32(inode, offset) as i32);
    let extra = if has_extra(inode, extra) {
        le_u32(inode, extra)
    } else {
        0
    };
    let seconds = seconds + (i64::from(extra & 3) << 32);
    let nanos = u64::from(extra >> 2).min(NANOS - 1);
    u64::try_from(seconds).map_or(0, |seconds| seconds * NANOS + nanos)
}

fn put_time(inode: &mut [u8], offset: usize, extra: usize, time: u64) {
    let (seconds, nanos) = (time / NANOS, time % NANOS);
    put_u32(inode, offset, seconds as u32);
    if has_extra(inode, extra) {
        let more = (seconds as i64 - i64::from(seconds as i32)) >> 32;
        put_u32(inode, extra, (nanos as u32) << 2 | more as u32 & 3);
    }
}

fn has_extra(inode: &[u8], offset: usize) -> bool {
    inode.len() > INODE_BYTES && INODE_BYTES + usize::from(le_u16(inode, INODE_BYTES)) >= offset + 4
}

/// The inodes that were used last. Each number has one place, which it shares with few others,
/// because most volumes use low numbers. All of them take about 7 MiB.
pub(crate) struct Inodes(Vec<Option<Box<Group>>>);

type Group = [Option<(u32, Inode)>; GROUP];

const GROUP: usize = 32;
const GROUPS: usize = 2048;

impl Inodes {
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    fn place(ino: u32) -> (usize, usize) {
        let ino = ino as usize;
        (ino / GROUP % GROUPS, ino % GROUP)
    }

    pub fn get(&self, ino: u32) -> Option<Inode> {
        let (group, slot) = Self::place(ino);
        match &self.0.get(group)?.as_ref()?[slot] {
            Some((number, inode)) if *number == ino => Some(inode.clone()),
            _ => None,
        }
    }

    pub fn put(&mut self, ino: u32, inode: &Inode) {
        let (group, slot) = Self::place(ino);
        if self.0.len() <= group {
            if self.0.try_reserve(GROUPS - self.0.len()).is_err() {
                return self.forget(ino);
            }
            self.0.resize_with(GROUPS, || None);
        }
        let group = self.0[group].get_or_insert_with(|| Box::new([const { None }; GROUP]));
        group[slot] = Some((ino, inode.clone()));
    }

    pub fn forget(&mut self, ino: u32) {
        let (group, slot) = Self::place(ino);
        if let Some(Some(group)) = self.0.get_mut(group)
            && group[slot]
                .as_ref()
                .is_some_and(|(number, _)| *number == ino)
        {
            group[slot] = None;
        }
    }
}
