//! Layers: what commands change in directories, kept apart from these until somebody decides.
//!
//! Each layer has a name and is a directory of the user, with a numbered one for each
//! directory that it covers. That has the `path` and the `changes`, which the kernel writes:
//! `files` with everything new or different, `gone` with an empty file for each name that was
//! removed. For each directory that has moved, `moved` has a link to the old path, and `hidden` a
//! directory that is like `gone` for what was in it.
//!
//! `apply` first writes down what it will do, and then does it in steps. Each of them can be
//! done again, so an interrupted one can go on, also after a power cut.

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{CString, OsStr, OsString},
    fs,
    fs::{File, Metadata, Permissions},
    io::{self, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt, chown, lchown, symlink},
    },
    path::{Path, PathBuf},
};

use ristux_programs::{
    changes::{self, Kind, failed, is_equal, look, nanos, shown},
    path,
};

use super::{Result, open_directories};

/// What `apply` does, in the directory of the layer while it is not finished.
const PLAN: &str = "applying";
/// How many of the steps are done.
const DONE: &str = "applied";

/// Changes to one directory.
pub struct Part {
    /// Of the layer and of this part, for a directory that nobody else uses.
    name: String,
    /// The directory itself.
    pub real: PathBuf,
    /// Where the kernel keeps the changes.
    pub changes: PathBuf,
    /// When it was made, in nanoseconds since 1970. What has changed outside after that is
    /// not what the commands have seen.
    since: i128,
}

pub struct Layer {
    place: PathBuf,
    pub parts: Vec<Part>,
    /// Locked while commands use it.
    _lock: File,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Change {
    pub kind: Kind,
    /// In the directory that is covered, after all changes. For what is deleted, before them.
    pub path: PathBuf,
    /// Where it is before them, unless it is added.
    pub old: PathBuf,
    pub is_dir: bool,
    /// Somebody else has changed it, too.
    pub is_conflict: bool,
}

/// The directory of all layers.
pub fn home() -> Result<PathBuf> {
    let set = |name| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let state = set("XDG_STATE_HOME").or_else(|| Some(set("HOME")?.join(".local/state")));
    Ok(state.ok_or("HOME is not set")?.join("sandbox"))
}

fn check_name(name: &str) -> Result<()> {
    let is_good = |char: char| char.is_ascii_alphanumeric() || "-_.".contains(char);
    match name.chars().all(is_good) && !name.is_empty() && !name.starts_with(['.', '-']) {
        true => Ok(()),
        false => Err(format!(
            "'{name}' is no name for a layer, which has only letters, digits, and '-_.'"
        )),
    }
}

/// The names of all layers.
pub fn names() -> Result<Vec<String>> {
    let home = home()?;
    let entries = match fs::read_dir(&home) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result.map_err(failed(&home))?,
    };
    let names = entries.flatten().map(|entry| entry.file_name());
    let mut names: Vec<_> = names.filter_map(|name| name.into_string().ok()).collect();
    names.retain(|name| check_name(name).is_ok());
    names.sort();
    Ok(names)
}

impl Layer {
    /// For commands. Several of them can use it at the same time. Covers these directories,
    /// or those from the last time if there are none.
    pub fn for_commands(name: &str, wanted: &[PathBuf]) -> Result<Self> {
        check_name(name)?;
        let place = home()?.join(name);
        if wanted.is_empty() && !place.exists() {
            return Err("a new layer needs a directory, as in --write=.".into());
        }
        let mut maker = fs::DirBuilder::new();
        maker.recursive(true).mode(0o700);
        maker.create(&place).map_err(failed(&place))?;
        let mut layer = Self::open(place, false)?;
        layer.check_whole()?;
        for real in wanted {
            if layer.parts.iter().any(|part| part.real == *real) {
                continue;
            }
            let used = |number: &u32| layer.place.join(number.to_string()).exists();
            let number = (0..).find(|number| !used(number)).unwrap_or(0);
            let place = layer.place.join(number.to_string());
            maker
                .create(place.join("changes"))
                .map_err(failed(&place))?;
            let path = place.join("path");
            fs::write(&path, real.as_os_str().as_bytes()).map_err(failed(&path))?;
            layer.parts.push(Part::open(&place)?);
        }
        Ok(layer)
    }

    /// To look at it, or to change it while no command uses it.
    pub fn existing(name: &str, is_change: bool) -> Result<Self> {
        check_name(name)?;
        let place = home()?.join(name);
        if !place.is_dir() {
            return Err(format!("there is no layer '{name}'"));
        }
        Self::open(place, is_change)
    }

