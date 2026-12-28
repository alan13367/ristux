//! The contents of files: what connects `read`, `write`, and mappings with the page cache
//! and the volumes.
//!
//! A page in the cache is always right, also when the volume still has something older.
//! `write` changes both at once. A program that changes a page through a mapping changes
//! only the cache, until the page is written back.

use alloc::{string::String, sync::Arc, vec::Vec};
use core::ops::Range;

use super::{
    Access, At, Credentials, File, FileMetadata, FsResult, Mount, NodeInfo, NodeKind, NodeRef,
    Object, OpenFile, SEAL_GROWING, SEAL_LATER_WRITES, SEAL_SHRINKING, SEAL_WRITES, Vfs, VfsError,
    Volume, ahead, buffer, changing, is_program, look, notices, saving, with_vfs,
};
use crate::{
    fs::ext2,
    memory::{
        frame_allocator::FRAME_SIZE,
        page::Page,
        page_cache::{self, FileKey},
        paging::PagingError,
    },
    process, security,
};

const PAGE: u64 = FRAME_SIZE as u64;
/// So many pages are read at once, because programs often need the next ones as well.
const READ_AHEAD: usize = 16;
/// The most that is read or written at once.
pub(super) const MAX_PAGES: usize = 64;

/// How a file is in use besides being open.
#[derive(Clone, Copy, Default)]
pub(super) struct Uses {
    mappings: usize,
    /// Mappings that programs run from. The file must not change meanwhile.
    programs: usize,
}

/// A file that is mapped into memory. It stays open.
pub struct MappedFile {
    file: File,
    node: NodeRef,
    key: FileKey,
    is_program: bool,
}

impl MappedFile {
    /// Cannot fail, because `file` must not be dropped while `vfs` is locked.
    fn new(vfs: &Vfs, file: File, node: NodeRef, key: FileKey, is_program: bool) -> Arc<Self> {
        {
            let mut uses = vfs.uses.lock();
            let uses = uses.entry(node).or_default();
            uses.mappings += 1;
            uses.programs += usize::from(is_program);
        }
        Arc::new(Self {
            file,
            node,
            key,
            is_program,
        })
    }

    /// The numbers of the file system and of the file.
    pub fn place(&self) -> FsResult<(u64, u64)> {
        self.file.stat().map(|stat| (stat.device, stat.info.ino))
    }

    pub fn path(&self) -> FsResult<String> {
        self.file.path()
    }

    /// Where the page cache has it.
    pub fn key(&self) -> FileKey {
        self.key
    }

    /// Whether a shared mapping may change the file.
    pub fn can_write(&self) -> bool {
        self.file.rights().write
            && look(|vfs| {
                let seals = SEAL_WRITES | SEAL_LATER_WRITES;
                vfs.check_seals(self.node, seals).is_ok()
            })
    }

    pub fn read_at(&self, offset: u64, output: &mut [u8]) -> FsResult<usize> {
        self.file.read_at(offset, output)
    }

    pub fn size(&self) -> FsResult<u64> {
        look(|vfs| Ok(vfs.info(self.node)?.size))
    }

    /// Makes sure that a page is in the cache, and stays there as long as the caller has
    /// it. Returns `None` for a page after the end of the file.
    pub fn load(&self, index: u64) -> FsResult<Option<Page>> {
        let known = look(|vfs| {
            let is_inside = index < vfs.info(self.node)?.size.div_ceil(PAGE);
            Ok::<_, VfsError>(match is_inside && !page_cache::has_too_many_dirty() {
                true => page_cache::get(self.key, index)?,
                false => None,
            })
        })?;
        if known.is_some() {
            return Ok(known);
        }
        if page_cache::has_too_many_dirty() {
            // An error of another file does not matter here. It stays dirty.
            let _ = with_vfs(|vfs| vfs.write_back_all(None));
        }
        look(|vfs| vfs.load(self.node, index, 1))
    }

    /// Writes changes that programs made through mappings to the volume.
    pub fn write_back(&self, pages: Range<u64>) -> FsResult<()> {
        saving::with_space(|vfs| vfs.write_back(self.node, pages.clone()))
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        look(|vfs| {
            let mut all = vfs.uses.lock();
            if let Some(uses) = all.get_mut(&self.node) {
                uses.mappings -= 1;
                uses.programs -= usize::from(self.is_program);
                if uses.mappings == 0 {
                    all.remove(&self.node);
                }
            }
        });
    }
}

