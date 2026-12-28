//! What programs do most often, for many of them at the same time: opening, reading, and writing
//! files, and changing names and attributes on volumes that several threads can change. These methods
//! return nothing if it is not one of the simple cases. Then the caller needs the file system alone,
//! and does the same with `Vfs::open` and the others.
//!
//! Whoever changes something here has the locks of all files and directories that change
//! (`changing`), and looks again at what it has found before that. A file that has lost its last name
//! meanwhile belongs to whoever deletes it, so nothing may change it any more, unless it is open.

use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use super::{
    At, Credentials, DeviceKind, DirectoryEntry, File, FsResult, NewContent, NodeKind, NodeRef,
    Object, OpenCell, OpenFile, OpenOptions, Place, SetAttributes, Stream, Vfs, VfsError, Volume,
    changing::{self, Changing},
    check_open_rights, ends_with_dot, fences, must_be_directory,
    notices::Name,
    sched,
};
use crate::memory::{self, page_cache};

/// With fewer free pages, whoever changes something does so alone, so that the pages that are kept for
/// this are enough.
const SPARE_PAGES: usize = 4096;

/// What the caller can only find out, or only do, with the file system alone.
fn unless_rare<T>(result: FsResult<Option<T>>) -> Option<FsResult<T>> {
    match result {
        // The other way makes room first.
        Err(VfsError::OutOfMemory | VfsError::NoSpace) => None,
        // Somebody has just replaced or removed the file.
        Err(VfsError::Stale) => None,
        result => result.transpose(),
    }
}

impl Vfs {
    /// Whether several threads can change this volume, and nobody watches this file.
    fn is_simple(&self, node: NodeRef) -> bool {
        let is_nameless = || self.nameless.is_some_and(|dir| dir.mount == node.mount);
        let is_shared = match self.volume(node) {
            Ok(Volume::Ext2(fs)) => fs.has_journal(),
            Ok(Volume::Memory(_)) => !is_nameless(),
            _ => false,
        };
        is_shared && !self.watchers.contains_key(&node)
    }

    /// Takes the locks of files that are about to change. Returns nothing if one is not simple.
    fn begin_change<const N: usize>(&self, nodes: [NodeRef; N]) -> FsResult<Option<Changing>> {
        let is_simple = nodes.iter().all(|node| self.is_simple(*node));
        if !is_simple || memory::spare_pages() < SPARE_PAGES {
            return Ok(None);
        }
        if let Volume::Ext2(fs) = self.volume(nodes[0])? {
            fs.prepare()?;
        }
        Ok(Some(changing::change(nodes)))
    }

    /// Where names in a directory really are. In a layer, only if it has its place there already.
    fn real_directory(&self, dir: NodeRef) -> Option<NodeRef> {
        if !self.is_layer(dir) {
            return Some(dir);
        }
        let above = self.above(dir)?;
        (!self.is_layer(above) && !self.watchers.contains_key(&dir)).then_some(above)
    }

    /// Whether a name can go without a mark that hides something below a layer.
    fn hides_nothing(&self, place: &Place) -> FsResult<bool> {
        match self.below(place.dir) {
            Some(below) => Ok(self.lookup(below, &place.name)?.is_none()),
            None => Ok(true),
        }
    }

    /// Whether a name still means the same, now that nobody can change it.
    fn is_still(&self, place: &Place) -> FsResult<bool> {
        Ok(!place.name.is_empty() && self.lookup(place.dir, &place.name)? == place.node)
    }

    /// Whether changing a file that was found there means changing a copy in a layer.
    fn needs_copy(&self, at: At, name: Option<&Name>, node: NodeRef) -> bool {
        let handle = at.base.filter(|_| at.path.is_empty());
        let is_open_below = |handle| self.file(handle).is_ok_and(|file| file.is_below);
        !self.layers.is_empty()
            && (handle.is_some_and(is_open_below)
                || name.is_some_and(|name| self.is_below(name, node)))
    }

    /// Forgets files in memory that are gone. Nobody watches them.
    fn forget_shared(&self, node: NodeRef) -> FsResult<()> {
        let volume = self.volume(node)?;
        if matches!(volume, Volume::Memory(_)) {
            for ino in volume.take_deleted() {
                page_cache::remove_from(self.key(NodeRef { ino, ..node })?, 0);
            }
        }
        Ok(())
    }