    fn open(place: PathBuf, is_change: bool) -> Result<Self> {
        let path = place.join("lock");
        let mut options = File::options();
        let lock = options.write(true).create(true).truncate(false).open(&path);
        let lock = lock.map_err(failed(&path))?;
        let is_locked = match is_change {
            true => lock.try_lock(),
            false => lock.try_lock_shared(),
        };
        is_locked.map_err(|_| "the layer is in use")?;
        let mut parts = Vec::new();
        for entry in fs::read_dir(&place).map_err(failed(&place))?.flatten() {
            // One without a path was not finished.
            if entry.path().join("path").exists() {
                parts.push(Part::open(&entry.path())?);
            }
        }
        parts.sort_by(|a, b| a.real.cmp(&b.real));
        Ok(Self {
            place,
            parts,
            _lock: lock,
        })
    }

    pub fn delete(self) -> Result<()> {
        // Half of a layer must not look like one.
        let name = self.place.file_name().unwrap_or_default();
        let mut hidden = OsString::from(".");
        hidden.push(name);
        let hidden = self.place.with_file_name(hidden);
        for is_old in [true, false] {
            if !is_old {
                fs::rename(&self.place, &hidden).map_err(failed(&self.place))?;
            }
            if hidden.exists() {
                open_directories(&hidden);
                fs::remove_dir_all(&hidden).map_err(failed(&hidden))?;
            }
        }
        Ok(())
    }

    /// After an interrupted `apply`, some changes are only here, and others only in the directory.
    fn check_whole(&self) -> Result<()> {
        match self.place.join(PLAN).exists() {
            true => Err("only a part of the layer was applied; apply it again to go on".into()),
            false => Ok(()),
        }
    }

    /// Does everything for real. If it fails, it can go on later.
    fn apply(&self, plan: &[Vec<Change>]) -> Result<()> {
        let done = self.place.join(DONE);
        let first = fs::read(&done).map_or(0, |text| text.len());
        for step in STEPS.iter().skip(first) {
            for (part, changes) in self.parts.iter().zip(plan) {
                step(part, changes)?;
            }
            // Later steps can only be done again if this one is really finished.
            sync();
            let file = File::options().append(true).create(true).open(&done);
            let written = file.and_then(|mut file| file.write_all(b"x"));
            written.map_err(failed(&done))?;
            sync();
        }
        Ok(())
    }

    fn write_plan(&self, plan: &[Vec<Change>]) -> Result<()> {
        let path = self.place.join(PLAN);
        let new = self.place.join("plan");
        fs::write(&new, write_plan(plan)).map_err(failed(&new))?;
        sync();
        fs::rename(&new, &path).map_err(failed(&path))?;
        sync();
        Ok(())
    }

    /// The plan of an `apply` that was interrupted.
    fn read_plan(&self) -> Result<Option<Vec<Vec<Change>>>> {
        let path = self.place.join(PLAN);
        let text = match fs::read(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result.map_err(failed(&path))?,
        };
        let plan = read_plan(&text).filter(|plan| plan.len() == self.parts.len());
        plan.map(Some)
            .ok_or_else(|| format!("{}: not a plan", path.display()))
    }
}

/// Comes before each change to the real directory. Tests are interrupted here.
fn may_go_on() -> Result<()> {
    #[cfg(test)]
    tests::may_go_on()?;
    Ok(())
}

fn sync() {
    // SAFETY: It has no arguments.
    unsafe { libc::sync() };
}

/// Each change is its letter, two marks, and both paths, and each part ends with an empty one. All of
/// this ends with a zero, which no path has.
fn write_plan(plan: &[Vec<Change>]) -> Vec<u8> {
    let mut text = Vec::new();
    for changes in plan {
        for change in changes {
            text.push(change.kind.letter() as u8);
            text.push(if change.is_dir { b'/' } else { b'-' });
            text.push(0);
            for path in [&change.path, &change.old] {
                text.extend(path.as_os_str().as_bytes());
                text.push(0);
            }
        }
        text.push(0);
    }
    text
}

