//! Layers: directories as others are, together with changes that are kept somewhere else.
//!
//! A layer has a directory below, which it never changes, and one for the changes. In that
//! one, `files` has everything that is new or different, `gone` has an empty file for each
//! name below that must not be seen any more, both with the directories that lead there, and
//! `new` has files while they are copied. Programs can read all this, and so apply it.
//!
//! Only directories belong to the layer itself, with numbers of their own. A file is always the
//! real one: below, or among the changes. So contents, mappings, and locks need nothing from
//! here, but whoever changes a file has to call `own` before. That one asks for a copy, which
//! is made without the lock of the file system.

use alloc::{collections::BTreeMap, format, string::String, sync::Arc, vec, vec::Vec};
use core::iter;

use super::{
    At, Credentials, DirectoryEntry, File, FsResult, Ino, Name, NewContent, NewNode, NewTimes,
    NodeInfo, NodeKind, NodeRef, Object, OpenCell, OpenFile, Vfs, VfsError, fences, notices, put,
    saving, with_vfs,
};
use crate::{
    security::{Access, UserId},
    sync::spinlock::SpinLock,
};

/// Numbers of layers begin here, instead of those of mounts.
const FIRST: usize = 1 << 16;
/// Numbers of directories that exist only in the layer.
const OWN_NUMBERS: Ino = 1 << 48;
const FILES: &str = "files";
const GONE: &str = "gone";
const NEW: &str = "new";
const PAGE: usize = 4096;
/// How much of a file is copied at a time.
const CHUNK: usize = 64 * PAGE;

pub(super) struct Layer {
    /// The directory that it covers, and its own number for that.
    below: NodeRef,
    root: Ino,
    /// Where the changes are.
    changes: NodeRef,
    new: NodeRef,
    maker: UserId,
    names: SpinLock<Names>,
    /// How often each directory is in use. The layer goes with the last one.
    handles: BTreeMap<Ino, usize>,
}

/// The directories that somebody has seen.
struct Names {
    dirs: BTreeMap<Ino, Dir>,
    /// Their numbers, by what they are below and above.
    numbers: BTreeMap<(Option<NodeRef>, Option<NodeRef>), Ino>,
    next: Ino,
    /// Looking for a name cannot change volumes. `settle` does this later.
    to_retain: Vec<NodeRef>,
    to_release: Vec<NodeRef>,
}

/// Each of the three keeps its directory in use, so that nothing else gets the number.
#[derive(Clone)]
struct Dir {
    parent: Ino,
    name: String,
    below: Option<NodeRef>,
    above: Option<NodeRef>,
    /// Which of its names below must not be seen.
    gone: Option<NodeRef>,
    is_removed: bool,
}

impl Dir {
    fn parts(&self) -> impl Iterator<Item = NodeRef> {
        [self.below, self.above, self.gone].into_iter().flatten()
    }
}

impl Names {
    /// The number of a directory, also of one that nobody has seen before.
    fn number(&mut self, dir: Dir) -> Ino {
        let key = (dir.below, dir.above);
        if let Some(ino) = self.numbers.get(&key)
            && let Some(known) = self.dirs.get_mut(ino)
        {
            known.parent = dir.parent;
            if known.name != dir.name {
                known.name = dir.name;
            }
            if known.gone != dir.gone {
                self.to_release.extend(known.gone);
                self.to_retain.extend(dir.gone);
                known.gone = dir.gone;
            }
            return *ino;
        }
        // Programs then see the same number as outside, if it is free.
        let below = dir.below.map(|below| below.ino);
        let ino = match below.filter(|ino| *ino < OWN_NUMBERS && !self.dirs.contains_key(ino)) {
            Some(ino) => ino,
            None => {
                self.next += 1;
                self.next
            }
        };
        self.to_retain.extend(dir.parts());
        self.numbers.insert(key, ino);
        self.dirs.insert(ino, dir);
        ino
    }
}

impl Layer {
    fn dir(&self, ino: Ino) -> FsResult<Dir> {
        let names = self.names.lock();
        names.dirs.get(&ino).cloned().ok_or(VfsError::NotFound)
    }
}

