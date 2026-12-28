//! Changing the files of the working tree.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
};

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
    index::entry::Stat,
    worktree::IndexPersistedOrInMemory,
};

use crate::{
    changes::{Filter, LINK, MODULE, Side, Source},
    crowd::{ALONE, Crowd, MOST_BYTES, Pieces},
    index::{Entry, Index, directories},
    repository::Git,
    stop::{About, Result, Stop, fatal},
};

const NAME: &str = ".gitattributes";

/// What `.gitattributes` says about the files of the directory that was needed last, and the index
/// that this comes from.
#[derive(Default)]
pub struct Attributes {
    last: Cell<Option<(gix::worktree::Stack, IndexPersistedOrInMemory)>>,
    /// Whether they are those of files that are still being written.
    is_target: Cell<bool>,
}

impl Git {
    pub fn path_of(&self, path: &BStr) -> Result<PathBuf> {
        match self.repo.workdir_path(path) {
            Some(path) => Ok(path),
            None => fatal("this operation must be run in a work tree"),
        }
    }

    /// Whether something with this name is there, without following a link on the way to it.
    pub fn is_there(&self, path: &BStr) -> bool {
        self.stat_of(path).is_some()
    }

    fn stat_of(&self, path: &BStr) -> Option<fs::Metadata> {
        self.stat_behind(path, &mut BString::default())
    }

    /// The same for many files one after the other. `known` is the directory of the last one, so that nobody
    /// asks for each of its files whether it is one.
    pub fn stat_behind(&self, path: &BStr, known: &mut BString) -> Option<fs::Metadata> {
        let top = self.repo.workdir()?;
        for above in directories(path) {
            if is_part(above, known.as_bstr()) {
                continue;
            }
            let place = top.join(gix::path::from_bstr(above).ok()?);
            if !fs::symlink_metadata(place).ok()?.is_dir() {
                return None;
            }
            *known = above.to_owned();
        }
        fs::symlink_metadata(top.join(gix::path::from_bstr(path).ok()?)).ok()
    }

    /// Whether the file looks as it did when it was added, without reading it.
    pub fn looks_same(&self, path: &BStr, entry: &Entry) -> bool {
        let Some(found) = self.repo.workdir_path(path) else {
            return false;
        };
        let Ok(found) = gix::index::fs::Metadata::from_path_no_follow(&found) else {
            return false;
        };
        Stat::from_fs(&found).is_ok_and(|stat| entry.stat.matches(&stat, self.looks))
    }

    /// Whether a file would look different now if it had changed after it was added.
    pub fn is_old(&self, entry: &Entry, index: &Index) -> bool {
        match self.looks.use_nsec {
            true => entry.stat.mtime < index.time,
            false => entry.stat.mtime.secs < index.time.secs,
        }
    }

    /// The identifier that the content of a file has, if it is there.
    pub fn id_of_file(&self, path: &BStr, mode: u32) -> Result<Option<ObjectId>> {
        let Some(found) = self.mode_of_file(path).filter(|_| self.is_there(path)) else {
            return Ok(None);
        };
        if mode == MODULE || found == MODULE {
            let head = gix::open(self.path_of(path)?).ok();
            return Ok(head.and_then(|repo| repo.head_id().ok().map(gix::Id::detach)));
        }
        let side = Side {
            path: path.to_owned(),
            mode: found,
            id: None,
        };
        Ok(Some(self.id_of(&self.content(&side)?)?))
    }

    /// Whether a file is not as the index has it. One that is gone counts, too.
    pub fn is_changed(&self, path: &BStr, entry: &Entry, index: &Index) -> Result<bool> {
        if entry.is_assumed || entry.is_skipped {
            return Ok(false);
        }
        let Some(mode) = self.mode_of_file(path).filter(|_| self.is_there(path)) else {
            return Ok(true);
        };
        if entry.mode == MODULE {
            // One that is not there yet is as it should be.
            let id = self.id_of_file(path, MODULE)?;
            return Ok(mode != MODULE || id.is_some_and(|id| id != entry.id));
        }
        let is_old = self.is_old(entry, index);
        let has_mode = mode == entry.mode || !self.flag("core.fileMode", true) && mode != LINK;
        if has_mode && is_old && self.looks_same(path, entry) {
            return Ok(false);
        }
        Ok(!has_mode || self.id_of_file(path, mode)? != Some(entry.id))
    }