fn read_plan(text: &[u8]) -> Option<Vec<Vec<Change>>> {
    let mut plan = Vec::new();
    let mut changes = Vec::new();
    let mut fields = text.strip_suffix(&[0])?.split(|byte| *byte == 0);
    while let Some(field) = fields.next() {
        let [letter, mark] = field else {
            if !field.is_empty() {
                return None;
            }
            plan.push(std::mem::take(&mut changes));
            continue;
        };
        let kinds = [Kind::Added, Kind::Modified, Kind::Deleted, Kind::Moved];
        let mut path = || Some(PathBuf::from(OsStr::from_bytes(fields.next()?)));
        changes.push(Change {
            kind: kinds
                .into_iter()
                .find(|kind| kind.letter() as u8 == *letter)?,
            path: path()?,
            old: path()?,
            is_dir: *mark == b'/',
            is_conflict: false,
        });
    }
    changes.is_empty().then_some(plan)
}

/// What `apply` does for each part, one after the other. If one was interrupted, doing all of it
/// again gives the same, because the later ones have not begun.
const STEPS: [fn(&Part, &[Change]) -> Result<()>; 4] =
    [Part::take_out, Part::remove, Part::put_in, Part::set_modes];

impl Part {
    fn open(place: &Path) -> Result<Self> {
        let path = place.join("path");
        let real = fs::read(&path).map_err(failed(&path))?;
        let data = fs::metadata(&path).map_err(failed(&path))?;
        let mut names = place.iter().rev().map(OsStr::to_string_lossy);
        let (number, layer) = (names.next(), names.next());
        let name = [layer, number].map(Option::unwrap_or_default).join("-");
        Ok(Self {
            name,
            real: PathBuf::from(std::ffi::OsString::from_vec(real)),
            changes: place.join("changes"),
            since: nanos(data.mtime(), data.mtime_nsec()),
        })
    }

    /// The new contents of something.
    pub fn new_file(&self, change: &Change) -> PathBuf {
        self.changes.join("files").join(&change.path)
    }

    /// Everything that is different.
    pub fn changes(&self) -> Result<Vec<Change>> {
        let mut found = Vec::new();
        let moved = self.moved()?;
        let gone = self.changes.join("gone");
        let place = (Path::new(""), Some(Path::new("")));
        self.compare(place, &gone, &moved, &mut found)?;
        Ok(found)
    }