/// A file that has to be copied before it can be changed.
pub(super) struct Copy {
    name: Name,
    node: NodeRef,
    keeps_contents: bool,
    /// An open file that refers to it, and has to refer to the copy.
    handle: Option<Arc<OpenCell>>,
}

/// Finds names and changes them, in volumes and in layers.
impl Vfs {
    fn layer(&self, node: NodeRef) -> Option<&Layer> {
        self.layers.get(node.mount.checked_sub(FIRST)?)?.as_ref()
    }

    fn layer_mut(&mut self, node: NodeRef) -> FsResult<&mut Layer> {
        let index = node.mount.checked_sub(FIRST).ok_or(VfsError::Invalid)?;
        let layer = self.layers.get_mut(index).and_then(Option::as_mut);
        layer.ok_or(VfsError::NotFound)
    }

    pub(super) fn is_layer(&self, node: NodeRef) -> bool {
        node.mount >= FIRST
    }

    /// What a directory in a layer is without that.
    fn below(&self, node: NodeRef) -> Option<NodeRef> {
        self.layer(node)?.names.lock().dirs.get(&node.ino)?.below
    }

    /// Whether this is a directory, or that directory in a layer.
    pub(super) fn is_same(&self, real: NodeRef, node: NodeRef) -> bool {
        iter::successors(Some(node), |node| self.below(*node)).any(|node| node == real)
    }

    /// Something on the volume where changes to this are saved.
    pub(super) fn storage(&self, node: NodeRef) -> NodeRef {
        let next = |node: &NodeRef| Some(self.layer(*node)?.changes);
        iter::successors(Some(node), next).last().unwrap_or(node)
    }

    /// The directory above in the same layer, or that which the whole layer covers.
    pub(super) fn above_in_layer(
        &self,
        node: NodeRef,
    ) -> FsResult<Option<Result<NodeRef, NodeRef>>> {
        let Some(layer) = self.layer(node) else {
            return Ok(None);
        };
        if node.ino == layer.root {
            return Ok(Some(Err(layer.below)));
        }
        let ino = layer.dir(node.ino)?.parent;
        Ok(Some(Ok(NodeRef { ino, ..node })))
    }

    pub(super) fn info(&self, node: NodeRef) -> FsResult<NodeInfo> {
        let Some(layer) = self.layer(node) else {
            return self.volume(node)?.info(node.ino);
        };
        let dir = layer.dir(node.ino)?;
        let below = match (dir.below, dir.above) {
            // Only then it matters.
            (Some(_), Some(_)) if layer.maker == 0 => None,
            (Some(below), _) => Some(self.info(below)?),
            _ => None,
        };
        let above = dir.above.map(|above| self.info(above)).transpose()?;
        let mut info = match (above, below) {
            // The maker cannot create directories of others, nor may they decide about these.
            (Some(above), Some(below)) if below.metadata.owner != layer.maker => NodeInfo {
                metadata: below.metadata,
                ..above
            },
            (Some(info), _) | (None, Some(info)) => info,
            (None, None) => return Err(VfsError::NotFound),
        };
        info.ino = node.ino;
        if dir.is_removed {
            info.links = 0;
        }
        Ok(info)
    }

    fn is_directory(&self, node: NodeRef) -> FsResult<bool> {
        Ok(self.is_layer(node) || self.info(node)?.is_dir())
    }

    /// What has a name in a directory, without what is mounted there.
    pub(super) fn lookup(&self, dir: NodeRef, name: &str) -> FsResult<Option<NodeRef>> {
        let Some(layer) = self.layer(dir) else {
            let found = self.volume(dir)?.lookup(dir.ino, name)?;
            return Ok(found.map(|ino| NodeRef { ino, ..dir }));
        };
        let own = layer.dir(dir.ino)?;
        let find = |dir: Option<NodeRef>| dir.map_or(Ok(None), |dir| self.lookup(dir, name));
        let (above, mark) = (find(own.above)?, find(own.gone)?);
        let gone = match mark {
            Some(mark) if self.is_directory(mark)? => Some(mark),
            _ => None,
        };
        let below = match mark.is_some() && gone.is_none() {
            true => None,
            false => find(own.below)?,
        };
        let below_dir = match below {
            Some(below) if self.is_directory(below)? => Some(below),
            _ => None,
        };
        let (below, above) = match (below, above) {
            (_, Some(above)) if !self.is_directory(above)? => return Ok(Some(above)),
            (Some(below), None) if below_dir.is_none() => return Ok(Some(below)),
            (None, None) => return Ok(None),
            (_, above) => (below_dir, above),
        };
        let ino = layer.names.lock().number(Dir {
            parent: dir.ino,
            name: String::from(name),
            below,
            above,
            gone,
            is_removed: false,
        });
        Ok(Some(NodeRef { ino, ..dir }))
    }

