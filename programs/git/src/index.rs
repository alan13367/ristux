//! The index, which holds the files of the next commit.

use std::collections::BTreeMap;

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
    index::entry::{Flags, Mode, Stat, stat::Time},
};

use crate::{
    repository::Git,
    stop::{Result, Stop, fatal},
};

pub const TREE: u32 = 0o40000;

/// A file of the index.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub mode: u32,
    pub id: ObjectId,
    /// What the file in the working tree looked like when it had this content.
    pub stat: Stat,
    /// 0, or for files with conflicts 1 for the common version, 2 for ours, and 3 for theirs.
    pub stage: u8,
    /// This command has read the file.
    pub is_new: bool,
    /// Only the name is there yet, after `git add -N`.
    pub is_intent: bool,
    /// Changes of the file do not count, after `git update-index --assume-unchanged`.
    pub is_assumed: bool,
    pub is_skipped: bool,
}

impl Entry {
    pub fn new(mode: u32, id: ObjectId) -> Self {
        Self {
            mode,
            id,
            stat: Stat::default(),
            stage: 0,
            is_new: false,
            is_intent: false,
            is_assumed: false,
            is_skipped: false,
        }
    }

    pub fn at(self, stage: u8) -> Self {
        Self { stage, ..self }
    }

    /// With the state of a file that this command has written or read.
    pub fn with(self, stat: Stat) -> Self {
        Self {
            stat,
            is_new: true,
            ..self
        }
    }
}

#[derive(Clone)]
pub struct Index {
    pub files: BTreeMap<BString, Vec<Entry>>,
    path: std::path::PathBuf,
    /// When it was written. Files that are as new may have changed since.
    pub time: Time,
}

impl Index {
    pub fn read(git: &Git) -> Result<Self> {
        let path = git.repo.index_path();
        let mut index = Self {
            files: BTreeMap::new(),
            path,
            time: Time::default(),
        };
        if !index.path.exists() {
            return Ok(index);
        }
        let file = git.repo.open_index()?;
        for entry in file.entries() {
            let found = Entry {
                mode: entry.mode.bits(),
                id: entry.id,
                stat: entry.stat,
                stage: entry.stage_raw() as u8,
                is_new: false,
                is_intent: entry.flags.contains(Flags::INTENT_TO_ADD),
                is_assumed: entry.flags.contains(Flags::ASSUME_VALID),
                is_skipped: entry.flags.contains(Flags::SKIP_WORKTREE),
            };
            let path = entry.path(&file).to_owned();
            index.files.entry(path).or_default().push(found);
        }
        let time = std::fs::metadata(&index.path)?.modified()?;
        let since = time.duration_since(std::time::UNIX_EPOCH);
        index.time = since.map_or(Time::default(), |since| Time {
            secs: since.as_secs() as u32,
            nsecs: since.subsec_nanos(),
        });
        Ok(index)
    }

    /// Reads another file in place of the usual one, and writes to it.
    pub fn at(git: &Git, path: std::path::PathBuf) -> Result<Self> {
        let index = Self::read(git)?;
        Ok(Self { path, ..index })
    }

    /// The files of a tree, without knowing anything about the working tree.
    pub fn of_tree(git: &Git, tree: Option<ObjectId>) -> Result<Self> {
        let mut index = Self {
            files: BTreeMap::new(),
            path: git.repo.index_path(),
            time: Time::default(),
        };
        for (path, (mode, id)) in git.files_of(tree)? {
            index.files.insert(path, vec![Entry::new(mode, id)]);
        }
        Ok(index)
    }

    /// The entry of a file without conflicts.
    pub fn get(&self, path: &BStr) -> Option<&Entry> {
        let entry = self.files.get(path)?.first()?;
        (entry.stage == 0).then_some(entry)
    }

    pub fn has(&self, path: &BStr) -> bool {
        self.files.contains_key(path)
    }

    /// Puts a file in. Files that were in its place, such as `a` for `a/b`, go.
    pub fn set(&mut self, path: &BStr, entry: Entry) {
        self.make_room(path);
        self.files.insert(path.to_owned(), vec![entry]);
    }

    fn make_room(&mut self, path: &BStr) {
        for inside in self.below(path) {
            self.files.remove(&inside);
        }
        for above in directories(path) {
            self.files.remove(above);
        }
    }

    /// The files in a directory.
    pub fn below(&self, path: &BStr) -> Vec<BString> {
        let mut start = path.to_owned();
        if !start.is_empty() {
            start.push(b'/');
        }
        let from = self.files.range::<BString, _>(&start..);
        let inside = from.take_while(|(name, _)| name.starts_with(&start));
        inside.map(|(name, _)| name.clone()).collect()
    }