    /// The old paths of directories that have moved, by their numbers in `files`.
    fn moved(&self) -> Result<BTreeMap<u64, PathBuf>> {
        let place = self.changes.join("moved");
        let entries = match fs::read_dir(&place) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            result => result.map_err(failed(&place))?,
        };
        let mut moved = BTreeMap::new();
        for entry in entries {
            let path = entry.map_err(failed(&place))?.path();
            let name = path.file_name().and_then(OsStr::to_str);
            let number = name.and_then(|name| name.parse().ok());
            let old = fs::read_link(&path).map_err(failed(&path))?;
            let is_inside = |part| matches!(part, std::path::Component::Normal(_));
            let number = number.filter(|_| old.components().all(is_inside));
            let number = number.ok_or_else(|| format!("{}: not a number", path.display()))?;
            moved.insert(number, old);
        }
        Ok(moved)
    }

    /// Compares a directory in the layer with a real one, or with nothing.
    fn compare(
        &self,
        (dir, old_dir): (&Path, Option<&Path>),
        gone: &Path,
        moved: &BTreeMap<u64, PathBuf>,
        found: &mut Vec<Change>,
    ) -> Result<()> {
        let files = self.changes.join("files");
        let mut names = BTreeSet::new();
        // In something new, nothing can be gone.
        let marks = Some(gone.to_path_buf()).filter(|_| old_dir.is_some());
        for place in [Some(files.join(dir)), marks].into_iter().flatten() {
            let entries = match fs::read_dir(&place) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                result => result.map_err(failed(&place))?,
            };
            for entry in entries {
                names.insert(entry.map_err(failed(&place))?.file_name());
            }
        }
        for name in names {
            let path = dir.join(&name);
            let old_path = old_dir.map(|dir| dir.join(&name));
            let new = look(&files.join(&path))?;
            let is_marked = look(&gone.join(&name))?.is_some_and(|data| !data.is_dir());
            let is_gone = old_dir.is_some() && is_marked;
            let source = new.as_ref().filter(|data| data.is_dir());
            let number = source.map(|data| data.ino());
            let source = number.and_then(|number| moved.get(&number));
            let gone = match (number, source) {
                (Some(number), Some(_)) => self.changes.join(format!("hidden/{number}")),
                _ => gone.join(&name),
            };
            // It can be back where it was.
            let is_back = source.is_some() && source == old_path.as_ref();
            let source = source.filter(|_| !is_back);
            let mut old = match &old_path {
                // It is somewhere else now.
                Some(old) if !is_back && moved.values().any(|moved| moved == old) => None,
                Some(old) => look(&self.real.join(old))?,
                None => None,
            };
            let stays = |old: &Metadata| {
                let is_dir = |data: &Metadata| data.is_dir();
                !is_gone && source.is_none() && new.as_ref().is_some_and(is_dir) == old.is_dir()
            };
            let old_path = old_path.unwrap_or_default();
            let mut change = |kind, is_dir, is_conflict| {
                let (path, old) = match kind {
                    Kind::Added => (path.clone(), PathBuf::new()),
                    Kind::Modified => (path.clone(), old_path.clone()),
                    Kind::Deleted => (old_path.clone(), old_path.clone()),
                    Kind::Moved => (path.clone(), source.cloned().unwrap_or_default()),
                };
                found.push(Change {
                    kind,
                    path,
                    old,
                    is_dir,
                    is_conflict,
                });
            };
            // A file that another one replaces is only modified.
            let is_replaced = |old: &Metadata| {
                let is_file = |data: &Metadata| !data.is_dir();
                is_file(old) && new.as_ref().is_some_and(is_file)
            };
            if let Some(data) = old.take_if(|old| !stays(old) && !is_replaced(old))
                && (is_gone || new.is_some())
            {
                let is_new = self.is_newer(&self.real.join(&old_path), &data)?;
                change(Kind::Deleted, data.is_dir(), is_new);
            }
            let Some(new) = new else {
                continue;
            };
            let mut base = None;
            match (source, old) {
                (Some(source), _) => {
                    let is_there = old_is_dir(&self.real, source);
                    change(Kind::Moved, true, !is_there);
                    base = is_there.then_some(source.as_path());
                }
                (None, Some(old)) if new.is_dir() => {
                    if old.mode() != new.mode() && old.uid() == new.uid() {
                        change(Kind::Modified, true, false);
                    }
                    base = Some(old_path.as_path());
                }
                (None, Some(old)) => {
                    let real = self.real.join(&old_path);
                    if !is_equal((&real, &old), (&files.join(&path), &new))? {
                        change(Kind::Modified, false, self.is_newer(&real, &old)?);
                    }
                }
                (None, None) => change(Kind::Added, new.is_dir(), false),
            }
            if new.is_dir() {
                self.compare((&path, base), &gone, moved, found)?;
            }
        }
        Ok(())
    }

    /// Whether something, or anything in it, has changed since the layer was made.
    fn is_newer(&self, place: &Path, data: &Metadata) -> Result<bool> {
        if nanos(data.ctime(), data.ctime_nsec()) > self.since {
            return Ok(true);
        }
        if data.is_dir() {
            for entry in fs::read_dir(place).map_err(failed(place))? {
                let entry = entry.map_err(failed(place))?.path();
                if let Some(data) = look(&entry)?
                    && self.is_newer(&entry, &data)?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Where directories are between their places, for each of the moves. It has to be on the same
    /// volume.
    fn between(&self) -> PathBuf {
        self.real.join(format!(".sandbox-{}", self.name))
    }

    /// Takes all directories that move from their places, because one can be in the way of another.
    fn take_out(&self, changes: &[Change]) -> Result<()> {
        let mut moves: Vec<_> = moves(changes).collect();
        if moves.is_empty() {
            return Ok(());
        }
        let between = self.between();
        match fs::DirBuilder::new().mode(0o700).create(&between) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            result => result.map_err(failed(&between))?,
        }
        // What is inside of another one comes first.
        moves.sort_by(|(_, a), (_, b)| b.old.cmp(&a.old));
        for (number, change) in moves {
            let (old, new) = (
                self.real.join(&change.old),
                between.join(number.to_string()),
            );
            if look(&new)?.is_some() {
                continue;
            }
            may_go_on()?;
            match fs::rename(&old, &new) {
                // Somebody has removed it, and the user knows that. All that is left is what the
                // layer has.
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&new).map_err(failed(&new))?;
                }
                result => result.map_err(failed(&old))?,
            }
        }
        Ok(())
    }

    /// Where something is after `take_out`.
    fn place_of(&self, old: &Path, changes: &[Change]) -> PathBuf {
        let inside = moves(changes).filter(|(_, change)| old.starts_with(&change.old));
        match inside.max_by_key(|(_, change)| change.old.as_os_str().len()) {
            Some((number, change)) => {
                let rest = old.strip_prefix(&change.old).unwrap_or(old);
                self.between().join(number.to_string()).join(rest)
            }
            None => self.real.join(old),
        }
    }

    fn remove(&self, changes: &[Change]) -> Result<()> {
        for change in changes.iter().filter(|change| change.kind == Kind::Deleted) {
            let place = self.place_of(&change.old, changes);
            may_go_on()?;
            let result = match change.is_dir {
                true => {
                    open_directories(&place);
                    fs::remove_dir_all(&place)
                }
                false => fs::remove_file(&place),
            };
            match result {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                result => result.map_err(failed(&place))?,
            }
        }
        Ok(())
    }

    fn put_in(&self, changes: &[Change]) -> Result<()> {
        let between = self.between();
        let numbers: BTreeMap<_, _> = moves(changes)
            .map(|(number, change)| (&change.path, number))
            .collect();
        for change in changes {
            let (new, real) = (self.new_file(change), self.real.join(&change.path));
            may_go_on()?;
            let result = match (change.kind, change.is_dir) {
                (Kind::Deleted, _) | (Kind::Modified, true) => Ok(()),
                (Kind::Moved, _) => {
                    let number = numbers.get(&change.path).copied().unwrap_or_default();
                    fs::rename(between.join(number.to_string()), &real)
                }
                // It gets its mode at the end, because that can forbid to write to it.
                (Kind::Added, true) => fs::DirBuilder::new().mode(0o700).create(&real),
                (_, false) => move_file(&new, &real),
            };
            match result {
                // From the last time.
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists
                    ) && look(&real)?.is_some_and(|data| data.is_dir() == change.is_dir) => {}
                result => result.map_err(failed(&real))?,
            }
        }
        if !numbers.is_empty() {
            match fs::remove_dir(&between) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                result => result.map_err(failed(&between))?,
            }
        }
        Ok(())
    }

    fn set_modes(&self, changes: &[Change]) -> Result<()> {
        for change in changes.iter().rev() {
            if !change.is_dir || change.kind == Kind::Deleted {
                continue;
            }
            let (new, real) = (self.new_file(change), self.real.join(&change.path));
            let data = fs::metadata(&new).map_err(failed(&new))?;
            // One of somebody else keeps its mode.
            let is_kept = change.kind == Kind::Moved
                && fs::metadata(&real).map_err(failed(&real))?.uid() != data.uid();
            may_go_on()?;
            if !is_kept {
                keep_owner(&real, &data)
                    .and_then(|()| fs::set_permissions(&real, data.permissions()))
                    .map_err(failed(&real))?;
            }
        }
        Ok(())
    }
}