    pub(super) fn list(&self, dir: NodeRef) -> FsResult<Vec<DirectoryEntry>> {
        let Some(layer) = self.layer(dir) else {
            return self.volume(dir)?.list(dir.ino);
        };
        let own = layer.dir(dir.ino)?;
        if own.is_removed {
            return Ok(Vec::new());
        }
        let list = |dir: Option<NodeRef>| dir.map_or(Ok(Vec::new()), |dir| self.list(dir));
        let mut entries = list(own.above)?;
        for entry in &mut entries {
            if entry.kind == NodeKind::Directory
                && let Some(node) = self.lookup(dir, &entry.name)?
            {
                entry.ino = node.ino;
            }
        }
        let marks = list(own.gone)?;
        let marks = marks.iter().filter(|mark| mark.kind != NodeKind::Directory);
        let mut hidden: Vec<String> = marks.map(|mark| mark.name.clone()).collect();
        hidden.extend(entries.iter().map(|entry| entry.name.clone()));
        hidden.sort_unstable();
        let below = list(own.below)?.into_iter();
        entries.extend(below.filter(|entry| hidden.binary_search(&entry.name).is_err()));
        Ok(entries)
    }

    /// The name of a directory in the one above.
    pub(super) fn name_in(&self, parent: NodeRef, node: NodeRef) -> FsResult<String> {
        if let Some(layer) = self.layer(node) {
            let dir = layer.dir(node.ino)?;
            return match dir.is_removed {
                true => Err(VfsError::NotFound),
                false => Ok(dir.name),
            };
        }
        let mut entries = self.list(parent)?.into_iter();
        let found = entries.find(|entry| entry.ino == node.ino);
        Ok(found.ok_or(VfsError::NotFound)?.name)
    }

    /// Creates something. Nothing has the name yet.
    pub(super) fn make(&mut self, dir: NodeRef, name: &str, node: &NewNode) -> FsResult<NodeRef> {
        if !self.is_layer(dir) {
            let ino = self.volume_to_change(dir)?.create(dir.ino, name, node)?;
            return Ok(NodeRef { ino, ..dir });
        }
        let above = self.ensure_above(dir)?;
        let made = self.make(above, name, node)?;
        match node.content {
            NewContent::Directory => self.lookup(dir, name)?.ok_or(VfsError::Io),
            _ => Ok(made),
        }
    }

    pub(super) fn remove_name(&mut self, dir: NodeRef, name: &str) -> FsResult<()> {
        if !self.is_layer(dir) {
            return self.volume_to_change(dir)?.unlink(dir.ino, name);
        }
        let node = self.lookup(dir, name)?.ok_or(VfsError::NotFound)?;
        if self.is_layer(node) {
            return Err(VfsError::IsDirectory);
        }
        let above = self.ensure_above(dir)?;
        let is_above = self.lookup(above, name)?.is_some();
        self.hide(dir, name)?;
        match is_above {
            true => self.remove_name(above, name),
            false => self.touch(above),
        }
    }