    pub fn unmerged(&self) -> impl Iterator<Item = &BString> {
        let has_conflict = |entries: &&Vec<Entry>| entries.iter().any(|entry| entry.stage > 0);
        let files = self.files.iter();
        files
            .filter(move |(_, entries)| has_conflict(entries))
            .map(|(path, _)| path)
    }

    /// Writes the index, unless another command is doing the same.
    pub fn write(&self, git: &Git) -> Result {
        let mut state = gix::index::State::new(git.repo.object_hash());
        for (path, entries) in &self.files {
            for entry in entries {
                let mut flags = Flags::from_bits_retain(u32::from(entry.stage) << 12);
                flags.set(Flags::INTENT_TO_ADD, entry.is_intent);
                flags.set(Flags::ASSUME_VALID, entry.is_assumed);
                flags.set(Flags::SKIP_WORKTREE, entry.is_skipped);
                if entry.is_intent || entry.is_skipped {
                    flags.insert(Flags::EXTENDED);
                }
                let mode = Mode::from_bits_retain(entry.mode);
                let mut stat = entry.stat;
                // A file that was changed right after it was added could look unchanged later.
                // Nobody can do that to one that was added just now, if times are exact.
                if !git.is_old(entry, self)
                    && self.time != Time::default()
                    && !(entry.is_new && git.looks.use_nsec)
                    && entry.stage == 0
                    && git.looks_same(path.as_bstr(), entry)
                    && git.id_of_file(path.as_bstr(), entry.mode)? != Some(entry.id)
                {
                    stat.size = 0;
                }
                state.dangerously_push_entry(stat, entry.id, flags, mode, path.as_bstr());
            }
        }
        let lock = {
            let mut name = self.path.clone().into_os_string();
            name.push(".lock");
            std::path::PathBuf::from(name)
        };
        if lock.exists() {
            return fatal(format!(
                "Unable to create '{}': File exists.\n\n\
                 Another git process seems to be running in this repository, e.g.\n\
                 an editor opened by 'git commit'. Please make sure all processes\n\
                 are terminated then try again. If it still fails, a git process\n\
                 may have crashed in this repository earlier:\n\
                 remove the file manually to continue.",
                lock.display()
            ));
        }
        let mut file = gix::index::File::from_state(state, self.path.clone());
        file.write(gix::index::write::Options::default(), Default::default())?;
        Ok(())
    }

    /// Writes the trees that hold these files, and gives the topmost one.
    pub fn write_tree(&self, git: &Git) -> Result<ObjectId> {
        if let Some(path) = self.unmerged().next() {
            eprintln!("{path}: unmerged ({})", self.files[path][0].id);
            return fatal("git-write-tree: error building trees");
        }
        let there = |(path, entries): (&BString, &Vec<Entry>)| {
            let entry = entries.first().filter(|entry| !entry.is_intent)?;
            Some((path.clone(), entry.mode, entry.id))
        };
        let files: Vec<_> = self.files.iter().filter_map(there).collect();
        write_level(git, &files, 0)
    }
}

/// The directories in which something is, the outermost first.
pub fn directories(path: &BStr) -> impl Iterator<Item = &BStr> {
    path.find_iter("/").map(|at| path[..at].as_bstr())
}

/// Writes a directory whose name takes the first `skip` bytes of all paths.
fn write_level(git: &Git, files: &[(BString, u32, ObjectId)], skip: usize) -> Result<ObjectId> {
    use gix::objs::{
        WriteTo,
        tree::{Entry, EntryKind, EntryMode},
    };
    let mut entries: Vec<Entry> = Vec::new();
    let mut at = 0;
    while at < files.len() {
        let (path, mode, id) = &files[at];
        let rest = &path[skip..];
        let (name, mode, id) = match rest.find_byte(b'/') {
            None => {
                at += 1;
                let mode = EntryMode::try_from(*mode)
                    .map_err(|mode| Stop::Fatal(format!("invalid mode {mode:o}")))?;
                (rest.into(), mode, *id)
            }
            Some(len) => {
                let start = &path[..skip + len + 1];
                let inside = files[at..]
                    .iter()
                    .take_while(|file| file.0.starts_with(start));
                let count = inside.count();
                let id = write_level(git, &files[at..at + count], start.len())?;
                at += count;
                (rest[..len].into(), EntryKind::Tree.into(), id)
            }
        };
        entries.push(Entry {
            mode,
            filename: name,
            oid: id,
        });
    }
    entries.sort();
    let mut data = Vec::new();
    gix::objs::Tree { entries }.write_to(&mut data)?;
    git.keep(gix::objs::Kind::Tree, &data)
}
