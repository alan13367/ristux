//! Files in memory: `/tmp`, `/dev`, and the files of the boot image.

use alloc::{
    collections::{BTreeMap, btree_map::Entry},
    string::String,
    vec::Vec,
};
use core::sync::atomic::{AtomicUsize, Ordering};

use super::node::{
    DeviceKind, DirectoryEntry, FsResult, Ino, NAME_MAX, NewContent, NewNode, NewTimes, NodeInfo,
    NodeKind, VfsError, VolumeStats, buffer,
};
use crate::{
    memory::page::Page,
    security::{FileMetadata, FileMode},
};

const PAGE: usize = 4096;
/// Most pages to reserve at a time.
const STEP_PAGES: u64 = 256;
const ROOT: Ino = 1;

pub struct MemFs {
    /// A number is never used again, because somebody can have looked it up shortly before the file
    /// was deleted.
    nodes: BTreeMap<Ino, Node>,
    last: Ino,
    pages_used: usize,
    pages_limit: usize,
    /// Files that are gone, for `Vfs` to forget them, too.
    pub deleted: Vec<Ino>,
}

struct Node {
    metadata: FileMetadata,
    links: u32,
    /// How often it is open. A deleted file stays until this is 0.
    opens: AtomicUsize,
    atime: u64,
    mtime: u64,
    ctime: u64,
    content: Content,
}

enum Content {
    /// Pages that were never written are missing, and read as zeros.
    File {
        size: u64,
        pages: BTreeMap<u64, Page>,
    },
    /// A file that the boot loader put into memory.
    Boot(&'static [u8]),
    Directory {
        parent: Ino,
        entries: BTreeMap<String, Ino>,
    },
    Symlink(String),
    Fifo,
    Socket,
    Device(DeviceKind),
}

impl Content {
    fn empty_file() -> Self {
        Self::File {
            size: 0,
            pages: BTreeMap::new(),
        }
    }

    fn kind(&self) -> NodeKind {
        match self {
            Self::File { .. } | Self::Boot(_) => NodeKind::File,
            Self::Directory { .. } => NodeKind::Directory,
            Self::Symlink(_) => NodeKind::Symlink,
            Self::Fifo => NodeKind::Fifo,
            Self::Socket => NodeKind::Socket,
            Self::Device(kind) => NodeKind::Device(*kind),
        }
    }

    fn pages(&self) -> usize {
        match self {
            Self::File { pages, .. } => pages.len(),
            _ => 0,
        }
    }
}

impl Node {
    fn new(metadata: FileMetadata, content: Content) -> Self {
        let now = now();
        Self {
            metadata,
            links: 1,
            opens: AtomicUsize::new(0),
            atime: now,
            mtime: now,
            ctime: now,
            content,
        }
    }

    fn is_dir(&self) -> bool {
        matches!(self.content, Content::Directory { .. })
    }

    fn touch(&mut self) {
        self.mtime = now();
        self.ctime = self.mtime;
    }
}

impl MemFs {
    /// Files may use up to `limit` bytes.
    pub fn new(root: FileMetadata, limit: usize) -> Self {
        let mut node = Node::new(
            root,
            Content::Directory {
                parent: ROOT,
                entries: BTreeMap::new(),
            },
        );
        node.links = 2;
        Self {
            nodes: BTreeMap::from([(ROOT, node)]),
            last: ROOT,
            pages_used: 0,
            pages_limit: limit / PAGE,
            deleted: Vec::new(),
        }
    }

    pub fn root(&self) -> Ino {
        ROOT
    }

    /// The files that were deleted since the last call.
    pub fn take_deleted(&mut self) -> Vec<Ino> {
        core::mem::take(&mut self.deleted)
    }

    pub fn is_in_use(&self) -> bool {
        self.nodes
            .values()
            .any(|node| node.opens.load(Ordering::Relaxed) > 0)
    }