    pub(super) fn remove_empty(&mut self, dir: NodeRef, name: &str) -> FsResult<()> {
        if !self.is_layer(dir) {
            return self.volume_to_change(dir)?.remove_directory(dir.ino, name);
        }
        let node = self.lookup(dir, name)?.ok_or(VfsError::NotFound)?;
        if !self.is_layer(node) {
            return Err(VfsError::NotDirectory);
        }
        if !self.list(node)?.is_empty() {
            return Err(VfsError::NotEmpty);
        }
        self.settle();
        let above = self.ensure_above(dir)?;
        let own = self.layer_mut(node)?.dir(node.ino)?;
        if let Some(gone) = own.gone {
            // Everything in it is hidden, and now also the directory.
            for entry in self.list(gone)? {
                self.remove_name(gone, &entry.name)?;
            }
            let marks = self.ensure_gone(dir)?;
            self.remove_empty(marks, name)?;
        }
        self.hide(dir, name)?;
        match own.above {
            Some(_) => self.remove_empty(above, name)?,
            None => self.touch(above)?,
        }
        let layer = self.layer_mut(node)?;
        let mut names = layer.names.lock();
        names.numbers.remove(&(own.below, own.above));
        if let Some(dir) = names.dirs.get_mut(&node.ino) {
            dir.is_removed = true;
        }
        drop(names);
        self.end_watches(node, notices::DELETE_SELF);
        self.forget_removed(node)
    }

    /// Gives a file another name. It belongs to the volume, or is above in the layer.
    pub(super) fn add_name(&mut self, dir: NodeRef, name: &str, node: NodeRef) -> FsResult<()> {
        if self.is_layer(dir) {
            let above = self.ensure_above(dir)?;
            return self.add_name(above, name, node);
        }
        if dir.mount != node.mount {
            return Err(VfsError::CrossDevice);
        }
        self.volume_to_change(dir)?.link(dir.ino, name, node.ino)
    }

    /// Moves something in a volume or in a layer. The caller has called `own` for a file.
    pub(super) fn move_name(
        &mut self,
        (from, from_name): (NodeRef, &str),
        (to, to_name): (NodeRef, &str),
    ) -> FsResult<()> {
        if from.mount != to.mount {
            return Err(VfsError::CrossDevice);
        }
        if !self.is_layer(from) {
            let volume = self.volume_to_change(from)?;
            return volume.rename((from.ino, from_name), (to.ino, to_name));
        }
        let node = self.lookup(from, from_name)?.ok_or(VfsError::NotFound)?;
        let replaced = self.lookup(to, to_name)?;
        if replaced == Some(node) {
            return Ok(());
        }
        // What is in it would have to be copied. Programs do that themselves after this error.
        if self.below(node).is_some() {
            return Err(VfsError::CrossDevice);
        }
        let is_dir = self.is_layer(node);
        match replaced.map(|replaced| self.is_layer(replaced)) {
            Some(false) if is_dir => return Err(VfsError::NotDirectory),
            Some(true) if !is_dir => return Err(VfsError::IsDirectory),
            Some(true) => self.remove_empty(to, to_name)?,
            _ => {}
        }
        let (above, to_above) = (self.ensure_above(from)?, self.ensure_above(to)?);
        self.hide(from, from_name)?;
        self.move_name((above, from_name), (to_above, to_name))?;
        if is_dir {
            let layer = self.layer_mut(node)?;
            if let Some(dir) = layer.names.get_mut().dirs.get_mut(&node.ino) {
                dir.parent = to.ino;
                dir.name = String::from(to_name);
            }
        }
        Ok(())
    }

    pub(super) fn put_mode(&mut self, node: NodeRef, mode: u16) -> FsResult<()> {
        if self.is_layer(node) {
            let above = self.ensure_above(node)?;
            return self.put_mode(above, mode);
        }
        self.volume_to_change(node)?.set_mode(node.ino, mode)
    }

    pub(super) fn put_owner(&mut self, node: NodeRef, owner: u32, group: u32) -> FsResult<()> {
        if self.is_layer(node) {
            let above = self.ensure_above(node)?;
            return self.put_owner(above, owner, group);
        }
        self.volume_to_change(node)?
            .set_owner(node.ino, owner, group)
    }

    pub(super) fn put_times(&mut self, node: NodeRef, times: NewTimes) -> FsResult<()> {
        if self.is_layer(node) {
            let above = self.ensure_above(node)?;
            return self.put_times(above, times);
        }
        self.volume_to_change(node)?.set_times(node.ino, times)
    }

    pub(super) fn retain(&mut self, node: NodeRef) -> FsResult<()> {
        if self.is_layer(node) {
            *self.layer_mut(node)?.handles.entry(node.ino).or_default() += 1;
        } else {
            self.volume_mut(node)?.retain(node.ino);
        }
        Ok(())
    }

