//! Restore points: how a directory was at some moment, with everything in it and whoever changes it.
//!
//! Changes happen where they always do. Only before the first change of something that was there
//! already, the old version goes to a store, which is another directory of the same volume:
//!
//! | In the store | What it is |
//! | --- | --- |
//! | `files/N` | The old version of file N: the file itself under one more name when it was removed, moved, or replaced, or a copy when somebody wants to write to it |
//! | `details/N` | An empty file with the old owner, mode, and times of file N |
//! | `dirs/N` | The names that were in directory N, with their numbers |
//! | `gone/N` | The same for a directory that was removed since |
//! | `large/N` | File N has changed, and was too large for a copy |
//! | `ended` | Exists, and says when, once nothing is kept any more |
//!
//! What was made since needs none of this. Programs, such as `undo`, compare the store with the
//! directory. Directories cannot be moved out or in, as if there were another volume.
//!
//! Files that somebody has opened for writing before the restore point are not protected from that
//! program.

use alloc::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::fmt::Write;

use super::{
    Credentials, File, FsResult, Ino, Name, NewContent, NewNode, NodeKind, NodeRef, OpenCell, Vfs,
    VfsError, Volume,
    layers::{Wanted, copy_contents, times},
    saving,
};
use crate::sync::spinlock::SpinLock;

/// Larger files are not copied before somebody writes to them, because everybody would have to wait
/// for that.
const LARGEST_COPY: u64 = 256 << 20;
const MOST_POINTS: usize = 64;
/// How many directories a restore point remembers to be in it, or not.
const MOST_KNOWN: usize = 1 << 16;

const FILES: &str = "files";
const DETAILS: &str = "details";
const DIRS: &str = "dirs";
const GONE: &str = "gone";
const LARGE: &str = "large";
const NEW: &str = "new";
const ENDED: &str = "ended";

/// A set of numbers that are often close to each other.
#[derive(Default)]
struct Numbers(BTreeMap<Ino, [u64; 8]>);

impl Numbers {
    fn place(ino: Ino) -> (Ino, usize, u64) {
        (ino / 512, ino as usize / 64 % 8, 1 << (ino % 64))
    }

    fn has(&self, ino: Ino) -> bool {
        let (group, word, bit) = Self::place(ino);
        self.0
            .get(&group)
            .is_some_and(|words| words[word] & bit != 0)
    }

    fn add(&mut self, ino: Ino) {
        let (group, word, bit) = Self::place(ino);
        self.0.entry(group).or_default()[word] |= bit;
    }

    fn remove(&mut self, ino: Ino) {
        let (group, word, bit) = Self::place(ino);
        if let Some(words) = self.0.get_mut(&group) {
            words[word] &= !bit;
        }
    }
}

pub(super) struct Point {
    number: u32,
    top: NodeRef,
    store: NodeRef,
    parts: Parts<NodeRef>,
    /// What was made since, with all numbers that such files have had.
    made: SpinLock<Numbers>,
    /// The files whose old version is in the store, or was too large.
    kept: Numbers,
    /// The files in the store by their own number, and whose old version they are.
    held: BTreeMap<Ino, Ino>,
    /// The files whose old owner, mode, and times are in the store.
    detailed: Numbers,
    /// The directories whose old names are in the store.
    listed: Numbers,
    /// Which directories are below `top`.
    known: SpinLock<BTreeMap<Ino, bool>>,
    /// The names of unfinished files.
    next: u64,
}

#[derive(Clone, Copy)]
struct Parts<T> {
    files: T,
    details: T,
    dirs: T,
    gone: T,
    large: T,
    new: T,
}

/// Something that has to be kept before it can change.
#[derive(Clone, Copy)]
pub(super) struct Old {
    point: u32,
    node: NodeRef,
    what: What,
}

#[derive(Clone, Copy)]
enum What {
    Names,
    /// The contents of the file that had this number.
    Contents(Ino),
}

