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

use super::layers::Faces;
use super::{
    At, Credentials, File, FsResult, NodeRef, Object, Place, Vfs, VfsError, must_be_directory,
    saving, with_vfs,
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
/// A rule is for exactly this, and not for something above it.
const NAMED: u8 = 16;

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
    named: Named,
    swaps: Vec<Swap>,
    /// Files that must not go. Each has one `retain`.
    held: Vec<NodeRef>,
}

/// Which files the rules and ways of a fence name, so that nobody has to compare all of them with each
/// file. It can also say yes for others.
#[derive(Default)]
struct Named([u64; 16]);

impl Named {
    fn place(node: NodeRef) -> (usize, u64) {
        let hash = (node.ino ^ (node.mount as u64) << 48).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        ((hash >> 60) as usize, 1 << (hash >> 54 & 63))
    }

    fn add(&mut self, node: NodeRef) {
        let (word, bit) = Self::place(node);
        self.0[word] |= bit;
    }

    fn may_have(&self, faces: &Faces) -> bool {
        faces.each().any(|node| {
            let (word, bit) = Self::place(node);
            self.0[word] & bit != 0
        })
    }
}

impl Rule {
    fn is_for(&self, faces: &Faces) -> bool {
        self.node.is_some_and(|node| faces.has(node))
    }
}

impl Fence {
    fn is_way(&self, faces: &Faces) -> bool {
        self.named.may_have(faces) && self.ways.iter().any(|way| faces.has(*way))
    }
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

    pub(super) fn is_empty(&self) -> bool {
        self.list[0].is_none()
    }

    /// Without those further inside than the one at a level.
    fn up_to(&self, level: usize) -> Self {
        let mut list = self.list;
        list[level + 1..].fill(None);
        Self { list }
    }