    pub(super) fn release(&mut self, node: NodeRef) -> FsResult<()> {
        if !self.is_layer(node) {
            return self.volume_mut(node)?.release(node.ino);
        }
        let handles = &mut self.layer_mut(node)?.handles;
        let count = handles.get_mut(&node.ino).ok_or(VfsError::NotFound)?;
        *count -= 1;
        if *count > 0 {
            return Ok(());
        }
        handles.remove(&node.ino);
        if !handles.is_empty() {
            return self.forget_removed(node);
        }
        self.settle();
        let layer = self.layers[node.mount - FIRST].take();
        self.end_watches_of_mount(node.mount);
        let layer = layer.ok_or(VfsError::NotFound)?;
        let mut result = Ok(());
        for dir in layer.names.into_inner().dirs.into_values() {
            for part in dir.parts() {
                result = result.and(self.release(part));
            }
        }
        result
            .and(self.release(layer.new))
            .and(self.release(layer.changes))
    }

    /// Does what `lookup` has left to do.
    pub(super) fn settle(&mut self) {
        for index in 0..self.layers.len() {
            let Some(layer) = &mut self.layers[index] else {
                continue;
            };
            let names = layer.names.get_mut();
            let to_retain = core::mem::take(&mut names.to_retain);
            let to_release = core::mem::take(&mut names.to_release);
            for node in to_retain {
                let _ = self.retain(node);
            }
            for node in to_release {
                let _ = self.release(node);
            }
        }
    }

    /// Lets go of a directory that was removed, once nobody uses it.
    fn forget_removed(&mut self, node: NodeRef) -> FsResult<()> {
        self.settle();
        let layer = self.layer_mut(node)?;
        let is_used = layer.handles.contains_key(&node.ino);
        let dirs = &mut layer.names.get_mut().dirs;
        if is_used || !dirs.get(&node.ino).is_some_and(|dir| dir.is_removed) {
            return Ok(());
        }
        let parts: Vec<_> = dirs.remove(&node.ino).iter().flat_map(Dir::parts).collect();
        parts.into_iter().try_for_each(|part| self.release(part))
    }

    fn touch(&mut self, node: NodeRef) -> FsResult<()> {
        let mtime = Some(crate::time::now_nanos());
        self.put_times(node, NewTimes { atime: None, mtime })
    }

    /// The directories from the first that has what is wanted down to this one.
    fn chain(&self, node: NodeRef, has: impl Fn(&Dir) -> bool) -> FsResult<Vec<NodeRef>> {
        let layer = self.layer(node).ok_or(VfsError::NotFound)?;
        let mut chain = vec![node];
        let mut dir = layer.dir(node.ino)?;
        while !has(&dir) {
            let ino = dir.parent;
            chain.push(NodeRef { ino, ..node });
            dir = layer.dir(ino)?;
        }
        chain.reverse();
        Ok(chain)
    }

    /// The directory for changes in this one. Gives the node itself outside of layers.
    fn ensure_above(&mut self, node: NodeRef) -> FsResult<NodeRef> {
        if !self.is_layer(node) {
            return Ok(node);
        }
        self.settle();
        let chain = self.chain(node, |dir| dir.above.is_some())?;
        let layer = self.layer_mut(node)?;
        let maker = layer.maker;
        let first = layer.dir(chain[0].ino)?.above;
        let mut above = first.ok_or(VfsError::NotFound)?;
        for node in &chain[1..] {
            let dir = self.layer_mut(*node)?.dir(node.ino)?;
            let info = self.info(dir.below.ok_or(VfsError::NotFound)?)?;
            let is_own = maker == 0 || info.metadata.owner == maker;
            let new = NewNode {
                content: NewContent::Directory,
                owner: if is_own { info.metadata.owner } else { maker },
                group: info.metadata.group,
                mode: if is_own { info.metadata.mode.0 } else { 0o700 },
            };
            let parent = self.info(above)?;
            let made = self.make(above, &dir.name, &new)?;
            // Nobody has changed anything yet.
            self.put_times(made, times(&info))?;
            self.put_times(above, times(&parent))?;
            self.retain(made)?;
            let names = self.layer_mut(*node)?.names.get_mut();
            names.numbers.remove(&(dir.below, None));
            names.numbers.insert((dir.below, Some(made)), node.ino);
            if let Some(dir) = names.dirs.get_mut(&node.ino) {
                dir.above = Some(made);
            }
            above = made;
        }
        self.settle();
        Ok(above)
    }