    /// How many more pages files may use. They can take no memory that programs need, because
    /// ending a program would not give it back.
    fn pages_free(&self) -> usize {
        let left = self.pages_limit.saturating_sub(self.pages_used);
        left.min(crate::memory::spare_pages())
    }

    pub fn stats(&self) -> VolumeStats {
        VolumeStats {
            magic: 0x0102_1994,
            block_size: PAGE as u64,
            blocks: self.pages_limit as u64,
            blocks_free: self.pages_free() as u64,
            blocks_available: self.pages_free() as u64,
            files: 0,
            files_free: 0,
        }
    }

    fn node(&self, ino: Ino) -> FsResult<&Node> {
        self.nodes.get(&ino).ok_or(VfsError::Stale)
    }

    fn node_mut(&mut self, ino: Ino) -> FsResult<&mut Node> {
        self.nodes.get_mut(&ino).ok_or(VfsError::Stale)
    }

    fn add_node(&mut self, node: Node) -> Ino {
        self.last += 1;
        self.nodes.insert(self.last, node);
        self.last
    }

    /// Files have so many pages more, or fewer. That counts for the sandbox of the program.
    fn count(&mut self, change: isize) {
        self.pages_used = self.pages_used.saturating_add_signed(change);
        if change != 0
            && let Some(sandbox) = crate::process::current_sandbox()
        {
            sandbox.add_files((change * PAGE as isize) as i64, 0);
        }
    }

    /// Keeps a file until `release`. Returns false if it is gone already.
    pub fn retain(&self, ino: Ino) -> bool {
        let node = self.node(ino);
        node.is_ok_and(|node| {
            node.opens.fetch_add(1, Ordering::Relaxed);
            true
        })
    }

    /// The same as `release`, unless that has to delete the file. Then this returns false.
    pub fn release_if_kept(&self, ino: Ino) -> FsResult<bool> {
        let node = self.node(ino)?;
        if node.links == 0 {
            return Ok(false);
        }
        node.opens.fetch_sub(1, Ordering::Relaxed);
        Ok(true)
    }

    pub fn release(&mut self, ino: Ino) -> FsResult<()> {
        let node = self.node_mut(ino)?;
        let opens = node.opens.get_mut();
        *opens = opens.saturating_sub(1);
        self.remove_if_unused(ino);
        Ok(())
    }

    fn remove_if_unused(&mut self, ino: Ino) {
        if let Ok(node) = self.node(ino)
            && node.links == 0
            && node.opens.load(Ordering::Relaxed) == 0
        {
            self.count(-(node.content.pages() as isize));
            self.nodes.remove(&ino);
            self.deleted.push(ino);
        }
    }

    pub fn info(&self, ino: Ino) -> FsResult<NodeInfo> {
        let node = self.node(ino)?;
        let size = match &node.content {
            Content::File { size, .. } => *size,
            Content::Boot(bytes) => bytes.len() as u64,
            Content::Symlink(target) => target.len() as u64,
            Content::Device(DeviceKind::Block(device)) => device.len(),
            Content::Directory { .. } | Content::Fifo | Content::Socket | Content::Device(_) => 0,
        };
        Ok(NodeInfo {
            ino,
            kind: node.content.kind(),
            metadata: node.metadata,
            size,
            links: node.links,
            sectors: (node.content.pages() * PAGE / 512) as u64,
            atime: node.atime,
            mtime: node.mtime,
            ctime: node.ctime,
        })
    }

    pub fn set_mode(&mut self, ino: Ino, mode: u16) -> FsResult<()> {
        let node = self.node_mut(ino)?;
        node.metadata.mode = FileMode::new(mode & 0o7777);
        node.ctime = now();
        Ok(())
    }

    pub fn set_owner(&mut self, ino: Ino, owner: u32, group: u32) -> FsResult<()> {
        let node = self.node_mut(ino)?;
        node.metadata.owner = owner;
        node.metadata.group = group;
        node.ctime = now();
        Ok(())
    }