/// The directories that move, with a number for each.
fn moves(changes: &[Change]) -> impl Iterator<Item = (usize, &Change)> {
    let moves = changes.iter().enumerate();
    moves.filter(|(_, change)| change.kind == Kind::Moved)
}

fn old_is_dir(real: &Path, path: &Path) -> bool {
    fs::symlink_metadata(real.join(path)).is_ok_and(|data| data.is_dir())
}

/// Only root can give files away, and others need not.
fn keep_owner(place: &Path, data: &Metadata) -> io::Result<()> {
    match lchown(place, Some(data.uid()), Some(data.gid())) {
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        result => result,
    }
}

/// Puts a file in the place of another one, which is complete at any time.
fn move_file(new: &Path, real: &Path) -> io::Result<()> {
    match fs::rename(new, real) {
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {}
        result => return result,
    }
    let data = fs::symlink_metadata(new)?;
    if data.file_type().is_socket() {
        // It is of no use without the program that made it.
        return Ok(());
    }
    let mut name = std::ffi::OsString::from(".");
    name.push(real.file_name().unwrap_or_default());
    name.push(format!(".{}", std::process::id()));
    let copy = real.with_file_name(name);
    let result = copy_file(new, &copy, &data).and_then(|()| fs::rename(&copy, real));
    if result.is_err() {
        let _ = fs::remove_file(&copy);
    }
    result
}