    /// The same for the names that must not be seen.
    fn ensure_gone(&mut self, node: NodeRef) -> FsResult<NodeRef> {
        self.settle();
        let chain = self.chain(node, |dir| dir.gone.is_some())?;
        let layer = self.layer_mut(node)?;
        let new = NewNode {
            content: NewContent::Directory,
            owner: layer.maker,
            group: 0,
            mode: 0o700,
        };
        let first = layer.dir(chain[0].ino)?.gone;
        let mut gone = first.ok_or(VfsError::NotFound)?;
        for node in &chain[1..] {
            let name = self.layer_mut(*node)?.dir(node.ino)?.name;
            gone = self.make(gone, &name, &new)?;
            self.retain(gone)?;
            let names = self.layer_mut(*node)?.names.get_mut();
            if let Some(dir) = names.dirs.get_mut(&node.ino) {
                dir.gone = Some(gone);
            }
        }
        self.settle();
        Ok(gone)
    }

    /// Makes sure that a name below is not seen any more.
    fn hide(&mut self, dir: NodeRef, name: &str) -> FsResult<()> {
        let own = self.layer_mut(dir)?.dir(dir.ino)?;
        let find = |dir: Option<NodeRef>| dir.map_or(Ok(None), |dir| self.lookup(dir, name));
        if find(own.below)?.is_none() || find(own.gone)?.is_some() {
            return Ok(());
        }
        let gone = self.ensure_gone(dir)?;
        let mark = NewNode {
            content: NewContent::File,
            owner: self.layer_mut(dir)?.maker,
            group: 0,
            mode: 0o600,
        };
        self.make(gone, name, &mark).map(drop)
    }
}

/// Files that somebody wants to change.
impl Vfs {
    /// Whether a file was found under a name in a layer, and is not a copy there.
    pub(super) fn is_below(&self, name: &Name, node: NodeRef) -> bool {
        let Some(Ok(dir)) = self.layer(name.dir).map(|layer| layer.dir(name.dir.ino)) else {
            return false;
        };
        let find = |dir| self.lookup(dir, &name.name).ok().flatten() == Some(node);
        // It can also be there because a sandbox replaces something.
        !self.is_layer(node) && !dir.above.is_some_and(find) && find(name.dir)
    }

    /// Has to come before each change of an existing file that was found at `at`. If the file is
    /// one below a layer, this asks for a copy and fails. Then the caller must have changed
    /// nothing, because `saving::with_space` calls it again after the copy was made.
    pub(super) fn own(
        &mut self,
        at: At,
        name: Option<&Name>,
        node: NodeRef,
        keeps_contents: bool,
    ) -> FsResult<()> {
        if self.layers.is_empty() || self.is_layer(node) {
            return Ok(());
        }
        let handle = at.base.filter(|_| at.path.is_empty());
        let is_below = name.is_some_and(|name| self.is_below(name, node));
        if !is_below {
            // It was below when it was opened. It is not known any more as what.
            return match handle.map(|handle| self.file(handle)).transpose()? {
                Some(file) if file.is_below => Err(VfsError::ReadOnly),
                _ => Ok(()),
            };
        }
        let name = name.cloned().ok_or(VfsError::ReadOnly)?;
        self.wanted = Some(Copy {
            name,
            node,
            keeps_contents,
            handle: handle.map(|handle| handle.0.cell().cloned()).transpose()?,
        });
        Err(VfsError::IsBelow)
    }