    pub fn set_times(&mut self, ino: Ino, times: NewTimes) -> FsResult<()> {
        let node = self.node_mut(ino)?;
        node.atime = times.atime.unwrap_or(node.atime);
        node.mtime = times.mtime.unwrap_or(node.mtime);
        node.ctime = now();
        Ok(())
    }

    // Contents

    pub fn read(&self, ino: Ino, offset: u64, output: &mut [u8]) -> FsResult<usize> {
        match &self.node(ino)?.content {
            Content::Boot(bytes) => {
                let start = bytes
                    .len()
                    .min(usize::try_from(offset).unwrap_or(usize::MAX));
                let count = (bytes.len() - start).min(output.len());
                output[..count].copy_from_slice(&bytes[start..start + count]);
                Ok(count)
            }
            Content::File { size, pages } => {
                let left = usize::try_from(size.saturating_sub(offset)).unwrap_or(usize::MAX);
                let len = left.min(output.len());
                let mut done = 0;
                while done < len {
                    let (index, skip) = page_of(offset + done as u64);
                    let count = (PAGE - skip).min(len - done);
                    let part = &mut output[done..done + count];
                    match pages.get(&index) {
                        Some(page) => page.read(skip, part),
                        None => part.fill(0),
                    }
                    done += count;
                }
                Ok(len)
            }
            Content::Directory { .. } => Err(VfsError::IsDirectory),
            _ => Err(VfsError::Invalid),
        }
    }

    pub fn write(&mut self, ino: Ino, offset: u64, input: &[u8]) -> FsResult<usize> {
        if input.is_empty() {
            return Ok(0);
        }
        self.make_writable(ino)?;
        let mut free = self.pages_free();
        let free_before = free;
        let node = self.node_mut(ino)?;
        let Content::File { size, pages } = &mut node.content else {
            return Err(VfsError::Invalid);
        };
        offset
            .checked_add(input.len() as u64)
            .filter(|end| *end <= i64::MAX as u64)
            .ok_or(VfsError::TooLarge)?;
        let mut done = 0;
        while done < input.len() {
            let (index, skip) = page_of(offset + done as u64);
            let count = (PAGE - skip).min(input.len() - done);
            let page = match pages.entry(index) {
                Entry::Occupied(page) => page.into_mut(),
                Entry::Vacant(place) => {
                    let Some(page) = (free > 0).then(|| Page::new().ok()).flatten() else {
                        break;
                    };
                    free -= 1;
                    place.insert(page)
                }
            };
            page.write(skip, &input[done..done + count]);
            done += count;
        }
        if done > 0 {
            *size = (*size).max(offset + done as u64);
            node.touch();
        }
        self.count((free_before - free) as isize);
        if done == 0 {
            Err(VfsError::NoSpace)
        } else {
            Ok(done)
        }
    }

    pub fn set_size(&mut self, ino: Ino, new_size: u64) -> FsResult<()> {
        if new_size > i64::MAX as u64 {
            return Err(VfsError::TooLarge);
        }
        if new_size == 0 && matches!(self.node(ino)?.content, Content::Boot(_)) {
            self.node_mut(ino)?.content = Content::empty_file();
        }
        self.make_writable(ino)?;
        let node = self.node_mut(ino)?;
        let Content::File { size, pages } = &mut node.content else {
            return Err(VfsError::Invalid);
        };
        let removed = if new_size < *size {
            let (index, skip) = page_of(new_size);
            // The rest of the last page must read as zeros if the file grows.
            if skip > 0
                && let Some(page) = pages.get(&index)
            {
                page.clear(skip, PAGE - skip);
            }
            pages.split_off(&(index + u64::from(skip > 0))).len()
        } else {
            0
        };
        *size = new_size;
        node.touch();
        self.count(-(removed as isize));
        Ok(())
    }

