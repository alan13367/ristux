//! Which files the programs in a sandbox can see and use.
//!
//! A fence has rules for files and directories. The rule for something is that of the
//! nearest place above it, and without one it does not exist for the programs. The
//! directories on the way to a rule can be passed, but only show what leads on. In a
//! sandbox inside another one, both fences have to allow something.
//!
//! A rule holds on to its file, so that the number of that is not given to another one,
//! and also to its name, so that it still counts when somebody outside replaces the file.

use alloc::{string::String, vec::Vec};

use super::{
    At, Credentials, File, FsResult, NodeRef, Object, Place, Vfs, VfsError, must_be_directory,
    with_vfs,
};
use crate::security::sandbox::{DEEPEST, SandboxId, UNLIMITED};

pub const READ: u8 = 1;
/// Change what is there, and add and remove names in a directory.
pub const WRITE: u8 = 2;
/// Start programs.
pub const RUN: u8 = 4;
pub const ALL: u8 = READ | WRITE | RUN;
/// The programs can go through, but no more.
const PASS: u8 = 8;

const MOST_RULES: usize = 1024;

struct Rule {
    dir: NodeRef,
    /// Empty for the root.
    name: String,
    /// Nothing if there was no such file yet.
    node: Option<NodeRef>,
    rights: u8,
}

/// A file or directory that has the place of another one.
struct Swap {
    covered: NodeRef,
    by: NodeRef,
    /// Where it really is, for the fences further outside.
    dir: NodeRef,
    name: String,
}

/// What has a name in a directory, and what each of the fences has put there.
#[derive(Clone, Copy)]
pub(super) struct Child<'a> {
    pub(super) node: NodeRef,
    swaps: [Option<&'a Swap>; DEEPEST],
}

pub(super) struct Fence {
    outer: Option<SandboxId>,
    rules: Vec<Rule>,
    /// The directories above all rules.
    ways: Vec<NodeRef>,
    swaps: Vec<Swap>,
    /// Files that must not go. Each has one `retain`.
    held: Vec<NodeRef>,
}

/// The fences around a program, the outermost first. Empty without a sandbox.
#[derive(Clone, Copy)]
pub(super) struct Fences<'a> {
    list: [Option<&'a Fence>; DEEPEST],
}

/// What the programs may do with a file, for each of the fences around them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Reach {
    levels: [u8; DEEPEST],
}

impl Reach {
    /// Without a sandbox.
    pub(super) const EVERYTHING: Self = Self {
        levels: [ALL; DEEPEST],
    };

    pub(super) const NOTHING: Self = Self {
        levels: [0; DEEPEST],
    };

    /// Whether the file exists for the programs.
    pub(super) fn is_visible(self) -> bool {
        self.levels.iter().all(|level| *level != 0)
    }

    pub(super) fn allows(self, rights: u8) -> bool {
        self.levels.iter().all(|level| level & rights == rights)
    }

    /// Whether a file that moves from here to `there` gives the programs no new rights.
    pub(super) fn covers(self, there: Self) -> bool {
        self.levels
            .iter()
            .zip(there.levels)
            .all(|(own, there)| there & ALL & !own == 0)
    }
}

impl<'a> Fences<'a> {
    fn each(&self) -> impl DoubleEndedIterator<Item = &'a Fence> + use<'a> {
        self.list.into_iter().flatten()
    }

    fn is_empty(&self) -> bool {
        self.list[0].is_none()
    }

    /// Without those further inside than the one at a level.
    fn up_to(&self, level: usize) -> Self {
        let mut list = self.list;
        list[level + 1..].fill(None);
        Self { list }
    }

    /// What is in the place of a file or directory.
    fn step_in(&self, mut node: NodeRef) -> Child<'a> {
        let mut swaps = [None; DEEPEST];
        for (fence, swap) in self.each().zip(&mut swaps) {
            *swap = fence.swaps.iter().find(|swap| swap.covered == node);
            node = swap.map_or(node, |swap| swap.by);
        }
        Child { node, swaps }
    }

    /// In the place of which directory one is.
    pub(super) fn step_out(&self, node: NodeRef) -> NodeRef {
        self.each().rev().fold(node, |node, fence| {
            let swap = fence.swaps.iter().find(|swap| swap.by == node);
            swap.map_or(node, |swap| swap.covered)
        })
    }
}