    /// Creates the copy under a name that is only for this. Returns that, and both files if there
    /// are contents to copy.
    fn start_copy(&mut self, copy: &Copy) -> FsResult<(String, Option<[Arc<OpenCell>; 2]>)> {
        let info = self.info(copy.node)?;
        let layer = self.layer_mut(copy.name.dir)?;
        let new = layer.new;
        let names = layer.names.get_mut();
        names.next += 1;
        let place = format!("{}", names.next);
        if self.room(new) == 0 {
            return Err(VfsError::NoSpace);
        }
        let target = match info.kind {
            NodeKind::Symlink => self.volume(copy.node)?.read_link(copy.node.ino)?,
            _ => Vec::new(),
        };
        let content = match info.kind {
            NodeKind::File => NewContent::File,
            NodeKind::Symlink => {
                NewContent::Symlink(str::from_utf8(&target).map_err(|_| VfsError::Utf8)?)
            }
            NodeKind::Fifo => NewContent::Fifo,
            NodeKind::Socket => NewContent::Socket,
            NodeKind::Directory | NodeKind::Device(_) => return Err(VfsError::ReadOnly),
        };
        let node = NewNode {
            content,
            owner: info.metadata.owner,
            group: info.metadata.group,
            mode: 0o600,
        };
        let made = self.make(new, &place, &node)?;
        if info.kind != NodeKind::File || !copy.keeps_contents || info.size == 0 {
            return Ok((place, None));
        }
        let files = [(copy.node, false), (made, true)].map(|(node, is_new)| {
            self.retain(node)?;
            Ok::<_, VfsError>(self.add_open(OpenFile {
                read: true,
                write: is_new,
                ..OpenFile::new(Object::Node(node, NodeKind::File), false)
            }))
        });
        let [from, to] = files;
        Ok((place, Some([from?, to?])))
    }

    fn finish_copy(&mut self, copy: &Copy, place: &str) -> FsResult<()> {
        let Copy { name, node, .. } = copy;
        let layer = self.layer_mut(name.dir)?;
        let (new, maker) = (layer.new, layer.maker);
        if !self.is_below(name, *node) {
            // Somebody else was faster, or it is gone.
            return self.remove_name(new, place);
        }
        let info = self.info(*node)?;
        let above = self.ensure_above(name.dir)?;
        let made = self.lookup(new, place)?.ok_or(VfsError::NotFound)?;
        let mode = match maker {
            0 => info.metadata.mode.0,
            // The copy can be older than the file, so it must not get special rights.
            _ => info.metadata.without_privileges(),
        };
        if info.kind != NodeKind::Symlink {
            self.put_mode(made, mode)?;
        }
        self.put_times(made, times(&info))?;
        let before = self.info(above)?;
        self.move_name((new, place), (above, &name.name))?;
        self.put_times(above, times(&before))?;
        let Some(cell) = &copy.handle else {
            return Ok(());
        };
        self.retain(made)?;
        let file = cell.get_mut(self);
        file.object = Object::Node(made, info.kind);
        file.is_below = false;
        self.release(*node)
    }

    /// Shows a directory together with changes in the place of it, and returns that.
    pub(super) fn add_layer(
        &mut self,
        below: NodeRef,
        changes: NodeRef,
        user: Credentials,
    ) -> FsResult<NodeRef> {
        let info = self.info(changes)?;
        if !info.is_dir() || !self.is_directory(below)? {
            return Err(VfsError::NotDirectory);
        }
        // Nobody else may put something there.
        let metadata = info.metadata;
        if metadata.owner != user.euid || metadata.mode.0 & 0o022 != 0 {
            return Err(VfsError::NotOwner);
        }
        if !metadata.can_change_directory(user) || !metadata.can_access(user, Access::Read) {
            return Err(VfsError::PermissionDenied);
        }
        let known = self.layers.iter().enumerate();
        let mut known = known.filter_map(|(index, layer)| Some((index, layer.as_ref()?)));
        if let Some((index, layer)) = known.find(|(_, layer)| layer.changes == changes) {
            return match layer.below == below {
                true => Ok(NodeRef {
                    mount: FIRST + index,
                    ino: layer.root,
                }),
                false => Err(VfsError::Busy),
            };
        }
        let mut parts = [changes; 3];
        for (part, name) in parts.iter_mut().zip([FILES, GONE, NEW]) {
            let node = NewNode {
                content: NewContent::Directory,
                owner: user.euid,
                group: user.egid,
                mode: 0o700,
            };
            *part = match self.lookup(changes, name)? {
                Some(part) if self.is_directory(part)? => part,
                Some(_) => return Err(VfsError::NotDirectory),
                None => self.make(changes, name, &node)?,
            };
        }
        let [files, gone, new] = parts;
        // From copies that a power cut has interrupted.
        for entry in self.list(new)? {
            self.remove_name(new, &entry.name)?;
        }
        let mut names = Names {
            dirs: BTreeMap::new(),
            numbers: BTreeMap::new(),
            next: OWN_NUMBERS,
            to_retain: vec![changes, new],
            to_release: Vec::new(),
        };
        let root = names.number(Dir {
            parent: 0,
            name: String::new(),
            below: Some(below),
            above: Some(files),
            gone: Some(gone),
            is_removed: false,
        });
        let layer = Layer {
            below,
            root,
            changes,
            new,
            maker: user.euid,
            names: SpinLock::new(names),
            handles: BTreeMap::new(),
        };
        let index = put(&mut self.layers, layer);
        self.settle();
        Ok(NodeRef {
            mount: FIRST + index,
            ino: root,
        })
    }