/// What gets the contents of something new in the store.
enum Unfinished {
    Names(Arc<OpenCell>, String),
    Contents([Arc<OpenCell>; 2]),
    Nothing,
}

/// A program has this open, and the restore point ends with it.
pub struct RestorePoint(u32);

impl Drop for RestorePoint {
    fn drop(&mut self) {
        // Without the mark, programs see from the last change when it was.
        let _ = saving::with_space(|vfs| vfs.end_point(self.0));
    }
}

impl RestorePoint {
    pub fn new(top: &File, store: &File, user: Credentials) -> FsResult<Self> {
        saving::with_space(|vfs| vfs.add_point(top, store, user)).map(Self)
    }
}

impl Vfs {
    fn add_point(&mut self, top: &File, store: &File, user: Credentials) -> FsResult<u32> {
        let (top, store) = (self.open_node(top)?, self.open_node(store)?);
        // Rules could hide some of the names from this program.
        if user.sandbox.is_some() {
            return Err(VfsError::NotOwner);
        }
        for node in [top, store] {
            let info = self.info(node)?;
            if !info.is_dir() {
                return Err(VfsError::NotDirectory);
            }
            // The store has files of everybody who changes something.
            if info.metadata.owner != user.euid && !user.is_superuser() {
                return Err(VfsError::NotOwner);
            }
        }
        if self.info(store)?.metadata.mode.0 & 0o077 != 0 {
            return Err(VfsError::NotOwner);
        }
        if top.mount != store.mount {
            return Err(VfsError::CrossDevice);
        }
        let can_keep = match self.volume(top)? {
            Volume::Ext2(fs) => fs.has_journal(),
            Volume::Memory(_) => true,
            _ => false,
        };
        if self.is_layer(top) || !can_keep {
            return Err(VfsError::Unsupported);
        }
        if self.is_in(top, store)? {
            return Err(VfsError::Invalid);
        }
        if self.points.len() >= MOST_POINTS {
            return Err(VfsError::TooManyOpenFiles);
        }
        if !self.volume(store)?.list(store.ino)?.is_empty() {
            return Err(VfsError::NotEmpty);
        }
        let dir = |name| self.add_to_store(store, name, NewContent::Directory);
        let parts = Parts {
            files: dir(FILES)?,
            details: dir(DETAILS)?,
            dirs: dir(DIRS)?,
            gone: dir(GONE)?,
            large: dir(LARGE)?,
            new: dir(NEW)?,
        };
        self.retain(top)?;
        self.retain(store)?;
        self.last_point += 1;
        // The new store is outside of all others.
        self.forget_places();
        self.points.push(Point {
            number: self.last_point,
            top,
            store,
            parts,
            made: SpinLock::new(Numbers::default()),
            kept: Numbers::default(),
            held: BTreeMap::new(),
            detailed: Numbers::default(),
            listed: Numbers::default(),
            known: SpinLock::new(BTreeMap::new()),
            next: 0,
        });
        Ok(self.last_point)
    }

    fn end_point(&mut self, number: u32) -> FsResult<()> {
        let is_it = |point: &Point| point.number == number;
        let Some(index) = self.points.iter().position(is_it) else {
            return Ok(());
        };
        let store = self.points[index].store;
        let ended = self.add_to_store(store, ENDED, NewContent::File);
        let point = self.points.swap_remove(index);
        ended
            .map(drop)
            .and(self.release(point.top))
            .and(self.release(point.store))
    }

    fn point(&mut self, number: u32) -> FsResult<&mut Point> {
        let mut points = self.points.iter_mut();
        points
            .find(|point| point.number == number)
            .ok_or(VfsError::NotFound)
    }

    /// Adds something to a store, which belongs to nothing that is kept.
    fn add_to_store(&self, dir: NodeRef, name: &str, content: NewContent) -> FsResult<NodeRef> {
        let owner = self.info(dir)?.metadata;
        let mode = match content {
            NewContent::Directory => 0o700,
            _ => 0o600,
        };
        let node = NewNode {
            content,
            owner: owner.owner,
            group: owner.group,
            mode,
        };
        let ino = self.volume_to_change(dir)?.create(dir.ino, name, &node)?;
        Ok(NodeRef { ino, ..dir })
    }

