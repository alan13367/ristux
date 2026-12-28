//! The files that differ between two states, and which of them were renamed.

use std::collections::{BTreeMap, HashMap, HashSet};

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
};

use crate::{
    inside::Ignored,
    names::{self, MOST_ALIKE},
    repository::Git,
    state::State,
    stop::Result,
};

/// A file on one side of a comparison.
#[derive(Debug, Clone, PartialEq)]
pub struct Side {
    pub path: BString,
    pub mode: u32,
    /// Nothing for a file of the working tree, whose content nobody has looked at yet.
    pub id: Option<ObjectId>,
}

/// A file that differs, before and after.
#[derive(Debug, Clone)]
pub struct Pair {
    pub old: Option<Side>,
    pub new: Option<Side>,
    pub is_copy: bool,
    pub is_unmerged: bool,
    /// How alike both are, up to `MOST_ALIKE`, if the file has another name now.
    pub score: u32,
}

/// The files of a state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Source {
    /// A tree, or nothing.
    Tree(Option<ObjectId>),
    Index,
    Files,
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Copies {
    #[default]
    No,
    /// Files that changed as well can be the origin.
    OfChanged,
    /// Every file can.
    OfAll,
}

/// Which renames are looked for.
#[derive(Clone, Copy, Debug)]
pub struct Renames {
    /// The lowest score that counts.
    pub least: u32,
    pub copies: Copies,
    pub limit: usize,
}

impl Default for Renames {
    fn default() -> Self {
        Self {
            least: MOST_ALIKE / 2,
            copies: Copies::No,
            limit: 1000,
        }
    }
}

const KIND: u32 = 0o170000;
const FILE: u32 = 0o100000;
pub const LINK: u32 = 0o120000;
pub const MODULE: u32 = 0o160000;

impl Side {
    pub fn is_file(&self) -> bool {
        self.mode & KIND == FILE
    }
}

impl Pair {
    pub fn new(old: Option<Side>, new: Option<Side>) -> Self {
        Self {
            old,
            new,
            is_copy: false,
            is_unmerged: false,
            score: 0,
        }
    }

    pub fn letter(&self) -> char {
        match (&self.old, &self.new) {
            _ if self.is_unmerged => 'U',
            (None, _) => 'A',
            (_, None) => 'D',
            _ if self.is_copy => 'C',
            // Files that are only compared with each other have no score.
            (Some(old), Some(new)) if old.path != new.path && self.score > 0 => 'R',
            (Some(old), Some(new)) if old.mode & KIND != new.mode & KIND => 'T',
            _ => 'M',
        }
    }

    pub fn path(&self) -> &BStr {
        let side = self.new.as_ref().or(self.old.as_ref());
        side.map_or("".into(), |side| side.path.as_bstr())
    }

    pub fn percent(&self) -> u32 {
        self.score * 100 / MOST_ALIKE
    }

    pub fn is_rename(&self) -> bool {
        matches!(self.letter(), 'R' | 'C')
    }

    pub fn swap(&mut self) {
        std::mem::swap(&mut self.old, &mut self.new);
    }
}

/// The patterns that names have to match.
pub struct Filter<'a> {
    patterns: Option<gix::Pathspec<'a>>,
}