    /// An entry for a file as it is now, whose content is kept.
    pub fn add_file(&self, path: &BStr, known: Option<&Entry>) -> Result<Entry> {
        let place = self.path_of(path)?;
        // The state is taken first, so that a change while reading is noticed later.
        let Ok(found) = gix::index::fs::Metadata::from_path_no_follow(&place) else {
            return fatal(format!("pathspec '{path}' did not match any files"));
        };
        let mut mode = match () {
            () if found.is_symlink() => LINK,
            () if found.is_dir() => MODULE,
            () if found.is_executable() => 0o100755,
            () => 0o100644,
        };
        if mode == MODULE {
            let Ok(inner) = gix::open(self.path_of(path)?) else {
                return fatal(format!("'{path}' is not a repository"));
            };
            let Ok(head) = inner.head_id() else {
                eprintln!("error: '{path}/' does not have a commit checked out");
                return fatal(format!("adding files failed"));
            };
            return Ok(Entry::new(MODULE, head.detach()));
        }
        if !self.flag("core.fileMode", true) && mode != LINK {
            mode = known.map_or(0o100644, |entry| entry.mode);
        }
        let side = Side {
            path: path.to_owned(),
            mode,
            id: None,
        };
        let content = self
            .content(&side)
            .map_err(|_| Stop::Fatal(format!("unable to index file '{path}'")))?;
        let id = self.keep_file(content)?;
        Ok(Entry {
            stat: Stat::from_fs(&found).unwrap_or_default(),
            is_new: true,
            ..Entry::new(mode, id)
        })
    }

    /// The content of a file as the working tree has it, as `.gitattributes` asks.
    pub fn git_to_file(&self, path: &BStr, id: ObjectId) -> Result<Vec<u8>> {
        use io::Read;
        let content = self.repo.find_object(id)?.detach().data;
        self.with_filter(|pipeline, _| {
            let mut changed = pipeline.convert_to_worktree(&content, path, Default::default())?;
            let mut out = Vec::new();
            changed.read_to_end(&mut out)?;
            Ok(out)
        })
    }