    fn is_in(&self, mut node: NodeRef, top: NodeRef) -> FsResult<bool> {
        loop {
            if node == top {
                return Ok(true);
            }
            match self.lookup(node, "..")? {
                Some(above) if above != node => node = above,
                _ => return Ok(false),
            }
        }
    }

    /// Whether a directory is one of those that a restore point is for. The stores are not, and also
    /// not the changes in layers.
    fn covers(&self, point: &Point, dir: NodeRef) -> FsResult<bool> {
        if dir.mount != point.top.mount {
            return Ok(false);
        }
        let mut here = dir;
        let mut way = Vec::new();
        let is_covered = loop {
            if here == point.top {
                break true;
            }
            if let Some(known) = point.known.lock().get(&here.ino) {
                break *known;
            }
            if self.points.iter().any(|point| point.store == here) || self.has_changes(here) {
                break false;
            }
            way.push(here.ino);
            match self.lookup(here, "..")? {
                Some(above) if above != here => here = above,
                _ => break false,
            }
        };
        if !way.is_empty() {
            let mut known = point.known.lock();
            if known.len() < MOST_KNOWN {
                known.extend(way.into_iter().map(|ino| (ino, is_covered)));
            }
        }
        Ok(is_covered)
    }

    /// Has to be called when directories have moved, or when there is a new one that is not covered.
    pub(super) fn forget_places(&self) {
        for point in &self.points {
            let known = core::mem::take(&mut *point.known.lock());
            drop(known);
        }
    }

    // What is needed before a change. All of it is for real directories, not for those of layers.

    fn point_without_names(&self, dir: NodeRef) -> FsResult<Option<u32>> {
        for point in &self.points {
            let is_known = || point.listed.has(dir.ino) || point.made.lock().has(dir.ino);
            if dir.mount == point.top.mount && !is_known() && self.covers(point, dir)? {
                return Ok(Some(point.number));
            }
        }
        Ok(None)
    }

    /// Has to come before each change of the names in a directory, or of its owner, mode, or times.
    /// If the old ones have to be kept first, it asks for that and fails, as `own` does.
    pub(super) fn keep_names(&mut self, dir: NodeRef) -> FsResult<()> {
        if self.points.is_empty() {
            return Ok(());
        }
        match self.point_without_names(dir)? {
            Some(point) => self.want(point, dir, What::Names),
            None => Ok(()),
        }
    }

    pub(super) fn has_kept_names(&self, dir: NodeRef) -> FsResult<bool> {
        Ok(self.points.is_empty() || self.point_without_names(dir)?.is_none())
    }

    fn want(&mut self, point: u32, node: NodeRef, what: What) -> FsResult<()> {
        self.wanted = Some(Wanted::Old(Old { point, node, what }));
        Err(VfsError::IsBelow)
    }

    /// Whether a restore point needs a file that was found in this directory.
    fn needs_file(&self, point: &Point, dir: NodeRef, file: NodeRef) -> FsResult<bool> {
        let ino = file.ino;
        let is_known =
            || point.held.contains_key(&ino) || point.kept.has(ino) || point.made.lock().has(ino);
        Ok(file.mount == point.top.mount && !is_known() && self.covers(point, dir)?)
    }

    /// Has to come before a file loses a name, or gets one more.
    pub(super) fn keep_file(&mut self, dir: NodeRef, file: NodeRef) -> FsResult<()> {
        for index in 0..self.points.len() {
            if self.needs_file(&self.points[index], dir, file)? {
                let files = self.points[index].parts.files;
                let volume = self.volume_to_change(files)?;
                volume.link(files.ino, &file.ino.to_string(), file.ino)?;
                let point = &mut self.points[index];
                point.kept.add(file.ino);
                point.held.insert(file.ino, file.ino);
            }
        }
        Ok(())
    }