impl From<PagingError> for VfsError {
    fn from(_: PagingError) -> Self {
        Self::OutOfMemory
    }
}

/// Splits a range of bytes at the ends of pages. Returns the page, the position in it,
/// and which of the bytes are there.
fn split(offset: u64, len: usize) -> impl Iterator<Item = (u64, usize, Range<usize>)> {
    let mut done = 0;
    core::iter::from_fn(move || {
        let position = offset + done as u64;
        let skip = (position % PAGE) as usize;
        let start = done;
        done = len.min(start + FRAME_SIZE - skip);
        (start < done).then_some((position / PAGE, skip, start..done))
    })
}

/// Removes what a mapping can have written after the end of a file.
fn clear_after(key: FileKey, size: u64) {
    page_cache::clear(key, size..size.next_multiple_of(PAGE));
}

impl Vfs {
    pub(super) fn key(&self, node: NodeRef) -> FsResult<FileKey> {
        Ok(FileKey {
            volume: self.mount_ref(node.mount)?.id,
            ino: node.ino,
        })
    }

    /// Whether files are kept in the cache when nobody has them mapped. A volume in memory
    /// would only have everything twice.
    pub(super) fn uses_cache(&self, node: NodeRef) -> FsResult<bool> {
        Ok(matches!(
            self.volume(node)?,
            Volume::Ext2(_) | Volume::Fat(_) | Volume::Foreign(_)
        ))
    }

    pub(super) fn read_file(
        &self,
        node: NodeRef,
        offset: u64,
        output: &mut [u8],
    ) -> FsResult<usize> {
        let key = self.key(node)?;
        let volume = self.volume(node)?;
        let uses_cache = self.uses_cache(node)?;
        if !uses_cache && !page_cache::has_file(key) {
            return volume.read(node.ino, offset, output);
        }
        let size = self.info(node)?.size;
        let left = usize::try_from(size.saturating_sub(offset)).unwrap_or(usize::MAX);
        let len = output.len().min(left);
        for (index, skip, part) in split(offset, len) {
            let start = part.start;
            let wanted = (len - start + skip).div_ceil(FRAME_SIZE);
            let output = &mut output[part];
            if page_cache::read(key, index, skip, output) {
                continue;
            }
            if uses_cache {
                match self.load(node, index, wanted) {
                    Ok(Some(page)) => {
                        page.read(skip, output);
                        continue;
                    }
                    // Somebody has cut it off meanwhile.
                    Ok(None) => return Ok(start),
                    // It also works without the cache.
                    Err(VfsError::OutOfMemory) => {}
                    Err(err) => return Err(err),
                }
            }
            let _held = changing::hold(node);
            volume.read(node.ino, index * PAGE + skip as u64, output)?;
        }
        Ok(len)
    }

    /// Reads a page that is not in the cache, and some of those after it. Returns nothing for one
    /// after the end of the file.
    fn load(&self, node: NodeRef, first: u64, wanted: usize) -> FsResult<Option<Page>> {
        let key = self.key(node)?;
        ahead::wait_for(key, first);
        // Otherwise somebody could change what is on the volume before it is in the cache.
        let _held = changing::hold(node);
        if let Some(page) = page_cache::get(key, first)? {
            return Ok(Some(page));
        }
        let size = self.info(node)?.size;
        if first >= size.div_ceil(PAGE) {
            return Ok(None);
        }
        self.load_now(node, first, wanted, size).map(Some)
    }