impl<'a> Filter<'a> {
    pub fn new(git: &'a Git, patterns: &[BString]) -> Result<Self> {
        if patterns.is_empty() {
            return Ok(Self { patterns: None });
        }
        let index = git.index_now()?;
        let source = gix::worktree::stack::state::attributes::Source::IdMapping;
        let found = git.repo.pathspec(false, patterns, false, &index, source)?;
        Ok(Self {
            patterns: Some(found),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_none()
    }

    pub fn includes(&mut self, path: &BStr) -> bool {
        match &mut self.patterns {
            Some(patterns) => patterns.is_included(path, Some(false)),
            None => true,
        }
    }
}

type Entries = BTreeMap<BString, (u32, ObjectId)>;

impl Git {
    fn entries(&self, tree: Option<ObjectId>) -> Result<Entries> {
        let Some(id) = tree else {
            return Ok(Entries::new());
        };
        let tree = self.repo.find_tree(id)?;
        let entries = tree.decode()?.entries;
        let read = |entry: &gix::objs::tree::EntryRef<'_>| {
            let value = (u32::from(entry.mode.value()), entry.oid.to_owned());
            (entry.filename.to_owned(), value)
        };
        Ok(entries.iter().map(read).collect())
    }

    /// All files of a tree by their name.
    pub fn files_of(&self, tree: Option<ObjectId>) -> Result<BTreeMap<BString, (u32, ObjectId)>> {
        let mut pairs = Vec::new();
        let mut all = Filter { patterns: None };
        self.compare_trees(None, tree, &BString::default(), &mut all, &mut pairs)?;
        let read = |pair: Pair| {
            let side = pair.new?;
            Some((side.path, (side.mode, side.id?)))
        };
        Ok(pairs.into_iter().filter_map(read).collect())
    }

    fn compare_trees(
        &self,
        old: Option<ObjectId>,
        new: Option<ObjectId>,
        prefix: &BString,
        filter: &mut Filter<'_>,
        found: &mut Vec<Pair>,
    ) -> Result {
        if old == new {
            return Ok(());
        }
        const TREE: u32 = 0o40000;
        let (mut before, after) = (self.entries(old)?, self.entries(new)?);
        let mut names: Vec<(BString, _, _)> = Vec::new();
        for (name, now) in after {
            let then = before.remove(&name);
            if then != Some(now) {
                names.push((name, then, Some(now)));
            }
        }
        names.extend(
            before
                .into_iter()
                .map(|(name, then)| (name, Some(then), None)),
        );
        for (name, then, now) in names {
            let mut path = prefix.clone();
            path.extend_from_slice(&name);
            let is_tree = |side: &(u32, ObjectId)| side.0 == TREE;
            let tree_of = |side: Option<(u32, ObjectId)>| side.filter(is_tree).map(|side| side.1);
            if then.as_ref().is_some_and(is_tree) || now.as_ref().is_some_and(is_tree) {
                let mut inner = path.clone();
                inner.push(b'/');
                self.compare_trees(tree_of(then), tree_of(now), &inner, filter, found)?;
            }
            let side = |side: Option<(u32, ObjectId)>| {
                let (mode, id) = side.filter(|side| !is_tree(side))?;
                let path = path.clone();
                Some(Side {
                    path,
                    mode,
                    id: Some(id),
                })
            };
            let (then, now) = (side(then), side(now));
            if (then.is_some() || now.is_some()) && filter.includes(path.as_bstr()) {
                found.push(Pair::new(then, now));
            }
        }
        Ok(())
    }

    /// The files that differ, in the order of their names.
    pub fn compare(&self, old: Source, new: Source, filter: &mut Filter<'_>) -> Result<Vec<Pair>> {
        let mut found = Vec::new();
        match (old, new) {
            (Source::Tree(old), Source::Tree(new)) => {
                self.compare_trees(old, new, &BString::default(), filter, &mut found)?;
            }
            (Source::Index | Source::Files, Source::Tree(_)) | (Source::Files, Source::Index) => {
                found = self.compare(new, old, filter)?;
                found.iter_mut().for_each(Pair::swap);
            }
            (Source::Index, Source::Index) | (Source::Files, Source::Files) => {}
            (Source::Tree(_) | Source::Index, _) => {
                let (mut then, now) = (self.sides(old)?, self.sides(new)?);
                for (path, side) in now {
                    let before = then.remove(&path);
                    if before.as_ref() != Some(&side) && filter.includes(path.as_bstr()) {
                        // Those with a conflict have no side.
                        let is_unmerged = before == Some(None) || side.is_none();
                        let mut pair = Pair::new(before.flatten(), side);
                        pair.is_unmerged = is_unmerged;
                        if pair.old.is_none() && pair.new.is_none() {
                            pair.new = Some(Side {
                                path,
                                mode: 0,
                                id: None,
                            });
                        }
                        found.push(pair);
                    }
                }
                for (path, before) in then {
                    if before.is_some() && filter.includes(path.as_bstr()) {
                        found.push(Pair::new(before, None));
                    }
                }
            }
        }
        if self.ignores.get() == Some(Ignored::All) {
            let is_module =
                |side: &Option<Side>| side.as_ref().is_some_and(|one| one.mode == MODULE);
            found.retain(|pair| !is_module(&pair.old) && !is_module(&pair.new));
        }
        found.sort_by(|one, other| one.path().cmp(other.path()));
        Ok(found)
    }

    /// The files of a state. Those with conflicts have no content of their own.
    fn sides(&self, source: Source) -> Result<BTreeMap<BString, Option<Side>>> {
        let mut found = BTreeMap::new();
        if let Source::Tree(tree) = source {
            for (path, (mode, id)) in self.files_of(tree)? {
                let id = Some(id);
                found.insert(path.clone(), Some(Side { path, mode, id }));
            }
            return Ok(found);
        }
        let index = self.index_now()?;
        for entry in index.entries() {
            let path = entry.path(&index).to_owned();
            let is_merged = entry.stage() == gix::index::entry::Stage::Unconflicted;
            // A file that will be added later is not there yet.
            let is_there = !entry
                .flags
                .contains(gix::index::entry::Flags::INTENT_TO_ADD);
            if !is_there {
                continue;
            }
            let side = is_merged.then(|| Side {
                path: path.clone(),
                mode: entry.mode.bits(),
                id: Some(entry.id),
            });
            found.insert(path, side);
        }
        if source == Source::Files {
            let state = State::of_files(self)?;
            for change in state.unstaged {
                if change.letter == 'D' {
                    found.remove(&change.path);
                } else {
                    let path = change.path;
                    // A module can be the same as far as it counts.
                    if let ('M', Some((MODULE, id))) = (change.letter, change.before) {
                        let name = path.as_bstr();
                        let ignored = self.ignored_inside(name, Ignored::Untracked);
                        if !self.inside(name, id, ignored)?.is_any() {
                            continue;
                        }
                    }
                    let mode = self.mode_of_file(path.as_bstr()).unwrap_or(0o100644);
                    let side = Side {
                        path: path.clone(),
                        mode,
                        id: None,
                    };
                    found.insert(path, Some(side));
                }
            }
            for path in state.unmerged.into_keys() {
                let side = self.mode_of_file(path.as_bstr()).map(|mode| Side {
                    path: path.clone(),
                    mode,
                    id: None,
                });
                found.insert(path, side);
            }
        }
        Ok(found)
    }

    /// The mode that a file of the working tree would get, if it is there.
    pub fn mode_of_file(&self, path: &BStr) -> Option<u32> {
        use std::os::unix::fs::PermissionsExt;
        let found = std::fs::symlink_metadata(self.repo.workdir_path(path)?).ok()?;
        Some(if found.is_symlink() {
            LINK
        } else if found.is_dir() {
            MODULE
        } else if found.permissions().mode() & 0o100 != 0 {
            0o100755
        } else {
            0o100644
        })
    }

    /// The content of a file as Git keeps it.
    pub fn content(&self, side: &Side) -> Result<Vec<u8>> {
        if let Some(id) = side.id {
            return Ok(match side.mode {
                MODULE => format!("Subproject commit {id}\n").into_bytes(),
                _ => self.repo.find_object(id)?.detach().data,
            });
        }
        let Some(path) = self.repo.workdir_path(&side.path) else {
            return Ok(Vec::new());
        };
        match side.mode {
            LINK => Ok(gix::path::into_bstr(std::fs::read_link(path)?)?
                .into_owned()
                .into()),
            MODULE => {
                let id = gix::open(path)?.head_id()?.detach();
                let name = side.path.as_bstr();
                let ignored = self.ignored_inside(name, Ignored::Untracked);
                let is_dirty = self.inside(name, id, ignored)?.is_dirty();
                let end = if is_dirty { "-dirty" } else { "" };
                Ok(format!("Subproject commit {id}{end}\n").into_bytes())
            }
            _ => self.file_to_git(side.path.as_bstr(), std::fs::read(path)?),
        }
    }

    /// Turns the content of a file of the working tree into what Git keeps, as
    /// `.gitattributes` asks.
    pub fn file_to_git(&self, path: &BStr, content: Vec<u8>) -> Result<Vec<u8>> {
        use gix::filter::plumbing::pipeline::convert::ToGitOutcome;
        use std::io::Read;
        let name = gix::path::from_bstr(path)?.into_owned();
        let changed = self.with_filter(|pipeline, index| {
            Ok(match pipeline.convert_to_git(&content[..], &name, index)? {
                ToGitOutcome::Unchanged(_) => None,
                ToGitOutcome::Buffer(changed) => Some(changed.to_vec()),
                ToGitOutcome::Process(mut output) => {
                    let mut changed = Vec::new();
                    output.read_to_end(&mut changed)?;
                    Some(changed)
                }
            })
        })?;
        Ok(changed.unwrap_or(content))
    }

    /// Finds the files that only have another name. Those with equal content come first, then
    /// those with the same last part of the name, then the ones that are most alike.
    pub fn find_renames(
        &self,
        pairs: Vec<Pair>,
        old: Source,
        renames: &Renames,
    ) -> Result<Vec<Pair>> {
        let mut origins: Vec<Side> = Vec::new();
        for pair in &pairs {
            if let Some(side) = &pair.old
                && (pair.new.is_none() || renames.copies != Copies::No)
            {
                origins.push(side.clone());
            }
        }
        let is_new = |pair: &Pair| pair.old.is_none() && !pair.is_unmerged;
        if !pairs.iter().any(is_new) {
            return Ok(pairs);
        }
        if renames.copies == Copies::OfAll {
            let known: HashSet<BString> = origins.iter().map(|side| side.path.clone()).collect();
            let all = self.sides(old)?.into_values().flatten();
            origins.extend(all.filter(|side| !known.contains(&side.path)));
        }
        if origins.is_empty() {
            return Ok(pairs);
        }
        let base = |path: &BStr| path.rsplit_str("/").next().unwrap_or_default().to_owned();
        // Where each new file came from, and how alike they are.
        let mut from: BTreeMap<usize, (usize, u32)> = BTreeMap::new();
        let mut uses = vec![0usize; origins.len()];
        let mut contents = Contents::default();
        let new: Vec<(usize, Side)> = pairs
            .iter()
            .enumerate()
            .filter(|(_, pair)| is_new(pair))
            .filter_map(|(at, pair)| Some((at, pair.new.clone()?)))
            .collect();
        let mut by_id: HashMap<ObjectId, Vec<usize>> = HashMap::new();
        for (at, side) in origins.iter().enumerate() {
            by_id.entry(contents.id(self, side)?).or_default().push(at);
        }
        for (at, side) in &new {
            let Some(equal) = by_id.get(&contents.id(self, side)?) else {
                continue;
            };
            let mut best: Option<(usize, usize)> = None;
            for origin in equal {
                let other = &origins[*origin];
                if (other.mode & KIND) != (side.mode & KIND) {
                    continue;
                }
                if uses[*origin] > 0 && renames.copies == Copies::No {
                    continue;
                }
                let is_same_base = base(other.path.as_bstr()) == base(side.path.as_bstr());
                let score = usize::from(uses[*origin] == 0) + usize::from(is_same_base);
                if best.is_none_or(|(most, _)| score > most) {
                    best = Some((score, *origin));
                }
            }
            if let Some((_, origin)) = best {
                uses[origin] += 1;
                from.insert(*at, (origin, MOST_ALIKE));
            }
        }
        let left: Vec<&(usize, Side)> = new
            .iter()
            .filter(|(at, _)| !from.contains_key(at))
            .collect();
        if renames.copies == Copies::No && renames.least < MOST_ALIKE {
            // The only file with a name often just moved to another directory.
            let least = renames.least + (MOST_ALIKE - renames.least) / 2;
            let mut by_base: HashMap<Vec<u8>, (Vec<usize>, Vec<&(usize, Side)>)> = HashMap::new();
            for (at, side) in origins.iter().enumerate().filter(|(at, _)| uses[*at] == 0) {
                by_base
                    .entry(base(side.path.as_bstr()))
                    .or_default()
                    .0
                    .push(at);
            }
            for one in &left {
                by_base
                    .entry(base(one.1.path.as_bstr()))
                    .or_default()
                    .1
                    .push(one);
            }
            for (olds, news) in by_base.into_values() {
                if let ([origin], [(at, side)]) = (&olds[..], &news[..]) {
                    let score = contents.score(self, &origins[*origin], side, least)?;
                    if score >= least {
                        uses[*origin] += 1;
                        from.insert(*at, (*origin, score));
                    }
                }
            }
        }
        let left: Vec<_> = left
            .into_iter()
            .filter(|(at, _)| !from.contains_key(at))
            .collect();
        let may_come_from = |uses: usize| uses == 0 || renames.copies != Copies::No;
        let sources = uses.iter().filter(|uses| may_come_from(**uses)).count();
        if renames.least < MOST_ALIKE && left.len() * sources <= renames.limit * renames.limit {
            let mut candidates = Vec::new();
            for (at, side) in &left {
                for (origin, other) in origins.iter().enumerate() {
                    if !may_come_from(uses[origin]) {
                        continue;
                    }
                    let score = contents.score(self, other, side, renames.least)?;
                    if score >= renames.least {
                        let is_same_base = base(other.path.as_bstr()) == base(side.path.as_bstr());
                        candidates.push((score, is_same_base, *at, origin));
                    }
                }
            }
            candidates.sort_by(|one, other| (other.0, other.1).cmp(&(one.0, one.1)));
            for allows_copies in [false, true] {
                if allows_copies && renames.copies == Copies::No {
                    break;
                }
                for (score, _, at, origin) in &candidates {
                    if from.contains_key(at) || (!allows_copies && uses[*origin] > 0) {
                        continue;
                    }
                    uses[*origin] += 1;
                    from.insert(*at, (*origin, *score));
                }
            }
        }
        // The last use of a file that is gone is a rename, all others are copies.
        let gone: HashSet<BString> = pairs
            .iter()
            .filter(|pair| pair.new.is_none())
            .filter_map(|pair| Some(pair.old.as_ref()?.path.clone()))
            .collect();
        let used: HashSet<BString> = from
            .values()
            .map(|(origin, _)| origins[*origin].path.clone())
            .collect();
        let mut result = Vec::with_capacity(pairs.len());
        for (at, mut pair) in pairs.into_iter().enumerate() {
            if let Some((origin, score)) = from.get(&at) {
                uses[*origin] -= 1;
                let origin_is_gone = gone.contains(&origins[*origin].path);
                pair.is_copy = !origin_is_gone || uses[*origin] > 0;
                pair.old = Some(origins[*origin].clone());
                pair.score = *score;
            } else if pair.new.is_none()
                && pair
                    .old
                    .as_ref()
                    .is_some_and(|old| used.contains(&old.path))
            {
                continue;
            }
            result.push(pair);
        }
        Ok(result)
    }
}

/// Contents that were read while looking for renames.
#[derive(Default)]
struct Contents {
    pieces: HashMap<BString, (usize, HashMap<u64, usize>)>,
}

impl Contents {
    fn id(&self, git: &Git, side: &Side) -> Result<ObjectId> {
        match side.id {
            Some(id) => Ok(id),
            None => git.id_of(&git.content(side)?),
        }
    }