    /// Reserves the pages of a part of a file. Returns where it stopped.
    pub fn allocate(&mut self, ino: Ino, start: u64, end: u64) -> FsResult<u64> {
        if end > i64::MAX as u64 {
            return Err(VfsError::TooLarge);
        }
        self.make_writable(ino)?;
        let free = self.pages_free();
        let node = self.node_mut(ino)?;
        let Content::File { size, pages } = &mut node.content else {
            return Err(VfsError::Invalid);
        };
        let first = page_of(start).0;
        let last = page_of(end - 1).0;
        // More than there can be would only take time.
        if last - first >= (free + pages.len()) as u64 {
            return Err(VfsError::NoSpace);
        }
        let stop = last.min(first + STEP_PAGES - 1);
        let mut added = 0;
        let mut result = Ok(end.min((stop + 1) * PAGE as u64));
        for index in first..=stop {
            if let Entry::Vacant(place) = pages.entry(index) {
                let Some(page) = (added < free).then(|| Page::new().ok()).flatten() else {
                    result = Err(VfsError::NoSpace);
                    break;
                };
                place.insert(page);
                added += 1;
            }
        }
        if let Ok(stop) = result {
            *size = (*size).max(stop);
        }
        node.touch();
        self.count(added as isize);
        result
    }

    /// Whether a part of a file has pages, and where that can change next.
    pub fn extent(&self, ino: Ino, offset: u64) -> FsResult<(bool, u64)> {
        let pages = match &self.node(ino)?.content {
            Content::File { pages, .. } => pages,
            Content::Boot(_) => return Ok((true, u64::MAX)),
            _ => return Err(VfsError::Invalid),
        };
        let first = page_of(offset).0;
        Ok(match pages.range(first..).next() {
            Some((index, _)) if *index == first => (true, (first + 1) * PAGE as u64),
            Some((index, _)) => (false, index * PAGE as u64),
            None => (false, u64::MAX),
        })
    }

    /// Gives back the pages of a part of a file. Returns where it stopped.
    pub fn punch(&mut self, ino: Ino, start: u64, end: u64) -> FsResult<u64> {
        self.make_writable(ino)?;
        let node = self.node_mut(ino)?;
        let Content::File { pages, .. } = &mut node.content else {
            return Err(VfsError::Invalid);
        };
        let ((first, skip), (last, rest)) = (page_of(start), page_of(end));
        let clear = |pages: &BTreeMap<u64, Page>, index: u64, from: usize, to: usize| {
            if let Some(page) = pages.get(&index) {
                page.clear(from, to - from);
            }
        };
        if first == last {
            clear(pages, first, skip, rest);
            node.touch();
            return Ok(end);
        }
        clear(pages, first, skip, if skip > 0 { PAGE } else { 0 });
        clear(pages, last, 0, rest);
        let mut after = pages.split_off(&(first + u64::from(skip > 0)));
        let mut kept = after.split_off(&last);
        pages.append(&mut kept);
        node.touch();
        self.count(-(after.len() as isize));
        Ok(end)
    }

    /// Copies a file from the boot image before its first change.
    fn make_writable(&mut self, ino: Ino) -> FsResult<()> {
        let bytes = match &self.node(ino)?.content {
            Content::Boot(bytes) => *bytes,
            Content::File { .. } => return Ok(()),
            _ => return Err(VfsError::Invalid),
        };
        if bytes.len().div_ceil(PAGE) > self.pages_free() {
            return Err(VfsError::NoSpace);
        }
        let mut pages = BTreeMap::new();
        for (index, part) in bytes.chunks(PAGE).enumerate() {
            let page = Page::new().map_err(|_| VfsError::OutOfMemory)?;
            page.write(0, part);
            pages.insert(index as u64, page);
        }
        self.count(pages.len() as isize);
        self.node_mut(ino)?.content = Content::File {
            size: bytes.len() as u64,
            pages,
        };
        Ok(())
    }