    /// The caller holds the file.
    pub(super) fn load_now(
        &self,
        node: NodeRef,
        first: u64,
        wanted: usize,
        size: u64,
    ) -> FsResult<Page> {
        let key = self.key(node)?;
        let end = size.div_ceil(PAGE);
        let most = wanted.clamp(READ_AHEAD, MAX_PAGES) as u64;
        let count = (first + 1..end.min(first + most))
            .take_while(|index| !page_cache::contains(key, *index))
            .count()
            + 1;
        let mut data = buffer(count * FRAME_SIZE)?;
        self.volume(node)?.read(node.ino, first * PAGE, &mut data)?;
        let add = |index: u64, bytes: &[u8]| {
            let page = Page::new()?;
            page.write(0, bytes);
            page_cache::insert(key, index, page)
        };
        let mut pages = (first..).zip(data.chunks(FRAME_SIZE));
        let page = pages
            .next()
            .map(|(index, bytes)| add(index, bytes))
            .ok_or(VfsError::Io)??;
        for (index, bytes) in pages {
            if add(index, bytes).is_err() {
                break;
            }
        }
        Ok(page)
    }

    /// The caller changes the file, or has the file system alone.
    pub(super) fn write_file(&self, node: NodeRef, offset: u64, input: &[u8]) -> FsResult<usize> {
        let NodeInfo {
            size: old_size,
            sectors,
            ..
        } = self.info(node)?;
        self.check_seals(node, SEAL_WRITES | SEAL_LATER_WRITES)?;
        if offset.saturating_add(input.len() as u64) > old_size {
            self.check_seals(node, SEAL_GROWING)?;
        }
        let limit = process::file_size_limit();
        if offset >= limit && !input.is_empty() {
            return Err(VfsError::OverLimit);
        }
        let allowed = usize::try_from(limit.saturating_sub(offset)).unwrap_or(usize::MAX);
        let mut input = &input[..input.len().min(allowed)];
        // Only what is there already needs no room.
        let end = offset.saturating_add(input.len() as u64);
        if end > old_size || sectors.saturating_mul(512) < old_size {
            let room = usize::try_from(self.room(node)).unwrap_or(usize::MAX);
            if room == 0 && !input.is_empty() {
                return Err(VfsError::NoSpace);
            }
            input = &input[..input.len().min(room)];
        }
        let key = self.key(node)?;
        let uses_cache = self.uses_cache(node)?;
        let fill_cache = |count: usize| {
            if offset + count as u64 > old_size {
                clear_after(key, old_size);
            }
            for (index, skip, part) in split(offset, count) {
                let input = &input[part];
                let is_whole = input.len() == FRAME_SIZE || index * PAGE >= old_size;
                if !page_cache::write(key, index, skip, input) && uses_cache && is_whole {
                    // Without memory for it, the page is read again when somebody needs it.
                    if let Ok(page) = Page::new() {
                        page.write(skip, input);
                        let _ = page_cache::insert(key, index, page);
                    }
                }
            }
        };
        let volume = self.volume_to_change(node)?;
        volume.write(node.ino, offset, input, fill_cache)
    }

    pub(super) fn set_file_size(&mut self, node: NodeRef, size: u64) -> FsResult<()> {
        let old_size = self.info(node)?.size;
        self.resize(node, size)?;
        if size >= old_size {
            return Ok(());
        }
        // Programs that still have the pages must not go on with them.
        self.restrict_mappings(node, size.div_ceil(PAGE)..u64::MAX, true)
    }

    /// The same for a file that nobody has mapped. The caller changes the file, or has the file
    /// system alone.
    pub(super) fn resize(&self, node: NodeRef, size: u64) -> FsResult<()> {
        let old_size = self.info(node)?.size;
        if size > old_size && size > process::file_size_limit() {
            return Err(VfsError::OverLimit);
        }
        if size > old_size {
            self.check_seals(node, SEAL_GROWING)?;
        } else if size < old_size {
            self.check_seals(node, SEAL_SHRINKING)?;
        }
        let key = self.key(node)?;
        if size > old_size {
            clear_after(key, old_size);
        }
        self.volume_to_change(node)?.set_size(node.ino, size)?;
        if size < old_size {
            page_cache::remove_from(key, size.div_ceil(PAGE));
            clear_after(key, size);
        }
        Ok(())
    }

    /// Gives blocks to a part of a file.
    pub(super) fn allocate_file(&mut self, node: NodeRef, start: u64, end: u64) -> FsResult<u64> {
        let old_size = self.info(node)?.size;
        if end > old_size && end > process::file_size_limit() {
            return Err(VfsError::OverLimit);
        }
        if end > old_size {
            self.check_seals(node, SEAL_GROWING)?;
        }
        if end.saturating_sub(start) > self.room(node) {
            return Err(VfsError::NoSpace);
        }
        if end > old_size {
            clear_after(self.key(node)?, old_size);
        }
        self.volume_to_change(node)?.allocate(node.ino, start, end)
    }