impl Vfs {
    /// Nobody may do anything in a sandbox that is gone.
    pub(super) fn fences(&self, user: Credentials) -> FsResult<Fences<'_>> {
        let mut found = Vec::new();
        let mut next = user.sandbox;
        while let Some(id) = next {
            let fence = self.fences.get(&id).ok_or(VfsError::NotFound)?;
            found.push(fence);
            next = fence.outer;
        }
        let mut list = [None; DEEPEST];
        for (place, fence) in list.iter_mut().zip(found.into_iter().rev()) {
            *place = Some(fence);
        }
        Ok(Fences { list })
    }

    /// What has a name in a directory, for these programs.
    pub(super) fn child<'a>(
        &self,
        fences: &Fences<'a>,
        dir: NodeRef,
        name: &str,
    ) -> FsResult<Option<Child<'a>>> {
        let found = self.volume(dir)?.lookup(dir.ino, name)?;
        Ok(found.map(|ino| fences.step_in(self.mounted_on(NodeRef { ino, ..dir }))))
    }

    /// The directory above, for these programs.
    pub(super) fn parent_for(&self, fences: &Fences, node: NodeRef) -> FsResult<NodeRef> {
        self.parent(fences.step_out(node))
    }

    /// What the rules of a fence say about something with this name, if they say anything
    /// about exactly that.
    fn rule<'a>(
        &self,
        fence: &'a Fence,
        dir: NodeRef,
        name: &str,
        node: Option<NodeRef>,
    ) -> Option<&'a Rule> {
        // The newest counts.
        fence.rules.iter().rev().find(|rule| {
            node.is_some() && rule.node == node || rule.dir == dir && rule.name == name
        })
    }

    /// The same for a directory of which the name is not known.
    fn rule_for_directory<'a>(
        &self,
        fences: &Fences,
        fence: &'a Fence,
        dir: NodeRef,
        node: NodeRef,
    ) -> Option<&'a Rule> {
        fence.rules.iter().rev().find(|rule| {
            rule.node == Some(node)
                || rule.dir == dir
                    && !rule.name.is_empty()
                    && matches!(
                        self.child(fences, dir, &rule.name),
                        Ok(Some(child)) if child.node == node
                    )
        })
    }

    /// What the fence at a level says about a directory. It knows nothing of those further
    /// inside, so it looks at the place where the directory is without them.
    fn level_of(&self, fences: &Fences, level: usize, node: NodeRef) -> FsResult<u8> {
        let Some(fence) = fences.list[level] else {
            return Ok(ALL);
        };
        let fences = fences.up_to(level);
        let pass = if fence.ways.contains(&node) { PASS } else { 0 };
        let mut here = node;
        loop {
            let above = self.parent_for(&fences, here)?;
            if let Some(rule) = self.rule_for_directory(&fences, fence, above, here) {
                return Ok(rule.rights | pass);
            }
            if above == here {
                return Ok(pass);
            }
            here = above;
        }
    }

    /// What the programs may do with a directory.
    pub(super) fn reach(&self, fences: &Fences, node: NodeRef) -> FsResult<Reach> {
        let mut reach = Reach::EVERYTHING;
        for (level, _) in fences.each().enumerate() {
            reach.levels[level] = self.level_of(fences, level, node)?;
        }
        Ok(reach)
    }

    /// The same for something in a directory, of which this is already known.
    pub(super) fn reach_in(
        &self,
        fences: &Fences,
        (dir, above): (NodeRef, Reach),
        name: &str,
        child: Option<Child>,
    ) -> FsResult<Reach> {
        let mut reach = above;
        let node = child.map(|child| child.node);
        for (level, fence) in fences.each().enumerate() {
            let swaps = child.iter().flat_map(|child| &child.swaps[level + 1..]);
            // A fence further inside has put something here from another place.
            let (rule, inherited) = match swaps.flatten().last() {
                Some(swap) => (
                    self.rule(fence, swap.dir, &swap.name, node),
                    self.level_of(fences, level, swap.dir)?,
                ),
                None => (self.rule(fence, dir, name, node), above.levels[level]),
            };
            let rights = rule.map_or(inherited & ALL, |rule| rule.rights);
            let is_way = node.is_some_and(|node| fence.ways.contains(&node));
            reach.levels[level] = if is_way { rights | PASS } else { rights };
        }
        Ok(reach)
    }

    /// The same for an open file, by the place where it was found.
    pub(super) fn reach_of_open(&self, fences: &Fences, handle: &File) -> FsResult<Reach> {
        if fences.is_empty() {
            return Ok(Reach::EVERYTHING);
        }
        let file = self.file(handle)?;
        let Object::Node(node, kind) = file.object else {
            return Ok(Reach::EVERYTHING);
        };
        if kind == super::NodeKind::Directory {
            return self.reach(fences, node);
        }
        let name = file.name.as_ref().ok_or(VfsError::NotFound)?;
        if Some(name.dir) == self.nameless {
            return Ok(Reach::EVERYTHING);
        }
        let above = self.reach(fences, name.dir)?;
        let child = Child {
            node,
            swaps: [None; DEEPEST],
        };
        self.reach_in(fences, (name.dir, above), &name.name, Some(child))
    }

    /// Whether a rule would lose its place if this name changed.
    pub(super) fn is_fixed(&self, fences: &Fences, place: &Place) -> bool {
        fences.each().any(|fence| {
            let is_way = place.node.is_some_and(|node| {
                fence.ways.contains(&node) || fence.swaps.iter().any(|swap| swap.by == node)
            });
            is_way
                || self
                    .rule(fence, place.dir, &place.name, place.node)
                    .is_some()
        })
    }

    /// Adds the directories from here to the root to those that can be passed.
    fn add_ways(&mut self, id: SandboxId, user: Credentials, start: NodeRef) -> FsResult<()> {
        let mut ways = Vec::new();
        {
            let fences = self.fences(user)?;
            let mut here = start;
            loop {
                ways.push(here);
                let above = self.parent_for(&fences, here)?;
                if above == here {
                    break;
                }
                here = above;
            }
        }
        for way in ways {
            let fence = self.fences.get_mut(&id).ok_or(VfsError::NotFound)?;
            if !fence.ways.contains(&way) {
                fence.ways.push(way);
                self.hold(id, way)?;
            }
        }
        Ok(())
    }

    fn hold(&mut self, id: SandboxId, node: NodeRef) -> FsResult<()> {
        self.volume_mut(node)?.retain(node.ino);
        let fence = self.fences.get_mut(&id).ok_or(VfsError::NotFound)?;
        fence.held.push(node);
        Ok(())
    }

    fn allow(
        &mut self,
        id: SandboxId,
        at: At,
        follow: bool,
        rights: u8,
        user: Credentials,
    ) -> FsResult<()> {
        let place = self.walk(at, follow, user)?;
        if place.node.is_none() && (rights != 0 || must_be_directory(at.path)) {
            return Err(VfsError::NotFound);
        }
        // `/tmp/` and `/tmp/x/..` have no last name, but the rule must also be found when
        // somebody comes from above.
        let (dir, name) = match place.node {
            Some(node) if place.name.is_empty() => {
                let fences = self.fences(user)?;
                (self.parent_for(&fences, node)?, String::new())
            }
            _ => (place.dir, place.name),
        };
        let count = self.fences.get(&id).map_or(0, |fence| fence.rules.len());
        if count >= MOST_RULES {
            return Err(VfsError::NoSpace);
        }
        if rights != 0 {
            self.add_ways(id, user, dir)?;
        }
        self.hold(id, dir)?;
        if let Some(node) = place.node {
            self.hold(id, node)?;
        }
        let fence = self.fences.get_mut(&id).ok_or(VfsError::NotFound)?;
        fence.rules.push(Rule {
            dir,
            name,
            node: place.node,
            rights,
        });
        Ok(())
    }

    fn swap(&mut self, id: SandboxId, at: At, by: At, user: Credentials) -> FsResult<()> {
        let place = self.walk(at, true, user)?;
        let covered = place.node.ok_or(VfsError::NotFound)?;
        let source = self.walk(by, true, user)?;
        let by = source.node.ok_or(VfsError::NotFound)?;
        if self.info(covered)?.is_dir() != self.info(by)?.is_dir() {
            return Err(VfsError::NotDirectory);
        }
        let is_known = |swap: &Swap| {
            [swap.covered, swap.by]
                .iter()
                .any(|node| [covered, by].contains(node))
        };
        let fence = self.fences.get(&id).ok_or(VfsError::NotFound)?;
        if covered == by || covered == self.root || fence.swaps.iter().any(is_known) {
            return Err(VfsError::Invalid);
        }
        // The last names, also of paths such as `/tmp/x/..`.
        let above = |vfs: &Self, place: &Place, node| match place.name.is_empty() {
            true => vfs.parent_for(&vfs.fences(user)?, node),
            false => Ok(place.dir),
        };
        let (dir, source_dir) = (above(self, &place, covered)?, above(self, &source, by)?);
        let mut here = dir;
        loop {
            // It would have two places, or be inside itself.
            if here == by {
                return Err(VfsError::Invalid);
            }
            let next = self.parent_for(&self.fences(user)?, here)?;
            if next == here {
                break;
            }
            here = next;
        }
        let above = dir;
        self.add_ways(id, user, above)?;
        self.hold(id, covered)?;
        self.hold(id, by)?;
        self.hold(id, source_dir)?;
        let fence = self.fences.get_mut(&id).ok_or(VfsError::NotFound)?;
        fence.swaps.push(Swap {
            covered,
            by,
            dir: source_dir,
            name: source.name,
        });
        Ok(())
    }

    /// How many bytes the current program may still add to the volume of a file.
    pub(super) fn room(&self, node: NodeRef) -> u64 {
        if self.fences.is_empty() {
            return UNLIMITED;
        }
        let Some(id) = crate::process::current_sandbox() else {
            return UNLIMITED;
        };
        let (memory, disk) = id.room();
        match self.volume(node) {
            Ok(super::Volume::Memory(_)) => memory,
            _ => disk,
        }
    }

    /// How many bytes all volumes in memory and all others have in use.
    pub(super) fn used(&self) -> (i64, i64) {
        let (mut memory, mut disk) = (0, 0);
        for mount in self.mounts.iter().flatten() {
            let stats = mount.volume.stats();
            let used = stats.blocks.saturating_sub(stats.blocks_free) * stats.block_size;
            match mount.volume {
                super::Volume::Memory(_) => memory += used as i64,
                super::Volume::Ext2(_) => disk += used as i64,
                _ => {}
            }
        }
        (memory, disk)
    }
}