    /// What is in the place of a file or directory.
    fn step_in(&self, vfs: &Vfs, mut node: NodeRef) -> Child<'a> {
        let mut swaps = [None; DEEPEST];
        for (fence, swap) in self.each().zip(&mut swaps) {
            if fence.swaps.is_empty() {
                continue;
            }
            let faces = vfs.faces(node);
            *swap = fence.swaps.iter().find(|swap| faces.has(swap.covered));
            node = swap.map_or(node, |swap| swap.by);
        }
        Child { node, swaps }
    }

    /// In the place of which directory one is.
    pub(super) fn step_out(&self, vfs: &Vfs, node: NodeRef) -> NodeRef {
        let step = |node| {
            self.each().rev().fold(node, |node, fence| {
                let swap = fence.swaps.iter().find(|swap| swap.by == node);
                swap.map_or(node, |swap| swap.covered)
            })
        };
        let mut node = step(node);
        // Of a layer that belongs to a fence further inside, these know only what it covers.
        while let Ok(Some(Err(below))) = vfs.above_in_layer(node) {
            node = step(below);
        }
        node
    }

    pub(super) fn have_layers(&self, vfs: &Vfs) -> bool {
        self.layers(vfs).next().is_some()
    }

    fn layers<'b>(&self, vfs: &'b Vfs) -> impl Iterator<Item = &'a Swap> + use<'a, 'b> {
        let swaps = self.each().flat_map(|fence| &fence.swaps);
        swaps.filter(|swap| vfs.is_layer(swap.by))
    }

    /// Whether something is in a layer, and there is no other one for these programs.
    pub(super) fn is_only_layer(&self, vfs: &Vfs, node: NodeRef) -> bool {
        vfs.is_layer(node) && self.layers(vfs).all(|swap| swap.by.mount == node.mount)
    }

    /// The layer that covers exactly this directory.
    pub(super) fn layer_over(&self, vfs: &Vfs, node: NodeRef) -> Option<NodeRef> {
        let mut layers = self.layers(vfs).map(|swap| swap.by);
        layers.find(|by| matches!(vfs.above_in_layer(*by), Ok(Some(Err(below))) if below == node))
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
        let found = self.lookup(dir, name)?;
        Ok(found.map(|node| fences.step_in(self, self.mounted_on(node))))
    }

    /// The directory above, for these programs.
    pub(super) fn parent_for(&self, fences: &Fences, node: NodeRef) -> FsResult<NodeRef> {
        let above = self.parent_outside(fences, node)?;
        // From something that replaces a directory in a layer, this is the one below that.
        self.inside(fences, above)
    }

    /// The same, but maybe not in the layer where it is.
    pub(super) fn parent_outside(&self, fences: &Fences, node: NodeRef) -> FsResult<NodeRef> {
        self.parent(fences.step_out(self, node))
    }

    /// What the rules of a fence say about something with this name, if they say anything
    /// about exactly that.
    fn rule<'a>(
        &self,
        fence: &'a Fence,
        dir: &Faces,
        name: &str,
        node: Option<&Faces>,
    ) -> Option<&'a Rule> {
        let is_named = |faces| fence.named.may_have(faces);
        if !is_named(dir) && !node.is_some_and(is_named) {
            return None;
        }
        // The newest counts.
        fence.rules.iter().rev().find(|rule| {
            node.is_some_and(|node| rule.is_for(node)) || rule.name == name && dir.has(rule.dir)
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
        let (faces, dir_faces) = (self.faces(node), self.faces(dir));
        if !fence.named.may_have(&faces) && !fence.named.may_have(&dir_faces) {
            return None;
        }
        fence.rules.iter().rev().find(|rule| {
            rule.is_for(&faces)
                || !rule.name.is_empty()
                    && dir_faces.has(rule.dir)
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
        let is_way = fence.is_way(&self.faces(node));
        let pass = if is_way { PASS } else { 0 };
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
        if fences.is_empty() {
            return Ok(reach);
        }
        let node = child.map(|child| self.faces(child.node));
        let node = node.as_ref();
        let faces = self.faces(dir);
        for (level, fence) in fences.each().enumerate() {
            let swaps = child.iter().flat_map(|child| &child.swaps[level + 1..]);
            // A fence further inside has put something here from another place.
            let (rule, inherited) = match swaps.flatten().last() {
                Some(swap) => (
                    self.rule(fence, &self.faces(swap.dir), &swap.name, node),
                    self.level_of(fences, level, swap.dir)?,
                ),
                None => (self.rule(fence, &faces, name, node), above.levels[level]),
            };
            let rights = match rule {
                Some(rule) if rule.rights != 0 => rule.rights | NAMED,
                Some(_) => 0,
                None => inherited & ALL,
            };
            let is_way = node.is_some_and(|node| fence.is_way(node));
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
        let faces = place.node.map(|node| self.faces(node));
        let (faces, dir) = (faces.as_ref(), self.faces(place.dir));
        fences.each().any(|fence| {
            faces.is_some_and(|node| fence.is_way(node))
                || (fence.swaps.iter()).any(|swap| Some(swap.by) == place.node)
                || self.rule(fence, &dir, &place.name, faces).is_some()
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
                fence.named.add(way);
                self.hold(id, way)?;
            }
        }
        Ok(())
    }

    fn hold(&mut self, id: SandboxId, node: NodeRef) -> FsResult<()> {
        self.retain(node)?;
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
        fence.named.add(dir);
        place
            .node
            .into_iter()
            .for_each(|node| fence.named.add(node));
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
        self.put_swap(id, dir, covered, by, (source_dir, source.name), user)
    }

    fn put_swap(
        &mut self,
        id: SandboxId,
        above: NodeRef,
        covered: NodeRef,
        by: NodeRef,
        (source_dir, name): (NodeRef, String),
        user: Credentials,
    ) -> FsResult<()> {
        self.add_ways(id, user, above)?;
        self.hold(id, covered)?;
        self.hold(id, by)?;
        self.hold(id, source_dir)?;
        let fence = self.fences.get_mut(&id).ok_or(VfsError::NotFound)?;
        fence.swaps.push(Swap {
            covered,
            by,
            dir: source_dir,
            name,
        });
        Ok(())
    }

    fn cover(&mut self, id: SandboxId, at: At, changes: At, user: Credentials) -> FsResult<()> {
        let place = self.walk(at, true, user)?;
        let covered = place.node.ok_or(VfsError::NotFound)?;
        let source = self.walk(changes, true, user)?;
        let changes = source.node.ok_or(VfsError::NotFound)?;
        if !source.reach.allows(ALL) {
            return Err(VfsError::ReadOnly);
        }
        let fence = self.fences.get(&id).ok_or(VfsError::NotFound)?;
        let is_known = |swap: &Swap| swap.covered == covered;
        if covered == self.root
            || fence.swaps.iter().any(is_known)
            || self.fences(user)?.layer_over(self, covered).is_some()
        {
            return Err(VfsError::Invalid);
        }
        // If it replaces something else, then its layer has to do that.
        let replaces = fence.swaps.iter().position(|swap| swap.by == covered);
        // Neither may be in the other one.
        for (from, to) in [(covered, changes), (changes, covered)] {
            let mut here = from;
            loop {
                if here == to {
                    return Err(VfsError::Invalid);
                }
                let next = self.parent_for(&self.fences(user)?, here)?;
                if next == here {
                    break;
                }
                here = next;
            }
        }
        let dir = match place.name.is_empty() {
            true => self.parent_for(&self.fences(user)?, covered)?,
            false => place.dir,
        };
        let by = self.add_layer(covered, changes, user)?;
        // Without this, an error would leave the layer there for ever.
        self.retain(by)?;
        let result = match replaces {
            Some(index) => self.hold(id, by).map(|()| {
                if let Some(fence) = self.fences.get_mut(&id) {
                    fence.swaps[index].by = by;
                }
            }),
            None => self.put_swap(id, dir, covered, by, (dir, place.name), user),
        };
        result.and(self.release(by))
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
        match self.volume(self.storage(node)) {
            Ok(super::Volume::Memory(_)) => memory,
            _ => disk,
        }
    }

    /// How many bytes all volumes with FAT have in use. Others count what each program adds.
    pub(super) fn used(&self) -> i64 {
        let mounts = self.mounts.iter().flatten();
        let volumes = mounts.filter(|mount| matches!(mount.volume, super::Volume::Fat(_)));
        let used = volumes.map(|mount| {
            let stats = mount.volume.stats();
            stats.blocks.saturating_sub(stats.blocks_free) * stats.block_size
        });
        used.sum::<u64>() as i64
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
                named: Named::default(),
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
            let _ = vfs.release(node);
        }
    });
}

/// Whether programs in a sandbox may use a socket with this path that `maker` has made. If
/// that was outside, whoever answers there is not bound by the sandbox. So it takes a rule
/// for the socket itself: one for its directory is meant for files.
pub fn may_connect(at: At, maker: Option<SandboxId>, user: Credentials) -> FsResult<bool> {
    with_vfs(|vfs| {
        let reach = vfs.walk(at, true, user)?.reach;
        let mut around = Vec::new();
        let mut next = user.sandbox;
        while let Some(id) = next {
            around.push(id);
            next = vfs.fences.get(&id).ok_or(VfsError::NotFound)?.outer;
        }
        let mut levels = around.into_iter().rev().zip(reach.levels);
        Ok(levels.all(|(id, level)| {
            level & NAMED != 0 || maker.is_some_and(|maker| maker.is_within(id))
        }))
    })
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

/// Shows the programs of a sandbox a directory as it is, but keeps what they change in another
/// one, which belongs to the user. See `layers`.
pub fn cover(id: SandboxId, at: At, changes: At, user: Credentials) -> FsResult<()> {
    saving::change_names(|_| None, |vfs| vfs.cover(id, at, changes, user))
}