    /// What a directory from outside is in the layers around these programs.
    pub(super) fn inside(&self, fences: &fences::Fences, node: NodeRef) -> FsResult<NodeRef> {
        let mut node = node;
        // One that replaces something in a layer is where it belongs.
        while let Some(next) = self.enter_layer(fences, node)?
            && next != node
        {
            node = next;
        }
        Ok(node)
    }

    fn enter_layer(&self, fences: &fences::Fences, node: NodeRef) -> FsResult<Option<NodeRef>> {
        if !fences.have_layers(self) {
            return Ok(None);
        }
        let mut chain = vec![node];
        let mut here = node;
        let mut layer = loop {
            if let Some(layer) = fences.layer_over(self, here) {
                break layer;
            }
            let above = self.parent_outside(fences, here)?;
            if above == here {
                return Ok(None);
            }
            chain.push(above);
            here = above;
        };
        for pair in chain.windows(2).rev() {
            let name = self.name_in(pair[1], fences.step_out(self, pair[0]))?;
            let child = self.child(fences, layer, &name)?;
            layer = child.ok_or(VfsError::NotFound)?.node;
        }
        Ok(Some(layer))
    }
}

impl Copy {
    /// Makes the copy. The caller has no locks.
    pub(super) fn run(&self) -> FsResult<()> {
        let (place, files) = saving::with_space(|vfs| vfs.start_copy(self))?;
        let result = match files {
            Some(files) => copy_contents(files.map(File::new)),
            None => Ok(()),
        };
        let result = result.and_then(|()| saving::with_space(|vfs| vfs.finish_copy(self, &place)));
        if result.is_err() {
            with_vfs(|vfs| {
                let new = vfs.layer_mut(self.name.dir)?.new;
                vfs.remove_name(new, &place)
            })
            .ok();
        }
        result
    }
}

/// Copies what is not zero.
fn copy_contents([from, to]: [File; 2]) -> FsResult<()> {
    let size = from.stat()?.info.size;
    to.truncate(size)?;
    let mut buffer = vec![0; CHUNK];
    let mut offset = 0;
    while offset < size {
        if crate::process::must_end() {
            return Err(VfsError::Io);
        }
        let count = from.read_at(offset, &mut buffer)?;
        if count == 0 {
            break;
        }
        let is_zero = |page: &&[u8]| page.iter().all(|byte| *byte == 0);
        let pages = buffer[..count].chunks(PAGE);
        let start = pages.clone().take_while(is_zero).count() * PAGE;
        let end = count
            - pages
                .rev()
                .take_while(is_zero)
                .map(<[u8]>::len)
                .sum::<usize>();
        let mut done = start;
        while done < end {
            done += to.write_at(offset + done as u64, &buffer[done..end])?;
        }
        offset += count as u64;
    }
    Ok(())
}

fn times(info: &NodeInfo) -> NewTimes {
    NewTimes {
        atime: Some(info.atime),
        mtime: Some(info.mtime),
    }
}