/// Starts the rules of a sandbox. Until some are added, its programs see nothing.
pub fn add_fence(id: SandboxId, outer: Option<SandboxId>) {
    with_vfs(|vfs| {
        vfs.fences.insert(
            id,
            Fence {
                outer,
                rules: Vec::new(),
                ways: Vec::new(),
                swaps: Vec::new(),
                held: Vec::new(),
            },
        )
    });
}

pub fn remove_fence(id: SandboxId) {
    with_vfs(|vfs| {
        let held = vfs.fences.remove(&id).map(|fence| fence.held);
        for node in held.unwrap_or_default() {
            if let Ok(volume) = vfs.volume_mut(node) {
                let _ = volume.release(node.ino);
            }
        }
    });
}

/// Sets what the programs of a sandbox may do with a file or directory, and with
/// everything below it that has no rule of its own. Without rights it does not exist for
/// them, also if it is only created later.
pub fn allow(id: SandboxId, at: At, follow: bool, rights: u8, user: Credentials) -> FsResult<()> {
    with_vfs(|vfs| vfs.allow(id, at, follow, rights, user))
}

/// Puts a file or directory in the place of another one, for the programs of a sandbox. It
/// needs a rule, too.
pub fn swap(id: SandboxId, at: At, by: At, user: Credentials) -> FsResult<()> {
    with_vfs(|vfs| vfs.swap(id, at, by, user))
}