    fn score(&mut self, git: &Git, old: &Side, new: &Side, least: u32) -> Result<u32> {
        if !old.is_file() || !new.is_file() {
            return Ok(0);
        }
        let keys = [
            (old, BString::from([b"-", old.path.as_slice()].concat())),
            (new, BString::from([b"+", new.path.as_slice()].concat())),
        ];
        for (side, key) in &keys {
            if !self.pieces.contains_key(key) {
                let content = git.content(side)?;
                let found = (content.len(), names::pieces(&content));
                self.pieces.insert(key.clone(), found);
            }
        }
        let (before, after) = (&self.pieces[&keys[0].1], &self.pieces[&keys[1].1]);
        let (most, fewest) = (before.0.max(after.0) as u64, before.0.min(after.0) as u64);
        // Files of very different sizes cannot be alike enough.
        if fewest == 0
            || most * u64::from(MOST_ALIKE - least) < (most - fewest) * u64::from(MOST_ALIKE)
        {
            return Ok(0);
        }
        Ok(names::score(&before.1, &after.1, most))
    }
}

impl Git {
    pub fn id_of(&self, content: &[u8]) -> Result<ObjectId> {
        let kind = gix::objs::Kind::Blob;
        Ok(gix::objs::compute_hash(
            self.repo.object_hash(),
            kind,
            content,
        )?)
    }
}