fn copy_file(new: &Path, copy: &Path, data: &Metadata) -> io::Result<()> {
    if data.is_symlink() {
        symlink(fs::read_link(new)?, copy)?;
        return keep_owner(copy, data);
    }
    if data.file_type().is_fifo() {
        let path = CString::new(copy.as_os_str().as_bytes())?;
        // SAFETY: The path ends with a zero, and stays until the call is over.
        if unsafe { libc::mkfifo(path.as_ptr(), 0o600) } < 0 {
            return Err(io::Error::last_os_error());
        }
        keep_owner(copy, data)?;
        return fs::set_permissions(copy, data.permissions());
    }
    fs::copy(new, copy)?;
    let _ = chown(copy, Some(data.uid()), Some(data.gid()));
    fs::set_permissions(copy, Permissions::from_mode(data.mode() & 0o7777))?;
    let times = fs::FileTimes::new();
    let times = times
        .set_accessed(data.accessed()?)
        .set_modified(data.modified()?);
    File::options().append(true).open(copy)?.set_times(times)
}

/// What `changes` prints for one of them.
fn line(part: &Part, change: &Change) -> String {
    let place = |path: &Path| shown(&part.real.join(path));
    let places = (&*place(&change.old), &*place(&change.path));
    let note = match change.is_conflict {
        true => " (also changed outside)",
        false => "",
    };
    changes::line(change.kind, places, change.is_dir) + note
}

fn show_difference(part: &Part, change: &Change) -> Result<()> {
    let is_different = !change.is_dir && {
        // What is added has only one path.
        let old = match change.kind {
            Kind::Added => &change.path,
            _ => &change.old,
        };
        let names = [old, &change.path].map(|path| shown(&part.real.join(path)));
        let (old, new) = (part.real.join(&change.old), part.new_file(change));
        changes::show_difference(
            (&names[0], &names[1]),
            (
                Some(&*old).filter(|_| change.kind != Kind::Added),
                Some(&*new).filter(|_| change.kind != Kind::Deleted),
            ),
        )?
    };
    if !is_different {
        println!("{}", line(part, change));
    }
    Ok(())
}

/// `sandbox changes`
pub fn show(name: &str, as_difference: bool) -> Result<()> {
    let layer = Layer::existing(name, false)?;
    layer.check_whole()?;
    for part in &layer.parts {
        for change in part.changes()? {
            match as_difference {
                true => show_difference(part, &change)?,
                false => println!("{}", line(part, &change)),
            }
        }
    }
    Ok(())
}

/// `sandbox apply`
pub fn apply(name: &str, is_forced: bool) -> Result<()> {
    let layer = Layer::existing(name, true)?;
    if let Some(plan) = layer.read_plan()? {
        layer.apply(&plan)?;
        return layer.delete();
    }
    let plan = layer.parts.iter().map(Part::changes);
    let plan: Vec<_> = plan.collect::<Result<_>>()?;
    let all = layer.parts.iter().zip(&plan).flat_map(|(part, changes)| {
        let conflicts = changes.iter().filter(|change| change.is_conflict);
        conflicts.map(|change| line(part, change))
    });
    let conflicts: Vec<_> = all.collect();
    if !conflicts.is_empty() && !is_forced {
        for line in conflicts {
            eprintln!("{line}");
        }
        return Err("nothing was applied; use --force to replace these".into());
    }
    layer.write_plan(&plan)?;
    layer.apply(&plan)?;
    layer.delete()
}

/// `sandbox drop`
pub fn discard(name: &str, is_forced: bool) -> Result<()> {
    let layer = Layer::existing(name, true)?;
    if !is_forced {
        layer.check_whole()?;
    }
    layer.delete()
}

/// `sandbox layers`
pub fn list() -> Result<()> {
    for name in names()? {
        let text = match Layer::existing(&name, false) {
            Ok(layer) => {
                let parts = layer.parts.iter();
                let parts = parts.map(|part| shown(&part.real).display().to_string());
                parts.collect::<Vec<_>>().join(" ")
            }
            Err(err) => format!("({err})"),
        };
        println!("{name}\t{text}");
    }
    Ok(())
}

/// The only name among the arguments.
pub fn only_name(rest: &[Vec<u8>]) -> Result<String> {
    match rest {
        [name] => Ok(path(name).to_string_lossy().into_owned()),
        [] => Err("which layer?".into()),
        _ => Err("only one layer at a time".into()),
    }
}

#[cfg(test)]
pub mod tests {
    use std::cell::Cell;

    use super::*;