    pub(super) fn open_shared(
        &self,
        at: At,
        options: OpenOptions,
        user: Credentials,
    ) -> Option<FsResult<Arc<OpenCell>>> {
        let changes = options.write || options.create || options.truncate;
        if changes && options.is_only_path {
            return None;
        }
        unless_rare(self.try_open_shared(at, options, user))
    }

    fn try_open_shared(
        &self,
        at: At,
        options: OpenOptions,
        user: Credentials,
    ) -> FsResult<Option<Arc<OpenCell>>> {
        let follow = !(options.no_follow || options.create && options.exclusive);
        let place = self.walk(at, follow, user)?;
        let changes = options.write || options.truncate;
        let (node, _changing) = match place.node {
            Some(_) if options.create && options.exclusive => {
                return Err(VfsError::AlreadyExists);
            }
            Some(node) if changes => match self.begin_change([node])? {
                Some(changing) => (node, Some(changing)),
                None => return Ok(None),
            },
            Some(node) => (node, None),
            None if !options.create => return Err(VfsError::NotFound),
            None if must_be_directory(at.path) => return Err(VfsError::IsDirectory),
            None => return self.create_open(&place, options, user),
        };
        let info = self.info(node)?;
        let name = Name::of(&place);
        if options.is_only_path {
            if options.directory && !info.is_dir() {
                return Err(VfsError::NotDirectory);
            }
        } else {
            match info.kind {
                NodeKind::File | NodeKind::Directory => {}
                NodeKind::Device(
                    DeviceKind::Null
                    | DeviceKind::Zero
                    | DeviceKind::Full
                    | DeviceKind::Random
                    | DeviceKind::URandom,
                ) => {}
                _ => return Ok(None),
            }
            self.check_open(node, &info, place.reach, options)?;
            check_open_rights(&info, options, user)?;
        }
        if self.is_watched(node, name.as_ref()) {
            return Ok(None);
        }
        if changes && info.kind == NodeKind::File {
            if self.is_running(node) {
                return Err(VfsError::TextBusy);
            }
            let is_cut = options.truncate && info.size > 0;
            let is_gone = info.links == 0 && !at.path.is_empty();
            if is_gone
                || is_cut && self.is_mapped(node)
                || self.needs_copy(at, name.as_ref(), node)
                || !self.has_kept_contents(name.as_ref(), node)?
            {
                return Ok(None);
            }
            // Nobody may change a program and keep the rights of its owner.
            let safe_mode = info.metadata.without_privileges();
            if !user.is_superuser() && safe_mode != info.metadata.mode.0 {
                self.volume_to_change(node)?.set_mode(node.ino, safe_mode)?;
            }
            if is_cut {
                self.resize(node, 0)?;
            }
        }
        if !self.retain_shared(node) {
            return Ok(None);
        }
        let is_below = name.as_ref().is_some_and(|name| self.is_below(name, node));
        Ok(Some(self.add_open(OpenFile {
            read: options.read && !options.is_only_path,
            write: options.write && !options.is_only_path,
            flags: options.flags,
            name,
            is_below,
            ..OpenFile::new(Object::Node(node, info.kind), options.append)
        })))
    }

    /// Makes a file and opens it.
    fn create_open(
        &self,
        place: &Place,
        options: OpenOptions,
        user: Credentials,
    ) -> FsResult<Option<Arc<OpenCell>>> {
        let Some(dir) = self.real_directory(place.dir) else {
            return Ok(None);
        };
        let Some(_changing) = self.begin_change([dir])? else {
            return Ok(None);
        };
        if !self.is_still(place)? || !self.has_kept_names(dir)? {
            return Ok(None);
        }
        let new = self.plan_new(place, NewContent::File, options.mode, user)?;
        if options.directory {
            return Err(VfsError::NotDirectory);
        }
        let volume = self.volume_to_change(dir)?;
        let node = NodeRef {
            ino: volume.create(dir.ino, &place.name, &new)?,
            ..dir
        };
        self.note_made(dir, node, false)?;
        // Nobody can have removed it yet.
        if !self.retain_shared(node) {
            return Err(VfsError::Io);
        }
        Ok(Some(self.add_open(OpenFile {
            read: options.read,
            write: options.write,
            flags: options.flags,
            name: Name::of(place),
            ..OpenFile::new(Object::Node(node, NodeKind::File), options.append)
        })))
    }