    /// Does something with what changes the contents of files between the repository and the
    /// working tree. The attributes stay in memory for the next file.
    pub fn with_filter<T>(
        &self,
        act: impl FnOnce(&mut gix::filter::Pipeline<'_>, &gix::index::State) -> Result<T>,
    ) -> Result<T> {
        let (mut pipeline, index) = match self.attributes.last.take() {
            Some((attributes, index)) => {
                (gix::filter::Pipeline::new(&self.repo, attributes)?, index)
            }
            None => self.repo.filter_pipeline(None)?,
        };
        let result = act(&mut pipeline, &index);
        self.attributes
            .last
            .set(Some((pipeline.into_parts().1, index)));
        result
    }

    /// Has to be called when a file changes.
    pub fn forget_attributes(&self, place: &Path) {
        if place.ends_with(NAME) && !self.attributes.is_target.get() {
            self.attributes.last.take();
        }
    }

    /// Writes a file of a commit into the working tree.
    pub fn write_file(&self, path: &BStr, mode: u32, id: ObjectId) -> Result<Entry> {
        let place = self.make_place(path, &mut BString::default())?;
        self.write_at(path, &place, mode, id)
    }

    fn write_at(&self, path: &BStr, place: &Path, mode: u32, id: ObjectId) -> Result<Entry> {
        let mut entry = Entry::new(mode, id);
        match mode {
            MODULE => {
                fs::create_dir_all(place).about(path)?;
                return Ok(entry);
            }
            LINK => {
                let target = self.repo.find_object(id)?.detach().data;
                remove(place)?;
                symlink(gix::path::from_bstr(target.as_bstr())?, place)
                    .about(format!("unable to create symlink {path}"))?;
            }
            _ => {
                let content = self.git_to_file(path, id)?;
                self.forget_attributes(place);
                entry.stat = put(place, &content, mode)?;
                entry.is_new = true;
                return Ok(entry);
            }
        }
        let found = gix::index::fs::Metadata::from_path_no_follow(place)?;
        entry.stat = Stat::from_fs(&found).unwrap_or_default();
        Ok(entry)
    }

    /// Makes the directories for a file. Whatever else has their names goes.
    /// `known` is as for `stat_behind`.
    pub fn make_place(&self, path: &BStr, known: &mut BString) -> Result<PathBuf> {
        check_name(path)?;
        let place = self.path_of(path)?;
        self.forget_attributes(&place);
        for above in directories(path) {
            if is_part(above, known.as_bstr()) {
                continue;
            }
            *known = above.to_owned();
            let place = self.path_of(above)?;
            match fs::symlink_metadata(&place) {
                Ok(found) if found.is_dir() => {}
                Ok(_) => {
                    fs::remove_file(&place)?;
                    fs::create_dir(&place)?;
                }
                Err(_) => fs::create_dir(&place)
                    .about(format!("cannot create directory at '{}'", above))?,
            }
        }
        Ok(place)
    }

    /// Removes a file, and the directories that are empty then.
    pub fn remove_file(&self, path: &BStr) -> Result {
        if !self.is_there(path) {
            return Ok(());
        }
        let place = self.path_of(path)?;
        self.forget_attributes(&place);
        if place.is_dir() && !place.is_symlink() {
            // A repository inside of this one is only removed when it is empty.
            let _ = fs::remove_dir(&place);
        } else {
            fs::remove_file(&place).about(format!("unable to unlink '{path}'"))?;
        }
        let here = std::env::current_dir().unwrap_or_default();
        let top = self.path_of("".into())?;
        for above in place.ancestors().skip(1) {
            // The directory of the user stays.
            if above == top || above == here || fs::remove_dir(above).is_err() {
                break;
            }
        }
        Ok(())
    }

    /// Whether `.gitignore` and the like say that a file does not matter.
    pub fn is_ignored(&self, paths: &[&BStr]) -> Result<Vec<bool>> {
        let index = self.index_now()?;
        let source = gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped;
        let mut stack = self.repo.excludes(&index, None, source)?;
        let mut found = Vec::new();
        for path in paths {
            let is_dir = self.path_of(path)?.is_dir();
            let mode = is_dir.then_some(gix::index::entry::Mode::DIR);
            found.push(stack.at_entry(*path, mode)?.is_excluded());
        }
        Ok(found)
    }
}

type Piece = (BString, PathBuf, Vec<u8>, Entry);

fn write_pieces(pieces: Pieces<Piece>) -> Vec<(BString, Result<Entry>)> {
    let pieces = pieces.flatten();
    pieces
        .map(|(path, place, content, entry)| {
            let stat = put(&place, &content, entry.mode);
            (path, stat.map(|stat| entry.with(stat)))
        })
        .collect()
}

/// Whether a directory is the same as another one, or above it.
fn is_part(above: &BStr, whole: &BStr) -> bool {
    let rest = whole.strip_prefix(above.as_bytes());
    rest.is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
}

/// Writes a file in place of what has its name, and says what it looks like then.
pub fn put(place: &Path, content: &[u8], mode: u32) -> Result<Stat> {
    // A new file, so that others with the same content through a link stay as they are.
    let result = match create(place, content, mode) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            remove(place)?;
            create(place, content, mode)
        }
        result => result,
    };
    result.about(format!("unable to create file {}", place.display()))
}

fn create(place: &Path, content: &[u8], mode: u32) -> io::Result<Stat> {
    let mode = if mode == 0o100755 { 0o777 } else { 0o666 };
    let mut options = fs::OpenOptions::new();
    let mut file = options
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(place)?;
    file.write_all(content)?;
    // Asked before anybody else can have changed it without giving it another time.
    let found = gix::index::fs::Metadata::from_file(&file)?;
    Ok(Stat::from_fs(&found).unwrap_or_default())
}