    /// Turns a part of a file into a hole.
    pub(super) fn punch_file(&mut self, node: NodeRef, start: u64, end: u64) -> FsResult<u64> {
        self.check_seals(node, SEAL_WRITES | SEAL_LATER_WRITES)?;
        let done = self.volume_to_change(node)?.punch(node.ino, start, end)?;
        page_cache::clear(self.key(node)?, start..done);
        Ok(done)
    }

    /// Whether a part of a file before its end is data and not a hole, and up to where at least.
    pub(super) fn file_extent(
        &self,
        node: NodeRef,
        place: u64,
        size: u64,
    ) -> FsResult<(bool, u64)> {
        let (is_data, end) = self.volume(node)?.extent(node.ino, place)?;
        let end = end.min(size);
        if is_data {
            return Ok((true, end));
        }
        // What a mapping has written there is not on the volume yet.
        let pages = place / PAGE..end.div_ceil(PAGE);
        Ok(match page_cache::next_dirty(self.key(node)?, pages) {
            Some(index) if index * PAGE <= place => (true, end.min((index + 1) * PAGE)),
            Some(index) => (false, index * PAGE),
            None => (false, end),
        })
    }

    /// Makes programs fault when they next write to pages of a file, or use them at all if
    /// they are gone.
    fn restrict_mappings(
        &mut self,
        node: NodeRef,
        pages: Range<u64>,
        is_gone: bool,
    ) -> FsResult<()> {
        if !self.is_mapped(node) {
            return Ok(());
        }
        let key = self.key(node)?;
        for memory in process::memories() {
            memory.restrict_file(key, &pages, is_gone);
            // This can be the last reference, and closing files needs the lock again.
            self.unused.push(memory);
        }
        Ok(())
    }