    /// The same as `retain`. Returns false if that has to change more than a number, or if the file
    /// is gone.
    pub(super) fn retain_shared(&self, node: NodeRef) -> bool {
        if self.is_layer(node) {
            return self.retain_in_layer(node).is_ok();
        }
        match self.volume(node) {
            Ok(volume @ (Volume::Ext2(_) | Volume::Memory(_) | Volume::Proc)) => {
                volume.retain(node.ino)
            }
            _ => false,
        }
    }

    pub(super) fn read_shared(
        &self,
        handle: &File,
        at: Option<u64>,
        output: &mut [u8],
    ) -> Option<FsResult<usize>> {
        let file = match self.file(handle) {
            Ok(file) if file.read => file,
            Ok(_) => return Some(Err(VfsError::BadFd)),
            Err(err) => return Some(Err(err)),
        };
        let Object::Node(node, kind) = file.object else {
            return None;
        };
        if self.is_watched(node, file.name.as_ref()) {
            return None;
        }
        let is_file = kind == NodeKind::File;
        if let Some(offset) = at {
            if is_file {
                self.read_ahead(file, node, offset, output.len());
            }
            return Some(self.read_node(node, kind, offset, output));
        }
        // Two threads that use the same open file get different parts of it.
        if file.is_moving.swap(true, Ordering::Acquire) {
            return None;
        }
        let offset = file.offset.load(Ordering::Relaxed);
        if is_file {
            self.read_ahead(file, node, offset, output.len());
        }
        let result = self.read_node(node, kind, offset, output);
        if let Ok(count) = result {
            let end = offset + count as u64;
            file.offset.store(end, Ordering::Relaxed);
        }
        file.is_moving.store(false, Ordering::Release);
        Some(result)
    }

    pub(super) fn close_shared(&self, cell: &OpenCell) -> Option<FsResult<()>> {
        let file = cell.get(self);
        let node = match (file.object, cell.facts().stream()) {
            (Object::Node(node, _), _) => node,
            // Nobody finds a pipe without a name, so it has no locks and nobody watches it.
            (Object::Pipe(_), Some(Stream::Pipe(pipe))) if file.fifo.is_none() => {
                pipe.lock().close(file.read, file.write);
                self.open.remove(cell);
                file.object.event().map(sched::notify);
                return Some(Ok(()));
            }
            _ => return None,
        };
        let is_simple = file.lock.is_none() && file.fifo.is_none() && self.records.is_empty();
        if !is_simple || self.is_watched(node, file.name.as_ref()) {
            return None;
        }
        if self.is_layer(node) {
            return self.release_in_layer(node).then(|| {
                self.open.remove(cell);
                Ok(())
            });
        }
        // The last one who closes something there ends the mount.
        if self.mount_ref(node.mount).ok()?.is_detached {
            return None;
        }
        let volume = self.volume(node).ok()?;
        if !matches!(volume, Volume::Proc) && !self.is_simple(node) {
            return None;
        }
        self.open.remove(cell);
        let result = volume.release(node.ino);
        Some(result.and_then(|()| self.forget_shared(node)))
    }

    /// Writes at a position, or at that of the open file and moves it.
    pub(super) fn write_shared(
        &self,
        handle: &File,
        at: Option<u64>,
        input: &[u8],
    ) -> Option<FsResult<usize>> {
        let file = match self.file(handle) {
            Ok(file) if file.write => file,
            Ok(_) => return Some(Err(VfsError::BadFd)),
            Err(err) => return Some(Err(err)),
        };
        let Object::Node(node, NodeKind::File) = file.object else {
            return None;
        };
        if file.is_below || self.is_watched(node, file.name.as_ref()) {
            return None;
        }
        if at.is_some() {
            return unless_rare(self.try_write_shared(file, node, at, input));
        }
        if file.is_moving.swap(true, Ordering::Acquire) {
            return None;
        }
        let result = self.try_write_shared(file, node, at, input);
        file.is_moving.store(false, Ordering::Release);
        unless_rare(result)
    }

