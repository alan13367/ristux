//! What differs between the last commit, the index, and the files.

use std::collections::BTreeMap;

use gix::{
    bstr::{BStr, BString, ByteSlice},
    diff::index::Change as IndexChange,
    dir::{entry::Status as Found, walk::EmissionMode},
    status::{
        Item, UntrackedFiles,
        index_worktree::Item as FileItem,
        plumbing::index_as_worktree::{Change as FileChange, Conflict, EntryStatus},
        tree_index::TrackRenames,
    },
};

use crate::{
    changes::{Filter, MODULE, Renames, Side, Source},
    inside::{Ignored, Inside},
    repository::Git,
    stop::Result,
};

/// A file that changed. The letter is one of `A`, `M`, `D`, `R`, `C`, and `T`.
#[derive(Debug, Clone)]
pub struct Change {
    pub letter: char,
    pub path: BString,
    /// The name that it had.
    pub from: Option<BString>,
    /// The modes and identifiers before and after, for those between the commit and the index.
    pub before: Option<(u32, gix::ObjectId)>,
    pub after: Option<(u32, gix::ObjectId)>,
}

#[derive(Debug, Default)]
pub struct State {
    /// Between the last commit and the index.
    pub staged: Vec<Change>,
    /// Between the index and the files.
    pub unstaged: Vec<Change>,
    /// What changed inside of the modules among those.
    pub modules: BTreeMap<BString, Inside>,
    /// Files with conflicts, with what each side did, as in `UU`.
    pub unmerged: BTreeMap<BString, &'static str>,
    pub untracked: Vec<BString>,
    pub ignored: Vec<BString>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Untracked {
    No,
    /// Directories without any tracked file count as one.
    Normal,
    All,
}

impl State {
    pub fn read(
        git: &Git,
        untracked: Untracked,
        with_ignored: bool,
        paths: &[BString],
    ) -> Result<Self> {
        let renames = gix::diff::Rewrites {
            limit: 1000,
            ..Default::default()
        };
        let status = git
            .repo
            .status(gix::progress::Discard)?
            .index(git.index_now()?.into())
            .untracked_files(match untracked {
                Untracked::No => UntrackedFiles::None,
                Untracked::Normal => UntrackedFiles::Collapsed,
                Untracked::All => UntrackedFiles::Files,
            })
            .index_worktree_rewrites(None)
            .tree_index_track_renames(TrackRenames::Given(renames))
            .dirwalk_options(|options| {
                let options = options.emit_empty_directories(false);
                match with_ignored {
                    true => options.emit_ignored(Some(match untracked {
                        Untracked::All => EmissionMode::Matching,
                        _ => EmissionMode::CollapseDirectory,
                    })),
                    false => options,
                }
            });
        let mut state = Self::default();
        for item in status.into_iter(paths.to_vec())? {
            match item? {
                Item::TreeIndex(change) => state.add_staged(change),
                Item::IndexWorktree(item) => state.add_unstaged(item),
            }
        }
        // A conflict is reported as such, and not also as a change.
        let is_merged = |change: &Change| !state.unmerged.contains_key(&change.path);
        state.staged.retain(is_merged);
        state.staged.sort_by(|one, other| one.path.cmp(&other.path));
        state
            .unstaged
            .sort_by(|one, other| one.path.cmp(&other.path));
        state.look_inside(git)?;
        if matches!(untracked, Untracked::Normal) {
            state.join_repositories(git)?;
        }
        state.untracked.sort();
        state.ignored.sort();
        Ok(state)
    }

    /// Finds out what changed in modules, and drops those where nothing of it counts.
    fn look_inside(&mut self, git: &Git) -> Result {
        if git.ignores.get() == Some(Ignored::All) {
            let is_module = |side: Option<(u32, _)>| side.is_some_and(|(mode, _)| mode == MODULE);
            let keeps = |change: &Change| !is_module(change.before) && !is_module(change.after);
            self.staged.retain(keeps);
        }
        for change in &self.unstaged {
            if let ('M', Some((MODULE, id))) = (change.letter, change.before) {
                let path = change.path.as_bstr();
                let inside = git.inside(path, id, git.ignored_inside(path, Ignored::Nothing))?;
                self.modules.insert(change.path.clone(), inside);
            }
        }
        let is_quiet = |path: &BString| self.modules.get(path).is_some_and(|one| !one.is_any());
        self.unstaged.retain(|change| !is_quiet(&change.path));
        self.modules.retain(|_, inside| inside.is_any());
        Ok(())
    }

    /// A directory that only has other repositories counts as one, too.
    fn join_repositories(&mut self, git: &Git) -> Result {
        let is_inside = |path: &BString| {
            path.strip_suffix(b"/")
                .is_some_and(|path| path.contains(&b'/'))
        };
        if !self.untracked.iter().any(is_inside) {
            return Ok(());
        }
        let index = git.index_now()?;
        for path in &mut self.untracked {
            if !path.ends_with(b"/") {
                continue;
            }
            let ends = path.find_iter(b"/").map(|end| end + 1);
            let end = ends.into_iter().find(|end| {
                index
                    .prefixed_entries(path[..*end].as_bstr())
                    .is_none_or(|entries| entries.is_empty())
            });
            if let Some(end) = end {
                path.truncate(end);
            }
        }
        self.untracked.sort();
        self.untracked.dedup();
        Ok(())
    }