fn remove(place: &Path) -> Result {
    match fs::symlink_metadata(place) {
        Ok(found) if found.is_dir() => {
            fs::remove_dir(place).about(format!("cannot remove '{}'", place.display()))
        }
        Ok(_) => fs::remove_file(place).about(format!("unable to unlink '{}'", place.display())),
        Err(_) => Ok(()),
    }
}

/// Refuses names that would lead out of the working tree, or into `.git`.
pub fn check_name(path: &BStr) -> Result {
    let is_bad = |part: &[u8]| {
        part.is_empty() || part == b"." || part == b".." || part.eq_ignore_ascii_case(b".git")
    };
    if path.split_str("/").any(is_bad) || path.contains(&0) {
        return fatal(format!("invalid path '{path}'"));
    }
    Ok(())
}

/// Why files cannot be replaced.
#[derive(Default, Debug)]
pub struct Obstacles {
    /// Files with changes that are not in any commit.
    pub changed: Vec<BString>,
    /// Files that Git does not know, and that would be replaced.
    pub untracked: Vec<BString>,
    /// Directories with files that Git does not know.
    pub directories: Vec<BString>,
}

impl Obstacles {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.untracked.is_empty() && self.directories.is_empty()
    }

    /// Says what is in the way, for a command such as `checkout` or `merge`.
    pub fn report(&self, command: &str) {
        let end = match command {
            "checkout" => "before you switch branches.",
            "merge" => "before you merge.",
            _ => "",
        };
        let show = |files: &[BString]| {
            for file in files {
                eprintln!("\t{file}");
            }
        };
        if !self.changed.is_empty() {
            eprintln!(
                "error: Your local changes to the following files would be overwritten by {command}:"
            );
            show(&self.changed);
            match end {
                "" => {}
                end => eprintln!("Please commit your changes or stash them {end}"),
            }
        }
        if !self.untracked.is_empty() {
            eprintln!(
                "error: The following untracked working tree files would be overwritten by \
                 {command}:"
            );
            show(&self.untracked);
            match end {
                "" => {}
                end => eprintln!("Please move or remove them {end}"),
            }
        }
        if !self.directories.is_empty() {
            eprintln!(
                "error: Updating the following directories would lose untracked files in them:"
            );
            show(&self.directories);
            eprintln!();
        }
        eprintln!("Aborting");
    }
}

/// A file that is to become another one, or none.
type Step = (BString, Option<(u32, ObjectId)>);

impl Git {
    /// Whether a file may be written, or what is in its way.
    pub fn check_place(&self, path: &BStr, index: &Index, obstacles: &mut Obstacles) -> Result {
        // Something can have the name of a directory that is needed.
        for above in directories(path) {
            let is_file = fs::symlink_metadata(self.path_of(above)?).is_ok_and(|it| !it.is_dir());
            if is_file && !index.has(above) && !self.is_ignored(&[above])?[0] {
                obstacles.untracked.push(above.to_owned());
                return Ok(());
            }
            if is_file {
                return Ok(());
            }
        }
        let Ok(found) = fs::symlink_metadata(self.path_of(path)?) else {
            return Ok(());
        };
        if found.is_dir() {
            let known: BTreeSet<BString> = index.below(path).into_iter().collect();
            let mut inside = Vec::new();
            self.files_in(path, &mut inside)?;
            if inside.iter().any(|file| !known.contains(file)) {
                obstacles.directories.push(path.to_owned());
            }
        } else if !index.has(path) && !self.is_ignored(&[path])?[0] {
            obstacles.untracked.push(path.to_owned());
        }
        Ok(())
    }

    /// All files below a directory.
    pub fn files_in(&self, path: &BStr, found: &mut Vec<BString>) -> Result {
        for entry in fs::read_dir(self.path_of(path)?)? {
            let entry = entry?;
            let mut inner = path.to_owned();
            if !inner.is_empty() {
                inner.push(b'/');
            }
            inner.extend_from_slice(&gix::path::os_string_into_bstring(entry.file_name())?);
            match entry.file_type()?.is_dir() {
                true => self.files_in(inner.as_bstr(), found)?,
                false => found.push(inner),
            }
        }
        Ok(())
    }