    pub(super) fn has_kept_file(&self, dir: NodeRef, file: NodeRef) -> FsResult<bool> {
        for point in &self.points {
            if self.needs_file(point, dir, file)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whose old version would change with this file, if any.
    fn number_of(
        &self,
        point: &Point,
        name: Option<&Name>,
        file: NodeRef,
    ) -> FsResult<Option<Ino>> {
        // Whoever changes something in the store itself wants that.
        let is_stored = |name: &Name| name.dir == point.parts.files;
        if file.mount != point.top.mount || name.is_some_and(is_stored) {
            return Ok(None);
        }
        if let Some(number) = point.held.get(&file.ino) {
            return Ok(Some(*number));
        }
        let Some(name) = name else {
            return Ok(None);
        };
        let needs = self.needs_file(point, name.dir, file)?;
        Ok(needs.then_some(file.ino))
    }

    /// Has to come before somebody opens a file to write to it.
    pub(super) fn keep_contents(&mut self, name: Option<&Name>, file: NodeRef) -> FsResult<()> {
        for index in 0..self.points.len() {
            let point = &self.points[index];
            if let Some(number) = self.number_of(point, name, file)? {
                return self.want(point.number, file, What::Contents(number));
            }
        }
        Ok(())
    }

    pub(super) fn has_kept_contents(&self, name: Option<&Name>, file: NodeRef) -> FsResult<bool> {
        for point in &self.points {
            if self.number_of(point, name, file)?.is_some() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Has to come before the owner, the mode, or the times change.
    pub(super) fn keep_details(&mut self, name: Option<&Name>, node: NodeRef) -> FsResult<()> {
        if self.points.is_empty() {
            return Ok(());
        }
        let info = self.info(node)?;
        if info.is_dir() {
            return self.keep_names(node);
        }
        for index in 0..self.points.len() {
            let point = &self.points[index];
            let number = self.number_of(point, name, node)?;
            let Some(number) = number.filter(|number| !point.detailed.has(*number)) else {
                continue;
            };
            let old = NewNode {
                content: NewContent::File,
                owner: info.metadata.owner,
                group: info.metadata.group,
                mode: info.metadata.mode.0,
            };
            let details = point.parts.details;
            let volume = self.volume_to_change(details)?;
            let ino = volume.create(details.ino, &number.to_string(), &old)?;
            volume.set_mode(ino, old.mode)?;
            volume.set_times(ino, times(&info))?;
            self.points[index].detailed.add(number);
        }
        Ok(())
    }

    pub(super) fn has_kept_details(&self, name: Option<&Name>, node: NodeRef) -> FsResult<bool> {
        if self.points.is_empty() {
            return Ok(true);
        }
        if self.info(node)?.is_dir() {
            return self.has_kept_names(node);
        }
        for point in &self.points {
            let number = self.number_of(point, name, node)?;
            if number.is_some_and(|number| !point.detailed.has(number)) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Has to come after something new was made in a directory.
    pub(super) fn note_made(&self, dir: NodeRef, node: NodeRef, is_dir: bool) -> FsResult<()> {
        for point in &self.points {
            let is_covered = self.covers(point, dir)?;
            if is_covered {
                point.made.lock().add(node.ino);
            }
            if is_dir && node.mount == point.top.mount {
                // Another one can have had this number.
                point.known.lock().insert(node.ino, is_covered);
            }
        }
        Ok(())
    }

    /// Whether removing a directory needs nothing in any store.
    pub(super) fn is_new_directory(&self, dir: NodeRef) -> FsResult<bool> {
        for point in &self.points {
            let is_new = dir.mount != point.top.mount || point.made.lock().has(dir.ino);
            if !is_new && self.covers(point, dir)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Does what removes an empty directory. Afterwards its old names are those of one that is gone.
    pub(super) fn removing_directory(
        &mut self,
        dir: NodeRef,
        remove: impl FnOnce(&mut Self) -> FsResult<()>,
    ) -> FsResult<()> {
        self.keep_names(dir)?;
        remove(self)?;
        for index in 0..self.points.len() {
            let point = &mut self.points[index];
            point.known.get_mut().remove(&dir.ino);
            if dir.mount == point.top.mount && point.listed.has(dir.ino) {
                point.listed.remove(dir.ino);
                let Parts { dirs, gone, .. } = point.parts;
                let name = dir.ino.to_string();
                let volume = self.volume_to_change(dirs)?;
                volume.rename((dirs.ino, &name), (gone.ino, &name))?;
            }
        }
        Ok(())
    }

    /// Whether the same restore points are for both directories.
    pub(super) fn are_together(&self, one: NodeRef, other: NodeRef) -> FsResult<bool> {
        for point in &self.points {
            if self.covers(point, one)? != self.covers(point, other)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Has to come before something gets another name, maybe in another directory.
    pub(super) fn keep_move(
        &mut self,
        (from, node): (NodeRef, NodeRef),
        (to, replaced): (NodeRef, Option<NodeRef>),
    ) -> FsResult<()> {
        if self.points.is_empty() {
            return Ok(());
        }
        let is_dir = self.info(node)?.is_dir();
        let is_top = self.points.iter().any(|point| point.top == node);
        if is_dir && from != to && !is_top && !self.are_together(from, to)? {
            return Err(VfsError::CrossDevice);
        }
        self.keep_names(from)?;
        self.keep_names(to)?;
        if !is_dir {
            self.keep_file(from, node)?;
            // For the restore points that are only for the new place, it is a new file.
            for point in &self.points {
                if self.covers(point, to)? && !self.covers(point, from)? {
                    point.made.lock().add(node.ino);
                }
            }
        }
        match replaced {
            Some(replaced) if !self.info(replaced)?.is_dir() => self.keep_file(to, replaced),
            _ => Ok(()),
        }
    }

    /// Whether nothing is left to do before that, also not afterwards.
    pub(super) fn has_kept_move(
        &self,
        (from, node): (NodeRef, NodeRef),
        (to, replaced): (NodeRef, Option<NodeRef>),
    ) -> FsResult<bool> {
        if self.points.is_empty() {
            return Ok(true);
        }
        let is_kept = |dir, node| match self.info(node)?.is_dir() {
            true => self.is_new_directory(node),
            false => self.has_kept_file(dir, node),
        };
        Ok(self.has_kept_names(from)?
            && (from == to || self.has_kept_names(to)? && self.are_together(from, to)?)
            && (self.info(node)?.is_dir() || self.has_kept_file(from, node)?)
            && replaced.map_or(Ok(true), |replaced| is_kept(to, replaced))?)
    }

    // Keeping

    fn start_keeping(&mut self, old: &Old) -> FsResult<Option<(String, Unfinished)>> {
        let point = self.point(old.point)?;
        point.next += 1;
        let (name, parts) = (point.next.to_string(), point.parts);
        let info = self.info(old.node)?;
        let metadata = info.metadata;
        match old.what {
            What::Names => {
                let mut names = format!(
                    "{:o} {} {} {}\0",
                    metadata.mode.0, metadata.owner, metadata.group, info.mtime
                );
                for entry in self.volume(old.node)?.list(old.node.ino)? {
                    let kind = match entry.kind {
                        NodeKind::File => 'f',
                        NodeKind::Directory => 'd',
                        NodeKind::Symlink => 'l',
                        NodeKind::Fifo => 'p',
                        NodeKind::Socket => 's',
                        NodeKind::Device(_) => continue,
                    };
                    names
                        .try_reserve(entry.name.len() + 32)
                        .map_err(|_| VfsError::OutOfMemory)?;
                    write!(names, "{kind} {} {}\0", entry.ino, entry.name)
                        .map_err(|_| VfsError::Io)?;
                }
                let made = self.add_to_store(parts.new, &name, NewContent::File)?;
                let file = self.open_to_copy(made, true)?;
                Ok(Some((name, Unfinished::Names(file, names))))
            }
            What::Contents(number) if info.size > LARGEST_COPY => {
                self.give_up(old, number)?;
                Ok(None)
            }
            What::Contents(_) => {
                let node = NewNode {
                    content: NewContent::File,
                    owner: metadata.owner,
                    group: metadata.group,
                    mode: 0o600,
                };
                let volume = self.volume_to_change(parts.new)?;
                let ino = volume.create(parts.new.ino, &name, &node)?;
                if info.size == 0 {
                    return Ok(Some((name, Unfinished::Nothing)));
                }
                let made = NodeRef { ino, ..parts.new };
                let from = self.open_to_copy(old.node, false)?;
                let to = self.open_to_copy(made, true)?;
                Ok(Some((name, Unfinished::Contents([from, to]))))
            }
        }
    }

    /// Notes that the old version of a large file is lost.
    fn give_up(&mut self, old: &Old, number: Ino) -> FsResult<()> {
        let Parts { files, large, .. } = self.point(old.point)?.parts;
        let name = number.to_string();
        if self.lookup(large, &name)?.is_none() {
            self.add_to_store(large, &name, NewContent::File)?;
        }
        if self.point(old.point)?.held.remove(&old.node.ino).is_some() {
            self.volume_to_change(files)?.unlink(files.ino, &name)?;
        }
        self.point(old.point)?.kept.add(number);
        Ok(())
    }

    fn finish_keeping(&mut self, old: &Old, name: &str) -> FsResult<()> {
        let (ino, mount) = (old.node.ino, old.node.mount);
        let point = self.point(old.point)?;
        let Parts {
            new, files, dirs, ..
        } = point.parts;
        // Somebody else can have been faster.
        let is_needed = match old.what {
            What::Names => !point.listed.has(ino),
            What::Contents(number) => {
                !point.kept.has(number) || point.held.get(&ino) == Some(&number)
            }
        };
        if !is_needed {
            return self.volume_to_change(new)?.unlink(new.ino, name);
        }
        match old.what {
            What::Names => {
                let volume = self.volume_to_change(new)?;
                volume.rename((new.ino, name), (dirs.ino, &ino.to_string()))?;
                self.point(old.point)?.listed.add(ino);
            }
            What::Contents(number) => {
                let info = self.info(NodeRef { ino, mount })?;
                let made = self.lookup(new, name)?.ok_or(VfsError::NotFound)?;
                let volume = self.volume_to_change(new)?;
                volume.set_mode(made.ino, info.metadata.mode.0)?;
                volume.set_times(made.ino, times(&info))?;
                volume.rename((new.ino, name), (files.ino, &number.to_string()))?;
                let point = self.point(old.point)?;
                point.held.remove(&ino);
                point.held.insert(made.ino, number);
                point.kept.add(number);
            }
        }
        Ok(())
    }
}

impl Old {
    pub(super) fn run(&self) -> FsResult<()> {
        let Some((name, unfinished)) = saving::with_space(|vfs| vfs.start_keeping(self))? else {
            return Ok(());
        };
        let result = match unfinished {
            Unfinished::Names(file, names) => write_all(&File::new(file), names.as_bytes()),
            Unfinished::Contents(files) => copy_contents(files.map(File::new)),
            Unfinished::Nothing => Ok(()),
        };
        let result =
            result.and_then(|()| saving::with_space(|vfs| vfs.finish_keeping(self, &name)));
        if result.is_err() {
            let _ = super::with_vfs(|vfs| {
                let new = vfs.point(self.point)?.parts.new;
                vfs.volume_to_change(new)?.unlink(new.ino, &name)
            });
        }
        result
    }
}

fn write_all(file: &File, data: &[u8]) -> FsResult<()> {
    let mut done = 0;
    while done < data.len() {
        done += file.write_at(done as u64, &data[done..])?;
    }
    Ok(())
}