    fn part(name: &str) -> Part {
        let place = env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&place);
        for dir in [
            "real/dir/deep",
            "real/full",
            "changes/files",
            "changes/gone",
            "changes/new",
        ] {
            fs::create_dir_all(place.join(dir)).unwrap();
        }
        for file in [
            "same",
            "file",
            "other",
            "dir/file",
            "dir/deep/file",
            "full/a",
        ] {
            fs::write(place.join("real").join(file), file).unwrap();
        }
        fs::write(
            place.join("path"),
            place.join("real").as_os_str().as_bytes(),
        )
        .unwrap();
        Part::open(&place).unwrap()
    }

    fn write(part: &Part, path: &str, text: &str) {
        let place = part.changes.join(path);
        fs::create_dir_all(place.parent().unwrap()).unwrap();
        fs::write(place, text).unwrap();
    }

    fn lines(part: &Part) -> Vec<String> {
        let changes = part.changes().unwrap();
        let line = |change: &Change| {
            let text = line(part, change);
            text.replace(&format!("{}/", part.real.display()), "")
        };
        changes.iter().map(line).collect()
    }

    thread_local! {
        /// How many times `may_go_on` still says yes.
        static LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
    }

    pub fn may_go_on() -> Result<()> {
        let left = LEFT.get().checked_sub(1).ok_or("interrupted")?;
        LEFT.set(left);
        Ok(())
    }

    /// Each step is interrupted everywhere, and done once too often.
    fn apply(part: &Part) {
        let changes = vec![part.changes().unwrap()];
        let changes = &read_plan(&write_plan(&changes)).unwrap()[0];
        for step in STEPS {
            let interrupted = |count: &usize| {
                LEFT.set(*count);
                step(part, changes).is_err_and(|err| err == "interrupted")
            };
            assert!((0..100).take_while(interrupted).count() < 100);
            LEFT.set(usize::MAX);
            step(part, changes).unwrap();
        }
    }

    /// As the kernel does it when a directory from below moves. Returns where the marks are.
    fn note_move(part: &Part, old: &str, new: &str) -> PathBuf {
        let place = part.changes.join("files").join(new);
        fs::create_dir_all(&place).unwrap();
        let number = fs::metadata(&place).unwrap().ino().to_string();
        let moved = part.changes.join("moved");
        fs::create_dir_all(&moved).unwrap();
        symlink(old, moved.join(&number)).unwrap();
        let hidden = part.changes.join("hidden").join(number);
        fs::create_dir_all(&hidden).unwrap();
        hidden
    }

    fn tree(place: &Path) -> Vec<String> {
        let mut found = Vec::new();
        for entry in fs::read_dir(place).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            match path.is_dir() {
                true => {
                    found.push(format!("{name}/"));
                    found.extend(tree(&path).iter().map(|below| format!("{name}/{below}")));
                }
                false => found.push(format!("{name}={}", fs::read_to_string(&path).unwrap())),
            }
        }
        found.sort();
        found
    }

    #[test]
    fn moves_directories() {
        // Two that take each other's places, one of them with something new, something different,
        // and without a file. A directory from inside of it is now elsewhere.
        let part = part("layer-move");
        let hidden = note_move(&part, "dir", "full");
        note_move(&part, "full", "dir");
        note_move(&part, "dir/deep", "new/deep");
        write(&part, "files/full/new", "new");
        write(&part, "files/dir/a", "changed");
        write(&part, "files/new/deep/more", "more");
        fs::write(hidden.join("file"), "").unwrap();
        fs::write(hidden.join("deep"), "").unwrap();
        let expected = [
            "R full/ -> dir/",
            "M dir/a",
            "R dir/ -> full/",
            "D dir/file",
            "A full/new",
            "A new/",
            "R dir/deep/ -> new/deep/",
            "A new/deep/more",
        ];
        assert_eq!(lines(&part), expected);
        apply(&part);
        let expected = [
            "dir/",
            "dir/a=changed",
            "file=file",
            "full/",
            "full/new=new",
            "new/",
            "new/deep/",
            "new/deep/file=dir/deep/file",
            "new/deep/more=more",
            "other=other",
            "same=same",
        ];
        assert_eq!(tree(&part.real), expected);
        fs::remove_dir_all(part.changes.parent().unwrap()).unwrap();
    }

    #[test]
    fn moves_over_others_and_back() {
        let part = part("layer-back");
        // One replaces another one, and one is back in its place, with a change.
        note_move(&part, "full", "dir");
        write(&part, "gone/full", "");
        note_move(&part, "dir/deep", "deep");
        assert_eq!(
            lines(&part),
            ["R dir/deep/ -> deep/", "D dir/", "R full/ -> dir/"]
        );
        apply(&part);
        let expected = [
            "deep/",
            "deep/file=dir/deep/file",
            "dir/",
            "dir/a=full/a",
            "file=file",
            "other=other",
            "same=same",
        ];
        assert_eq!(tree(&part.real), expected);
        fs::remove_dir_all(part.changes.parent().unwrap()).unwrap();

        let part = self::part("layer-back");
        note_move(&part, "dir", "dir");
        write(&part, "files/dir/file", "changed");
        assert_eq!(lines(&part), ["M dir/file"]);
        // Nobody can move what is not there any more.
        note_move(&part, "full", "moved");
        write(&part, "gone/full", "");
        write(&part, "files/moved/b", "b");
        fs::remove_dir_all(part.real.join("full")).unwrap();
        let expected = [
            "M dir/file",
            "R full/ -> moved/ (also changed outside)",
            "A moved/b",
        ];
        assert_eq!(lines(&part), expected);
        apply(&part);
        assert_eq!(tree(&part.real.join("moved")), ["b=b"]);
        // A link that leads somewhere else is not from the kernel.
        note_move(&part, "../outside", "x");
        assert!(part.changes().is_err());
        fs::remove_dir_all(part.changes.parent().unwrap()).unwrap();
    }

    #[test]
    fn reads_only_whole_plans() {
        let change = |kind, path: &str, old: &str| Change {
            kind,
            path: path.into(),
            old: old.into(),
            is_dir: kind == Kind::Moved,
            is_conflict: false,
        };
        let plan = vec![
            vec![
                change(Kind::Added, "a\nb", ""),
                change(Kind::Moved, "x", "y/z"),
            ],
            Vec::new(),
            vec![change(Kind::Deleted, "AB", "AB")],
        ];
        let text = write_plan(&plan);
        assert_eq!(read_plan(&text), Some(plan));
        assert_eq!(read_plan(&text[..text.len() - 1]), None);
        assert_eq!(read_plan(b""), None);
    }

    #[test]
    fn finds_and_applies_changes() {
        let part = part("layer-apply");
        write(&part, "files/same", "same");
        write(&part, "files/file", "changed");
        write(&part, "files/dir/new/file", "new");
        write(&part, "gone/other", "");
        write(&part, "gone/dir/deep", "");
        // A file that is now a directory, and the other way around.
        write(&part, "gone/full", "");
        write(&part, "files/full", "a file");
        write(&part, "gone/dir/file", "");
        write(&part, "files/dir/file/inside", "inside");
        let expected = [
            "D dir/deep/",
            "D dir/file",
            "A dir/file/",
            "A dir/file/inside",
            "A dir/new/",
            "A dir/new/file",
            "M file",
            "D full/",
            "A full",
            "D other",
        ];
        assert_eq!(lines(&part), expected);
        apply(&part);
        let read = |path: &str| fs::read_to_string(part.real.join(path)).unwrap();
        assert_eq!(read("file"), "changed");
        assert_eq!(read("same"), "same");
        assert_eq!(read("full"), "a file");
        assert_eq!(read("dir/file/inside"), "inside");
        assert_eq!(read("dir/new/file"), "new");
        assert!(!part.real.join("other").exists() && !part.real.join("dir/deep").exists());
        fs::remove_dir_all(part.changes.parent().unwrap()).unwrap();
    }

    #[test]
    fn notices_what_others_have_changed() {
        let part = part("layer-conflict");
        write(&part, "files/file", "changed");
        write(&part, "files/dir/file", "equal");
        write(&part, "gone/full", "");
        write(&part, "gone/other", "");
        std::thread::sleep(std::time::Duration::from_millis(20));
        for (file, text) in [
            ("file", "outside"),
            ("dir/file", "equal"),
            ("full/b", "new"),
        ] {
            fs::write(part.real.join(file), text).unwrap();
        }
        let expected = [
            "M file (also changed outside)",
            "D full/ (also changed outside)",
            "D other",
        ];
        assert_eq!(lines(&part), expected);
        fs::remove_dir_all(part.changes.parent().unwrap()).unwrap();
    }

    #[test]
    fn names_of_layers() {
        assert!(check_name("try-1.x").is_ok());
        for name in ["", ".", "..", "a/b", "-x", "a b"] {
            assert!(check_name(name).is_err(), "{name}");
        }
    }
}