    /// Only what differs between the index and the files.
    pub fn of_files(git: &Git) -> Result<Self> {
        let status = git
            .repo
            .status(gix::progress::Discard)?
            .index(git.index_now()?.into())
            .untracked_files(UntrackedFiles::None)
            .index_worktree_rewrites(None);
        let mut state = Self::default();
        for item in status.into_index_worktree_iter(Vec::<BString>::new())? {
            state.add_unstaged(item?);
        }
        Ok(state)
    }

    /// Compares the index with another tree than that of the last commit.
    pub fn staged_from(&mut self, git: &Git, tree: Option<gix::ObjectId>) -> Result {
        let mut all = Filter::new(git, &[])?;
        let old = Source::Tree(tree);
        let pairs = git.compare(old, Source::Index, &mut all)?;
        let renames = Renames::default();
        let pairs = git.find_renames(pairs, old, &renames)?;
        let side = |side: &Side| Some((side.mode.into(), side.id?));
        self.staged = pairs
            .iter()
            .map(|pair| Change {
                letter: pair.letter(),
                path: pair.path().to_owned(),
                from: (pair.is_rename())
                    .then(|| pair.old.as_ref().map(|old| old.path.clone()))
                    .flatten(),
                before: pair.old.as_ref().and_then(side),
                after: pair.new.as_ref().and_then(side),
            })
            .collect();
        Ok(())
    }

    fn add_staged(&mut self, change: IndexChange) {
        let kind = |mode: gix::index::entry::Mode| mode.bits() & 0o170000;
        let (letter, path, from, before, after) = match change {
            IndexChange::Addition {
                location,
                entry_mode,
                id,
                ..
            } => ('A', location, None, None, Some((entry_mode, id))),
            IndexChange::Deletion {
                location,
                entry_mode,
                id,
                ..
            } => ('D', location, None, Some((entry_mode, id)), None),
            IndexChange::Modification {
                location,
                previous_entry_mode,
                previous_id,
                entry_mode,
                id,
                ..
            } => {
                let is_same_kind = kind(previous_entry_mode) == kind(entry_mode);
                let letter = if is_same_kind { 'M' } else { 'T' };
                let before = Some((previous_entry_mode, previous_id));
                (letter, location, None, before, Some((entry_mode, id)))
            }
            IndexChange::Rewrite {
                source_location,
                source_entry_mode,
                source_id,
                location,
                entry_mode,
                id,
                copy,
                ..
            } => (
                if copy { 'C' } else { 'R' },
                location,
                Some(source_location.into_owned()),
                Some((source_entry_mode, source_id)),
                Some((entry_mode, id)),
            ),
        };
        let detach = |(mode, id): (gix::index::entry::Mode, std::borrow::Cow<'_, gix::oid>)| {
            (mode.bits(), id.into_owned())
        };
        self.staged.push(Change {
            letter,
            path: path.into_owned(),
            from,
            before: before.map(detach),
            after: after.map(detach),
        });
    }

    fn add_unstaged(&mut self, item: FileItem) {
        match item {
            FileItem::Modification {
                rela_path,
                status,
                entry,
                ..
            } => {
                let letter = match status {
                    EntryStatus::Conflict { summary, .. } => {
                        self.unmerged.insert(rela_path, letters_of(summary));
                        return;
                    }
                    EntryStatus::NeedsUpdate(_) => return,
                    EntryStatus::IntentToAdd => 'A',
                    EntryStatus::Change(FileChange::Removed) => 'D',
                    EntryStatus::Change(FileChange::Type { .. }) => 'T',
                    EntryStatus::Change(_) => 'M',
                };
                self.unstaged.push(Change {
                    letter,
                    path: rela_path,
                    from: None,
                    before: Some((entry.mode.bits(), entry.id)),
                    after: None,
                });
            }
            FileItem::DirectoryContents { entry, .. } => {
                let mut path = entry.rela_path;
                if entry.disk_kind.is_some_and(|kind| kind.is_dir()) {
                    path.push(b'/');
                }
                match entry.status {
                    Found::Untracked => self.untracked.push(path),
                    Found::Ignored(_) => self.ignored.push(path),
                    Found::Pruned | Found::Tracked => {}
                }
            }
            FileItem::Rewrite { .. } => {}
        }
    }

    pub fn is_clean(&self) -> bool {
        self.staged.is_empty() && self.unstaged.is_empty() && self.unmerged.is_empty()
    }

    /// The letters of the short format for each file, in the order of the names.
    pub fn letters(&self) -> BTreeMap<&BStr, (char, char, Option<&BStr>)> {
        let mut all: BTreeMap<&BStr, (char, char, Option<&BStr>)> = BTreeMap::new();
        for change in &self.staged {
            let from = change.from.as_ref().map(|from| from.as_bstr());
            all.insert(change.path.as_bstr(), (change.letter, ' ', from));
        }
        for change in &self.unstaged {
            let letters = all.entry(change.path.as_bstr()).or_insert((' ', ' ', None));
            letters.1 = change.letter;
        }
        for (path, sides) in &self.unmerged {
            let mut sides = sides.chars();
            let (ours, theirs) = (sides.next().unwrap_or('U'), sides.next().unwrap_or('U'));
            all.insert(path.as_bstr(), (ours, theirs, None));
        }
        all
    }
}

fn letters_of(conflict: Conflict) -> &'static str {
    match conflict {
        Conflict::BothDeleted => "DD",
        Conflict::AddedByUs => "AU",
        Conflict::DeletedByThem => "UD",
        Conflict::AddedByThem => "UA",
        Conflict::DeletedByUs => "DU",
        Conflict::BothAdded => "AA",
        Conflict::BothModified => "UU",
    }
}
