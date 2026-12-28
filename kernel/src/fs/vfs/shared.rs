//! What programs do most often, for many of them at the same time: opening files that exist to read
//! them, reading, and closing. These methods return nothing if it is not one of the simple cases.
//! Then the caller needs the file system alone, and does the same with `Vfs::open` and the others.

use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use super::{
    At, Credentials, DeviceKind, File, FsResult, NodeKind, NodeRef, Object, OpenCell, OpenFile,
    OpenOptions, Stream, Vfs, VfsError, Volume, check_open_rights, notices::Name, sched,
};

impl Vfs {
    pub(super) fn open_shared(
        &self,
        at: At,
        options: OpenOptions,
        user: Credentials,
    ) -> Option<FsResult<Arc<OpenCell>>> {
        let changes = options.write || options.create || options.truncate || options.append;
        if changes {
            return None;
        }
        match self.try_open_shared(at, options, user) {
            // The other way makes room first.
            Err(VfsError::OutOfMemory) => None,
            result => result.transpose(),
        }
    }

    fn try_open_shared(
        &self,
        at: At,
        options: OpenOptions,
        user: Credentials,
    ) -> FsResult<Option<Arc<OpenCell>>> {
        let place = self.walk(at, !options.no_follow, user)?;
        let node = place.node.ok_or(VfsError::NotFound)?;
        let info = self.info(node)?;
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
        let name = Name::of(&place);
        if self.is_watched(node, name.as_ref()) || !self.retain_shared(node) {
            return Ok(None);
        }
        let is_below = name.as_ref().is_some_and(|name| self.is_below(name, node));
        Ok(Some(self.add_open(OpenFile {
            read: options.read && !options.is_only_path,
            write: false,
            flags: options.flags,
            name,
            is_below,
            ..OpenFile::new(Object::Node(node, info.kind), false)
        })))
    }

    /// The same as `retain`. Returns false if that has to change more than a number.
    pub(super) fn retain_shared(&self, node: NodeRef) -> bool {
        match self.volume(node) {
            Ok(Volume::Ext2(fs)) => fs.retain(node.ino),
            Ok(Volume::Memory(fs)) => fs.retain(node.ino),
            Ok(Volume::Proc) => {}
            _ => return false,
        }
        true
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
        // Two threads that read the same open file get different parts of it.
        if file.is_reading.swap(true, Ordering::Acquire) {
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
        file.is_reading.store(false, Ordering::Release);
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
        let is_simple = !file.write && file.lock.is_none() && file.fifo.is_none();
        if !is_simple || !self.records.is_empty() || self.is_watched(node, file.name.as_ref()) {
            return None;
        }
        // The last one who closes something there ends the mount.
        if self.is_layer(node) || self.mount_ref(node.mount).ok()?.is_detached {
            return None;
        }
        let is_released = match self.volume(node).ok()? {
            Volume::Ext2(fs) => fs.release_if_kept(node.ino).ok()?,
            Volume::Memory(fs) => fs.release_if_kept(node.ino).ok()?,
            Volume::Proc => true,
            _ => false,
        };
        is_released.then(|| {
            self.open.remove(cell);
            Ok(())
        })
    }
}