    fn try_write_shared(
        &self,
        file: &OpenFile,
        node: NodeRef,
        at: Option<u64>,
        input: &[u8],
    ) -> FsResult<Option<usize>> {
        let Some(_changing) = self.begin_change([node])? else {
            return Ok(None);
        };
        // What is in memory is in two places then, and others must not see only one of them change.
        if !self.uses_cache(node)? && page_cache::has_file(self.key(node)?) {
            return Ok(None);
        }
        let offset = match at {
            Some(at) => at,
            None if file.append => self.info(node)?.size,
            None => file.offset.load(Ordering::Relaxed),
        };
        let count = self.write_file(node, offset, input)?;
        if at.is_none() {
            let end = offset + count as u64;
            file.offset.store(end, Ordering::Relaxed);
        }
        Ok(Some(count))
    }

    pub(super) fn truncate_shared(&self, handle: &File, size: u64) -> Option<FsResult<()>> {
        let file = self.file(handle).ok()?;
        let Object::Node(node, NodeKind::File) = file.object else {
            return None;
        };
        if !file.write || file.is_below || self.is_watched(node, file.name.as_ref()) {
            return None;
        }
        unless_rare((|| {
            let Some(_changing) = self.begin_change([node])? else {
                return Ok(None);
            };
            if self.is_mapped(node) {
                return Ok(None);
            }
            self.resize(node, size).map(Some)
        })())
    }

    /// What to wait for so that a file survives a power cut, if that is the journal of a volume and
    /// nothing else.
    pub(super) fn sync_shared(&self, handle: &File) -> Option<u32> {
        let node = self.storage(self.open_node(handle).ok()?);
        let mount = self.mount_ref(node.mount).ok()?;
        let Volume::Ext2(fs) = &mount.volume else {
            return None;
        };
        let has_dirty = page_cache::next_dirty(self.key(node).ok()?, 0..u64::MAX).is_some();
        (fs.has_journal() && !has_dirty).then_some(mount.id)
    }

    pub(super) fn read_directory_shared(
        &self,
        handle: &File,
        visit: &mut dyn FnMut(&DirectoryEntry, u64) -> bool,
    ) -> Option<FsResult<()>> {
        let file = self.file(handle).ok()?;
        let Object::Node(node, _) = file.object else {
            return None;
        };
        if self.is_watched(node, file.name.as_ref()) || file.is_moving.swap(true, Ordering::Acquire)
        {
            return None;
        }
        let result = self.read_directory(handle, visit);
        file.is_moving.store(false, Ordering::Release);
        Some(result)
    }

    pub(super) fn create_shared(
        &self,
        at: At,
        content: NewContent,
        mode: u16,
        user: Credentials,
    ) -> Option<FsResult<()>> {
        unless_rare((|| {
            let place = self.find_new(at, &content, user)?;
            if place.node.is_some() {
                return Err(VfsError::AlreadyExists);
            }
            let is_dir = matches!(content, NewContent::Directory);
            let dir = self.real_directory(place.dir);
            // Directories in layers have numbers of their own.
            let Some(dir) = dir.filter(|dir| *dir == place.dir || !is_dir) else {
                return Ok(None);
            };
            let Some(_changing) = self.begin_change([dir])? else {
                return Ok(None);
            };
            if !self.is_still(&place)? || !self.has_kept_names(dir)? {
                return Ok(None);
            }
            let new = self.plan_new(&place, content, mode, user)?;
            let volume = self.volume_to_change(dir)?;
            let ino = volume.create(dir.ino, &place.name, &new)?;
            self.note_made(dir, NodeRef { ino, ..dir }, is_dir)
                .map(Some)
        })())
    }

    /// Removes a file, or an empty directory.
    pub(super) fn remove_shared(
        &self,
        at: At,
        is_dir: bool,
        user: Credentials,
    ) -> Option<FsResult<()>> {
        unless_rare((|| {
            if is_dir && ends_with_dot(at.path) {
                return Err(VfsError::Invalid);
            }
            let place = self.walk(at, false, user)?;
            let node = place.node.ok_or(VfsError::NotFound)?;
            let Some(dir) = self.real_directory(place.dir) else {
                return Ok(None);
            };
            let Some(_changing) = self.begin_change([dir, node])? else {
                return Ok(None);
            };
            if !self.is_still(&place)? || !self.hides_nothing(&place)? {
                return Ok(None);
            }
            self.check_removal(&place, user)?;
            let is_kept = match self.info(node)?.is_dir() {
                true => self.is_new_directory(node)?,
                false => self.has_kept_file(dir, node)?,
            };
            if !is_kept || !self.has_kept_names(dir)? {
                return Ok(None);
            }
            let volume = self.volume_to_change(dir)?;
            match is_dir {
                true => volume.remove_directory(dir.ino, &place.name)?,
                false => volume.unlink(dir.ino, &place.name)?,
            }
            self.forget_shared(dir).map(Some)
        })())
    }