    // Directories

    fn entries(&self, directory: Ino) -> FsResult<(Ino, &BTreeMap<String, Ino>)> {
        match &self.node(directory)?.content {
            Content::Directory { parent, entries } => Ok((*parent, entries)),
            _ => Err(VfsError::NotDirectory),
        }
    }

    pub fn lookup(&self, directory: Ino, name: &str) -> FsResult<Option<Ino>> {
        let (parent, entries) = self.entries(directory)?;
        Ok(match name {
            "." => Some(directory),
            ".." => Some(parent),
            _ => entries.get(name).copied(),
        })
    }

    pub fn list(&self, directory: Ino) -> FsResult<Vec<DirectoryEntry>> {
        let mut list = Vec::new();
        for (name, ino) in self.entries(directory)?.1 {
            list.try_reserve(1).map_err(|_| VfsError::OutOfMemory)?;
            list.push(DirectoryEntry {
                name: name.clone(),
                ino: *ino,
                kind: self.node(*ino)?.content.kind(),
            });
        }
        Ok(list)
    }

    fn insert(&mut self, directory: Ino, name: &str, ino: Ino) -> FsResult<()> {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err(VfsError::Invalid);
        }
        if name.len() > NAME_MAX {
            return Err(VfsError::NameTooLong);
        }
        let node = self.node_mut(directory)?;
        // Nothing may be added to a directory that was deleted.
        if node.links == 0 {
            return Err(VfsError::NotFound);
        }
        let Content::Directory { entries, .. } = &mut node.content else {
            return Err(VfsError::NotDirectory);
        };
        entries.insert(String::from(name), ino);
        node.touch();
        Ok(())
    }

    fn erase(&mut self, directory: Ino, name: &str) -> FsResult<()> {
        let node = self.node_mut(directory)?;
        let Content::Directory { entries, .. } = &mut node.content else {
            return Err(VfsError::NotDirectory);
        };
        entries.remove(name).ok_or(VfsError::NotFound)?;
        node.touch();
        Ok(())
    }

    fn add(
        &mut self,
        directory: Ino,
        name: &str,
        metadata: FileMetadata,
        content: Content,
    ) -> FsResult<Ino> {
        if self.lookup(directory, name)?.is_some() {
            return Err(VfsError::AlreadyExists);
        }
        let mut node = Node::new(metadata, content);
        let is_dir = node.is_dir();
        node.links += u32::from(is_dir);
        let ino = self.add_node(node);
        if let Err(err) = self.insert(directory, name, ino) {
            self.nodes.remove(&ino);
            return Err(err);
        }
        self.node_mut(directory)?.links += u32::from(is_dir);
        Ok(ino)
    }

    pub fn create(&mut self, directory: Ino, name: &str, node: &NewNode) -> FsResult<Ino> {
        let content = match node.content {
            NewContent::File => Content::empty_file(),
            NewContent::Directory => Content::Directory {
                parent: directory,
                entries: BTreeMap::new(),
            },
            NewContent::Symlink("") => return Err(VfsError::NotFound),
            NewContent::Symlink(target) => Content::Symlink(String::from(target)),
            NewContent::Fifo => Content::Fifo,
            NewContent::Socket => Content::Socket,
        };
        let metadata = FileMetadata::new(node.owner, node.group, node.mode & 0o7777);
        self.add(directory, name, metadata, content)
    }

    pub fn add_device(
        &mut self,
        directory: Ino,
        name: &str,
        metadata: FileMetadata,
        kind: DeviceKind,
    ) -> FsResult<Ino> {
        self.add(directory, name, metadata, Content::Device(kind))
    }