    /// Writes the dirty pages of a part of a file to the volume.
    pub(super) fn write_back(&mut self, node: NodeRef, range: Range<u64>) -> FsResult<()> {
        let key = self.key(node)?;
        let mut next = range.start;
        while let Some(first) = page_cache::next_dirty(key, next..range.end) {
            // As many as follow each other. Having them keeps them in memory, although they
            // count as clean before they are written.
            let mut pages = Vec::new();
            next = first;
            while pages.len() < MAX_PAGES
                && next < range.end
                && page_cache::next_dirty(key, next..next + 1).is_some()
            {
                pages.push(page_cache::get(key, next)?.ok_or(VfsError::Io)?);
                next += 1;
            }
            let start = first * PAGE;
            let end = self.info(node)?.size.min(next * PAGE);
            let mut data = buffer(end.saturating_sub(start) as usize)?;
            // In this order, a program that writes meanwhile makes the page dirty again.
            (first..next).for_each(|index| page_cache::mark_clean(key, index));
            let restricted = self.restrict_mappings(node, first..next, false);
            for (page, part) in pages.iter().zip(data.chunks_mut(FRAME_SIZE)) {
                page.read(0, part);
            }
            if let Err(err) = restricted.and_then(|()| self.write_volume(node, start, &data)) {
                for index in first..next {
                    page_cache::mark_dirty(key, index);
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Writes all of `data` to the volume, but not to the cache.
    fn write_volume(&mut self, node: NodeRef, offset: u64, data: &[u8]) -> FsResult<()> {
        let volume = self.volume(node)?;
        let mut done = 0;
        while done < data.len() {
            done += match volume.write(node.ino, offset + done as u64, &data[done..], |_| {}) {
                Ok(0) => return Err(VfsError::NoSpace),
                Ok(count) => count,
                // Only files that another system has made can have this.
                Err(VfsError::Gap(end)) => {
                    volume.allocate(node.ino, 0, end)?;
                    0
                }
                Err(err) => return Err(err),
            };
        }
        Ok(())
    }

    /// Writes the dirty pages of all files, or of those on one volume.
    pub(super) fn write_back_all(&mut self, mount: Option<usize>) -> FsResult<()> {
        let mut result = Ok(());
        let mut last = None;
        while let Some(key) = page_cache::next_dirty_file(last) {
            last = Some(key);
            let is_it =
                |mount: &Option<Mount>| mount.as_ref().is_some_and(|mount| mount.id == key.volume);
            if let Some(found) = self.mounts.iter().position(is_it)
                && mount.is_none_or(|mount| mount == found)
            {
                let node = NodeRef {
                    mount: found,
                    ino: key.ino,
                };
                result = result.and(self.write_back(node, 0..u64::MAX));
            }
        }
        result
    }

    /// Forgets deleted files, before their numbers are used again.
    pub(super) fn forget_deleted(&mut self) {
        for index in 0..self.mounts.len() {
            let Some(mount) = &self.mounts[index] else {
                continue;
            };
            let volume = mount.id;
            for ino in mount.volume.take_deleted() {
                page_cache::remove_from(FileKey { volume, ino }, 0);
                let node = NodeRef { mount: index, ino };
                self.end_watches(node, notices::DELETE_SELF);
                self.seals.remove(&node);
            }
        }
        while let Some(dead) = self.next_dead() {
            self.end_watches(dead.node, notices::DELETE_SELF);
            self.dead.push(dead);
        }
    }

    /// A file of ext2 that the current thread has deleted.
    fn next_dead(&self) -> Option<Dead> {
        if !ext2::has_dead() {
            return None;
        }
        let mut mounts = self.mounts.iter().enumerate();
        mounts.find_map(|(index, mount)| {
            let mount = mount.as_ref()?;
            let Volume::Ext2(fs) = &mount.volume else {
                return None;
            };
            let ino = fs.next_dead()?;
            Some(Dead {
                volume: mount.id,
                node: NodeRef { mount: index, ino },
            })
        })
    }

    /// Frees some of the space of such a file. Returns whether nothing is left to do, or nothing if
    /// that needs the file system alone.
    fn bury(&self, dead: &Dead, is_alone: bool) -> Option<FsResult<bool>> {
        let mount = self.mounts.get(dead.node.mount).and_then(Option::as_ref);
        match mount.map(|mount| (mount.id, &mount.volume)) {
            Some((id, Volume::Ext2(fs))) if id == dead.volume => {
                let can_bury = is_alone || fs.has_journal();
                can_bury.then(|| fs.prepare().and_then(|()| fs.bury(dead.node.ino)))
            }
            // The volume is not there any more. The next one to mount it frees the rest.
            _ => Some(Ok(true)),
        }
    }

    /// Whether some of what a program has forbidden for a file is about to happen.
    fn check_seals(&self, node: NodeRef, wanted: u32) -> FsResult<()> {
        match self.seals.get(&node) {
            Some(seals) if seals & wanted != 0 => Err(VfsError::NotOwner),
            _ => Ok(()),
        }
    }

    /// Whether a program runs from this file.
    pub(super) fn is_running(&self, node: NodeRef) -> bool {
        let uses = self.uses.lock();
        uses.get(&node).is_some_and(|uses| uses.programs > 0)
    }

    pub(super) fn is_mapped(&self, node: NodeRef) -> bool {
        self.uses.lock().contains_key(&node)
    }

    pub(super) fn read_all(&self, node: NodeRef, info: &NodeInfo) -> FsResult<Vec<u8>> {
        let size = usize::try_from(info.size).map_err(|_| VfsError::OutOfMemory)?;
        let mut data = buffer(size)?;
        let count = self.read_node(node, info.kind, 0, &mut data)?;
        data.truncate(count);
        Ok(data)
    }
}

/// A file that nobody has any more, but that still has its space.
pub(super) struct Dead {
    volume: u32,
    node: NodeRef,
}

/// Does the rest for files that the current thread has deleted while it shared the file system.
pub(super) fn bury_dead() {
    while let Some(dead) = look(Vfs::next_dead) {
        if look(|vfs| vfs.is_watched(dead.node, None)) {
            with_vfs(|vfs| vfs.end_watches(dead.node, notices::DELETE_SELF));
        }
        bury(dead);
    }
}

/// Frees the memory and the space of a file: a part of a large one at a time, so that others wait only
/// for that. The caller has no locks.
pub(super) fn bury(dead: Dead) {
    let key = FileKey {
        volume: dead.volume,
        ino: dead.node.ino,
    };
    // Nobody can add pages any more, and the number is not used again before the space is free.
    page_cache::remove_from(key, 0);
    loop {
        let result =
            look(|vfs| vfs.bury(&dead, false)).or_else(|| with_vfs(|vfs| vfs.bury(&dead, true)));
        match result {
            Some(Ok(false)) => {}
            // Something else has to be saved first.
            Some(Err(VfsError::OutOfMemory)) if process::make_room(0) => {}
            Some(Err(err)) => {
                crate::println!("Cannot free the space of a file: {}.", err);
                return;
            }
            Some(Ok(true)) | None => return,
        }
    }
}

/// Writes all that programs have changed through mappings.
pub fn write_changes() -> FsResult<()> {
    /// What waits for the disk takes memory, too, so all of it may need several steps.
    const MOST_STEPS: usize = 64;
    for _ in 0..MOST_STEPS {
        let result = with_vfs(|vfs| {
            vfs.prepare_change()?;
            vfs.write_back_all(None)
        });
        // Then the memory with the changes is free.
        saving::wait_for_changes(None)?;
        if result != Err(VfsError::OutOfMemory) {
            return result;
        }
    }
    Err(VfsError::OutOfMemory)
}

/// Prepares an open file for being mapped. Only what has contents on a volume can be.
pub fn map_file(file: &File) -> FsResult<Arc<MappedFile>> {
    look(|vfs| {
        let Object::Node(node, NodeKind::File) = vfs.file(file)?.object else {
            return Err(VfsError::NoDevice);
        };
        if matches!(vfs.volume(node)?, Volume::Proc) {
            return Err(VfsError::NoDevice);
        }
        let key = vfs.key(node)?;
        Ok(MappedFile::new(vfs, file.clone(), node, key, false))
    })
}

/// Opens a program that the user may run. Nobody can write to it while it is mapped.
pub fn open_program(at: At, user: Credentials) -> FsResult<(FileMetadata, Arc<MappedFile>)> {
    match find_program(at, user) {
        // The link in `/proc` to a file that is open.
        Err(VfsError::IsOpen(place)) => {
            let file = place.file()?.ok_or(VfsError::PermissionDenied)?;
            let at = At {
                root: at.root,
                base: Some(&file),
                path: "",
            };
            find_program(at, user)
        }
        result => result,
    }
}

fn find_program(at: At, user: Credentials) -> FsResult<(FileMetadata, Arc<MappedFile>)> {
    with_vfs(|vfs| {
        let (node, name, reach) = vfs.find_named(at, true, user)?;
        let info = vfs.info(node)?;
        if !is_program(&info)
            || !info.metadata.can_access(user, Access::Execute)
            || !reach.allows(super::fences::RUN)
            || matches!(vfs.volume(node)?, Volume::Proc)
            || vfs.mount_ref(vfs.storage(node).mount)?.forbids_programs
        {
            return Err(VfsError::PermissionDenied);
        }
        let mut metadata = info.metadata;
        if vfs.mount_ref(vfs.storage(node).mount)?.ignores_setuid {
            metadata.mode.0 &= !(security::SETUID | security::SETGID);
        }
        let is_written = |file: &OpenFile| {
            file.write && matches!(file.object, Object::Node(other, _) if other == node)
        };
        if vfs.open.any(|cell| is_written(cell.get(vfs))) {
            return Err(VfsError::TextBusy);
        }
        let key = vfs.key(node)?;
        let is_below = name.as_ref().is_some_and(|name| vfs.is_below(name, node));
        vfs.retain(node)?;
        vfs.tell_all(node, name.as_ref(), notices::OPEN);
        vfs.tell_all(node, name.as_ref(), notices::ACCESS);
        let index = vfs.add_open(OpenFile {
            read: true,
            write: false,
            name,
            is_below,
            ..OpenFile::new(Object::Node(node, info.kind), false)
        });
        let file = MappedFile::new(vfs, File::new(index), node, key, true);
        Ok((metadata, file))
    })
}