    pub(super) fn rename_shared(
        &self,
        old: At,
        new: At,
        may_replace: bool,
        user: Credentials,
    ) -> Option<FsResult<()>> {
        unless_rare((|| {
            let (from, to) = self.find_move(old, new, user)?;
            let moved = from.node.ok_or(VfsError::NotFound)?;
            // The name of an open file changes with it.
            let is_from = |name: &Name| name.dir == from.dir && name.name == from.name;
            let is_open = |cell: &Arc<OpenCell>| cell.get(self).name.as_ref().is_some_and(is_from);
            let replaced = to.node.unwrap_or(moved);
            let real = (self.real_directory(from.dir), self.real_directory(to.dir));
            let (Some(dir), Some(to_dir)) = real else {
                return Ok(None);
            };
            let Some(_changing) = self.begin_change([dir, to_dir, moved, replaced])? else {
                return Ok(None);
            };
            if !self.hides_nothing(&from)? {
                return Ok(None);
            }
            if !self.is_still(&from)? || !self.is_still(&to)? || self.open.any(is_open) {
                return Ok(None);
            }
            let must_be_dir = must_be_directory(new.path);
            let (_, info) = self.check_move(&from, &to, must_be_dir, may_replace, user)?;
            // Nobody may be on the way through a directory while it moves to another place.
            if info.is_dir() && from.dir != to.dir {
                return Ok(None);
            }
            if !self.has_kept_move((dir, moved), (to_dir, to.node))? {
                return Ok(None);
            }
            let volume = self.volume_to_change(dir)?;
            volume.rename((dir.ino, &from.name), (to_dir.ino, &to.name))?;
            self.forget_shared(dir).map(Some)
        })())
    }

    pub(super) fn link_shared(
        &self,
        old: At,
        new: At,
        follow: bool,
        user: Credentials,
    ) -> Option<FsResult<()>> {
        unless_rare((|| {
            let (file, name, reach) = self.find_named(old, follow, user)?;
            let place = self.walk(new, false, user)?;
            if self.needs_copy(old, name.as_ref(), file) {
                return Ok(None);
            }
            let Some(dir) = self.real_directory(place.dir) else {
                return Ok(None);
            };
            let Some(_changing) = self.begin_change([dir, file])? else {
                return Ok(None);
            };
            if !self.is_still(&place)? || self.info(file)?.links == 0 {
                return Ok(None);
            }
            let known = (file, name.as_ref(), reach);
            self.check_link(known, &place, must_be_directory(new.path), user)?;
            if dir.mount != file.mount {
                return Ok(None);
            }
            let is_kept = match &name {
                Some(name) => self.has_kept_file(name.dir, file)?,
                None => true,
            };
            if !is_kept || !self.has_kept_names(dir)? {
                return Ok(None);
            }
            let volume = self.volume_to_change(dir)?;
            volume.link(dir.ino, &place.name, file.ino).map(Some)
        })())
    }

    pub(super) fn set_attributes_shared(
        &self,
        at: At,
        follow: bool,
        wanted: SetAttributes,
        user: Credentials,
    ) -> Option<FsResult<()>> {
        unless_rare((|| {
            let (node, name, reach) = self.find_named(at, follow, user)?;
            if !reach.allows(fences::WRITE) {
                return Err(VfsError::ReadOnly);
            }
            if self.is_watched(node, name.as_ref()) || self.needs_copy(at, name.as_ref(), node) {
                return Ok(None);
            }
            let Some(_changing) = self.begin_change([node])? else {
                return Ok(None);
            };
            if self.info(node)?.links == 0 && !at.path.is_empty() {
                return Ok(None);
            }
            if !self.has_kept_details(name.as_ref(), node)? {
                return Ok(None);
            }
            let new = self.plan_attributes(node, wanted, user)?;
            let volume = self.volume_to_change(node)?;
            if let Some(mode) = new.mode {
                volume.set_mode(node.ino, mode)?;
            }
            if let Some((owner, group)) = new.owner {
                volume.set_owner(node.ino, owner, group)?;
            }
            if let Some(times) = new.times {
                volume.set_times(node.ino, times)?;
            }
            Ok(Some(()))
        })())
    }
}