    /// Adds a file of the boot image, or replaces one.
    pub fn add_boot_file(
        &mut self,
        directory: Ino,
        name: &str,
        mode: u16,
        bytes: &'static [u8],
    ) -> FsResult<Ino> {
        if self.lookup(directory, name)?.is_some() {
            self.unlink(directory, name)?;
        }
        let metadata = FileMetadata::new(0, 0, mode);
        self.add(directory, name, metadata, Content::Boot(bytes))
    }

    pub fn read_link(&self, ino: Ino) -> FsResult<Vec<u8>> {
        let Content::Symlink(target) = &self.node(ino)?.content else {
            return Err(VfsError::Invalid);
        };
        let mut text = buffer(target.len())?;
        text.copy_from_slice(target.as_bytes());
        Ok(text)
    }

    pub fn link(&mut self, directory: Ino, name: &str, ino: Ino) -> FsResult<()> {
        let node = self.node(ino)?;
        if node.is_dir() {
            return Err(VfsError::NotOwner);
        }
        if node.links == 0 {
            return Err(VfsError::NotFound);
        }
        if self.lookup(directory, name)?.is_some() {
            return Err(VfsError::AlreadyExists);
        }
        self.insert(directory, name, ino)?;
        let node = self.node_mut(ino)?;
        node.links += 1;
        node.ctime = now();
        Ok(())
    }

    pub fn unlink(&mut self, directory: Ino, name: &str) -> FsResult<()> {
        let ino = self.lookup(directory, name)?.ok_or(VfsError::NotFound)?;
        if self.node(ino)?.is_dir() {
            return Err(VfsError::IsDirectory);
        }
        self.erase(directory, name)?;
        self.drop_link(ino)
    }

    pub fn remove_directory(&mut self, directory: Ino, name: &str) -> FsResult<()> {
        let ino = self.lookup(directory, name)?.ok_or(VfsError::NotFound)?;
        if !self.entries(ino)?.1.is_empty() {
            return Err(VfsError::NotEmpty);
        }
        self.erase(directory, name)?;
        self.node_mut(directory)?.links -= 1;
        self.drop_link(ino)
    }

    /// The caller has made sure that a directory does not move into itself.
    pub fn rename(&mut self, from: Ino, from_name: &str, to: Ino, to_name: &str) -> FsResult<()> {
        let moved = self.lookup(from, from_name)?.ok_or(VfsError::NotFound)?;
        let is_dir = self.node(moved)?.is_dir();
        let replaced = self.lookup(to, to_name)?;
        if replaced == Some(moved) {
            return Ok(());
        }
        let mut lost_dir = false;
        if let Some(old) = replaced {
            lost_dir = self.node(old)?.is_dir();
            match (is_dir, lost_dir) {
                (true, false) => return Err(VfsError::NotDirectory),
                (false, true) => return Err(VfsError::IsDirectory),
                (true, true) if !self.entries(old)?.1.is_empty() => {
                    return Err(VfsError::NotEmpty);
                }
                _ => {}
            }
        }
        self.insert(to, to_name, moved)?;
        self.erase(from, from_name)?;
        self.node_mut(from)?.links -= u32::from(is_dir);
        self.node_mut(to)?.links += u32::from(is_dir);
        self.node_mut(to)?.links -= u32::from(lost_dir);
        let node = self.node_mut(moved)?;
        node.ctime = now();
        if let Content::Directory { parent, .. } = &mut node.content {
            *parent = to;
        }
        match replaced {
            Some(old) => self.drop_link(old),
            None => Ok(()),
        }
    }

    fn drop_link(&mut self, ino: Ino) -> FsResult<()> {
        let node = self.node_mut(ino)?;
        node.links = if node.is_dir() { 0 } else { node.links - 1 };
        node.ctime = now();
        self.remove_if_unused(ino);
        Ok(())
    }
}

fn page_of(offset: u64) -> (u64, usize) {
    (offset / PAGE as u64, (offset % PAGE as u64) as usize)
}

fn now() -> u64 {
    crate::time::now_nanos()
}