    /// Goes from one tree to another, and keeps all changes that were made since. Nothing
    /// happens when that is not possible.
    pub fn go_to_tree(
        &self,
        index: &mut Index,
        old: Option<ObjectId>,
        new: Option<ObjectId>,
    ) -> Result<Obstacles> {
        let mut all = Filter::new(self, &[])?;
        let mut obstacles = Obstacles::default();
        let mut steps: Vec<Step> = Vec::new();
        for pair in self.compare(Source::Tree(old), Source::Tree(new), &mut all)? {
            let path = pair.path().to_owned();
            let value =
                |side: &Option<Side>| side.as_ref().and_then(|side| Some((side.mode, side.id?)));
            let (before, after) = (value(&pair.old), value(&pair.new));
            let entry = index.get(path.as_bstr());
            let now = entry.map(|entry| (entry.mode, entry.id));
            if now == after && !(now.is_none() && index.has(path.as_bstr())) {
                continue;
            }
            if now != before || entry.is_none() && index.has(path.as_bstr()) {
                obstacles.changed.push(path);
                continue;
            }
            match entry {
                Some(entry) => {
                    let is_there = self.is_there(path.as_bstr());
                    if is_there && self.is_changed(path.as_bstr(), entry, index)? {
                        obstacles.changed.push(path);
                        continue;
                    }
                }
                None => self.check_place(path.as_bstr(), index, &mut obstacles)?,
            }
            steps.push((path, after));
        }
        if obstacles.is_empty() {
            self.take_steps(index, &steps)?;
        } else {
            obstacles.changed.sort();
            obstacles.untracked.dedup();
        }
        Ok(obstacles)
    }

    /// Files that go are first, to make room for others.
    pub fn take_steps(&self, index: &mut Index, steps: &[Step]) -> Result {
        for (path, side) in steps {
            if side.is_none() {
                index.files.remove(path);
                self.remove_file(path.as_bstr())?;
            }
        }
        self.use_attributes_after(index, steps)?;
        let result = self.write_files(index, steps);
        self.attributes.is_target.set(false);
        self.attributes.last.take();
        result
    }

    /// Reads the contents, while other threads write what they have got.
    fn write_files(&self, index: &mut Index, steps: &[Step]) -> Result {
        let mut known = BString::default();
        let mut crowd = None;
        let new = steps
            .iter()
            .filter_map(|(path, side)| Some((path, (*side)?)));
        let result = new.enumerate().try_for_each(|(count, (path, (mode, id)))| {
            let place = self.make_place(path.as_bstr(), &mut known)?;
            if count < ALONE || mode == LINK || mode == MODULE {
                let entry = self.write_at(path.as_bstr(), &place, mode, id)?;
                index.set(path.as_bstr(), entry);
                return Ok(());
            }
            let content = self.git_to_file(path.as_bstr(), id)?;
            let entry = Entry::new(mode, id);
            if content.len() > MOST_BYTES {
                let stat = put(&place, &content, mode)?;
                index.set(path.as_bstr(), entry.with(stat));
                return Ok(());
            }
            let crowd = match &mut crowd {
                Some(crowd) => crowd,
                none => none.insert(Crowd::new(|| write_pieces)?),
            };
            let len = content.len();
            crowd.add((path.clone(), place, content, entry), len);
            Ok(())
        });
        let written = crowd.map(Crowd::finish).unwrap_or_default();
        for (path, entry) in written.into_iter().flatten() {
            index.set(path.as_bstr(), entry?);
        }
        result
    }

    /// Files get the form that the attributes ask for that come with them, also when those are
    /// written later.
    fn use_attributes_after(&self, index: &Index, steps: &[Step]) -> Result {
        let is_one = |path: &BString| path.rsplit_str("/").next() == Some(NAME.as_bytes());
        let old = index.files.iter().filter(|(path, _)| is_one(path));
        let mut all: BTreeMap<&BString, (u32, ObjectId)> = old
            .map(|(path, entries)| (path, (entries[0].mode, entries[0].id)))
            .collect();
        let new = steps.iter().filter(|(path, _)| is_one(path));
        all.extend(new.filter_map(|(path, side)| Some((path, (*side)?))));
        let mut state = gix::index::State::new(self.repo.object_hash());
        for (path, (mode, id)) in all {
            let mode = gix::index::entry::Mode::from_bits_retain(mode);
            let flags = gix::index::entry::Flags::empty();
            state.dangerously_push_entry(Stat::default(), id, flags, mode, path.as_bstr());
        }
        let source = gix::worktree::stack::state::attributes::Source::IdMappingThenWorktree;
        let attributes = self.repo.attributes_only(&state, source)?.detach();
        let file = gix::index::File::from_state(state, self.repo.index_path());
        let known = (attributes, IndexPersistedOrInMemory::InMemory(file));
        self.attributes.last.set(Some(known));
        self.attributes.is_target.set(true);
        Ok(())
    }

    /// Makes the index and all known files like a tree. Changes are lost.
    pub fn reset_to_tree(&self, index: &mut Index, tree: Option<ObjectId>) -> Result {
        let wanted = self.files_of(tree)?;
        let mut steps: Vec<Step> = Vec::new();
        for path in index.files.keys() {
            if !wanted.contains_key(path) {
                steps.push((path.clone(), None));
            }
        }
        for (path, side) in wanted {
            if let Some(entry) = index.get(path.as_bstr())
                && (entry.mode, entry.id) == side
                && !self.is_changed(path.as_bstr(), entry, index)?
            {
                continue;
            }
            steps.push((path, Some(side)));
        }
        // Whatever is in the way of a file goes, as with `git reset --hard`.
        for (path, side) in &steps {
            let place = self.path_of(path.as_bstr())?;
            if side.is_some() && place.is_dir() && !place.is_symlink() {
                fs::remove_dir_all(&place)?;
            }
        }
        self.take_steps(index, &steps)
    }

    /// Makes only the index like a tree, and keeps what is known about files that stay.
    pub fn index_to_tree(&self, index: &mut Index, tree: Option<ObjectId>) -> Result {
        let mut wanted = Index::of_tree(self, tree)?;
        for (path, entries) in &mut wanted.files {
            if let Some(known) = index.get(path.as_bstr())
                && (known.mode, known.id) == (entries[0].mode, entries[0].id)
            {
                entries[0] = known.clone();
            }
        }
        index.files = wanted.files;
        Ok(())
    }

    /// Reads all files again that look changed, so that later commands know them.
    pub fn refresh(&self, index: &mut Index) -> Result<Vec<(BString, char)>> {
        let mut changed = Vec::new();
        let paths: Vec<BString> = index.files.keys().cloned().collect();
        for path in paths {
            let Some(entry) = index.get(path.as_bstr()) else {
                changed.push((path, 'U'));
                continue;
            };
            if entry.is_intent {
                changed.push((path, 'A'));
                continue;
            }
            if self.is_old(entry, index) && self.looks_same(path.as_bstr(), entry) {
                continue;
            }
            // The state is taken first, as in `add_file`.
            let place = self.path_of(path.as_bstr())?;
            let found = gix::index::fs::Metadata::from_path_no_follow(&place);
            if self.is_changed(path.as_bstr(), entry, index)? {
                let is_there = self.is_there(path.as_bstr());
                changed.push((path, if is_there { 'M' } else { 'D' }));
                continue;
            }
            if entry.mode != MODULE
                && let Ok(found) = found
                && let Some(entry) = index.files.get_mut(&path).and_then(|all| all.first_mut())
            {
                entry.stat = Stat::from_fs(&found).unwrap_or_default();
                entry.is_new = true;
            }
        }
        Ok(changed)
    }

    /// Whether a file is a program.
    pub fn is_program(&self, path: &Path) -> bool {
        fs::metadata(path).is_ok_and(|it| it.is_file() && it.permissions().mode() & 0o111 != 0)
    }
}
