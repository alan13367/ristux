//! What is different since a restore point, and how to take it back.

use std::{
    collections::{HashMap, HashSet},
    ffi::CString,
    fs::{self, DirBuilder, Permissions},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt, lchown},
    },
    path::{Path, PathBuf},
};

use ristux_programs::changes::{self, Kind, failed, is_equal, look, nanos, shown};

use crate::{
    Result,
    store::{Details, Entry, Point, Sort, Tree, is_skipped},
};

#[derive(Debug)]
pub struct Change {
    pub kind: Kind,
    /// Below the directory of the restore point, as everything was then.
    pub old: PathBuf,
    /// The same as it is now.
    pub new: PathBuf,
    pub is_dir: bool,
    /// The number of the old file or directory.
    number: u64,
    /// The old contents are lost.
    pub is_lost: bool,
    /// Something has happened to it after the restore point had ended.
    pub is_later: bool,
    /// Only the time is another one, which is not worth telling.
    pub is_minor: bool,
}

/// A directory that was there.
struct Old {
    number: u64,
    path: PathBuf,
    entries: Vec<Entry>,
    details: Option<Details>,
}

pub struct Comparison<'a> {
    point: &'a Point,
    now: Tree,
    end: Option<i128>,
    old: Vec<Old>,
    pub changes: Vec<Change>,
}

impl<'a> Comparison<'a> {
    pub fn new(point: &'a Point) -> Result<Self> {
        let top = &point.path;
        let data = look(top)?.ok_or_else(|| format!("{}: it is gone", top.display()))?;
        if data.ino() != point.top {
            return Err(format!("{}: this is another directory now", top.display()));
        }
        let mut found = Self {
            point,
            now: Tree::read(top)?,
            end: point.end()?,
            old: Vec::new(),
            changes: Vec::new(),
        };
        found.find_old()?;
        found.compare()?;
        Ok(found)
    }

    /// Whether a directory from then still exists. Its number can belong to another one now.
    fn is_there(&self, number: u64) -> bool {
        self.now.places.contains_key(&number) && !self.point.is_gone(number)
    }

    /// Goes through all directories that were there, those above first.
    fn find_old(&mut self) -> Result<()> {
        let mut waiting = vec![(self.point.top, PathBuf::new())];
        let mut known = HashSet::new();
        let mut old = Vec::new();
        while let Some((number, path)) = waiting.pop() {
            if !known.insert(number) {
                continue;
            }
            let (details, mut entries) = match self.point.names(number)? {
                Some((details, entries)) => (Some(details), entries),
                // Nobody has changed the names in there, or not before the end.
                None if self.is_there(number) => {
                    let entries = self.now.entries.get(&number);
                    (None, entries.cloned().unwrap_or_default())
                }
                None => (None, Vec::new()),
            };
            let place = self.point.path.join(&path);
            entries.retain(|entry| {
                entry.sort != Sort::Directory || !is_skipped(&place.join(&entry.name))
            });
            for entry in &entries {
                if entry.sort == Sort::Directory {
                    waiting.push((entry.number, path.join(&entry.name)));
                }
            }
            old.push(Old {
                number,
                path,
                entries,
                details,
            });
        }
        self.old = old;
        Ok(())
    }

    fn is_later(&self, new: &Path) -> Result<bool> {
        let data = look(&self.point.path.join(new))?;
        Ok(match (self.end, data) {
            (Some(end), Some(data)) => nanos(data.ctime(), data.ctime_nsec()) > end,
            _ => false,
        })
    }

    fn compare(&mut self) -> Result<()> {
        let old: HashSet<u64> = self.old.iter().map(|dir| dir.number).collect();
        let is_old = |entry: &Entry| {
            let is_dir = entry.sort == Sort::Directory;
            is_dir && old.contains(&entry.number) && !self.point.is_gone(entry.number)
        };
        let mut found = Vec::new();
        for dir in &self.old {
            let place = self.now.places.get(&dir.number);
            let place = place.filter(|_| self.is_there(dir.number));
            let now = place.and_then(|_| self.now.entries.get(&dir.number));
            let mut now: HashMap<_, _> = now
                .into_iter()
                .flatten()
                .map(|entry| (&*entry.name, entry))
                .collect();
            let path_now = place.map(|(_, path)| path);
            if let Some(change) = self.compare_details(dir, path_now)? {
                found.push(change);
            }
            for entry in &dir.entries {
                let old = dir.path.join(&entry.name);
                if entry.sort == Sort::Directory {
                    found.extend(self.compare_directory(dir.number, entry, old));
                } else {
                    let same = now.get(&*entry.name).copied();
                    let same = same.filter(|now| now.sort == Sort::Other);
                    if same.is_some() {
                        now.remove(&*entry.name);
                    }
                    found.extend(self.compare_file(entry, same, old, path_now)?);
                }
            }
            for entry in now.into_values().filter(|entry| !is_old(entry)) {
                let new = path_now.map_or_else(PathBuf::new, |path| path.join(&entry.name));
                self.add_new(entry, new, &is_old, &mut found)?;
            }
        }
        let key = |change: &Change| match change.kind {
            Kind::Added => change.new.clone(),
            _ => change.old.clone(),
        };
        found.sort_by_cached_key(key);
        self.changes = found;
        Ok(())
    }

    fn compare_directory(&self, above: u64, entry: &Entry, old: PathBuf) -> Option<Change> {
        let change = |kind, new: &Path, is_later| Change {
            kind,
            new: new.to_path_buf(),
            old: old.clone(),
            is_dir: true,
            number: entry.number,
            is_lost: false,
            is_later,
            is_minor: false,
        };
        if !self.is_there(entry.number) {
            let is_later = !self.point.is_gone(entry.number);
            return Some(change(Kind::Deleted, &old, is_later));
        }
        let (above_now, new) = self.now.places.get(&entry.number)?;
        let is_moved = *above_now != above || new.file_name() != Some(&entry.name);
        is_moved.then(|| change(Kind::Moved, new, false))
    }

    /// A directory with another owner or mode.
    fn compare_details(&self, dir: &Old, path: Option<&PathBuf>) -> Result<Option<Change>> {
        let (Some(details), Some(path)) = (dir.details, path) else {
            return Ok(None);
        };
        let Some(data) = look(&self.point.path.join(path))? else {
            return Ok(None);
        };
        let now = (data.mode() & 0o7777, data.uid(), data.gid());
        let is_same = now == (details.mode & 0o7777, details.owner, details.group);
        Ok((!is_same).then(|| Change {
            kind: Kind::Modified,
            old: dir.path.clone(),
            new: path.clone(),
            is_dir: true,
            number: dir.number,
            is_lost: false,
            is_later: false,
            is_minor: false,
        }))
    }

    fn compare_file(
        &self,
        entry: &Entry,
        now: Option<&Entry>,
        old: PathBuf,
        dir: Option<&PathBuf>,
    ) -> Result<Option<Change>> {
        let number = entry.number;
        let version = self.point.file(number);
        let kept = look(&version)?;
        let details = look(&self.point.details(number))?;
        let is_lost = kept.is_none() && self.point.was_too_large(number);
        let new = match (now, dir) {
            (Some(entry), Some(dir)) => dir.join(&entry.name),
            _ => old.clone(),
        };
        let mut change = Change {
            kind: Kind::Modified,
            old,
            new,
            is_dir: false,
            number,
            is_lost,
            is_later: false,
            is_minor: false,
        };
        let is_kept = kept.is_some() || is_lost;
        let place = self.point.path.join(&change.new);
        let data = match now {
            Some(_) => look(&place)?,
            None => None,
        };
        let Some(data) = data else {
            change.kind = Kind::Deleted;
            // Otherwise it was removed later, and nobody has kept it.
            return Ok(is_kept.then_some(change));
        };
        let is_different = match &kept {
            Some(kept) if kept.ino() != data.ino() => {
                let with_mode = details.as_ref().map_or(kept, |details| details);
                with_mode.mode() & 0o7777 != data.mode() & 0o7777
                    || kept.mode() & libc::S_IFMT as u32 != data.mode() & libc::S_IFMT as u32
                    || !has_equal_contents((&version, kept), (&place, &data))?
            }
            _ if is_lost => true,
            _ if data.ino() != number && kept.is_none() => false,
            _ => details.as_ref().is_some_and(|old| {
                let all = |data: &fs::Metadata| (data.mode() & 0o7777, data.uid(), data.gid());
                all(old) != all(&data)
            }),
        };
        change.is_later = self.is_later(&change.new)?;
        if !is_different {
            let old = details.as_ref().or(kept.as_ref());
            let time = |data: &fs::Metadata| (data.mtime(), data.mtime_nsec());
            change.is_minor = old.is_some_and(|old| time(old) != time(&data));
        }
        Ok((is_different || change.is_minor && !change.is_later).then_some(change))
    }

    /// Something that was not there, with all that is in it.
    fn add_new(
        &self,
        entry: &Entry,
        new: PathBuf,
        is_old: &impl Fn(&Entry) -> bool,
        found: &mut Vec<Change>,
    ) -> Result<()> {
        let is_dir = entry.sort == Sort::Directory;
        if is_dir {
            let entries = self.now.entries.get(&entry.number);
            for inner in entries.into_iter().flatten().filter(|inner| !is_old(inner)) {
                self.add_new(inner, new.join(&inner.name), is_old, found)?;
            }
        }
        found.push(Change {
            kind: Kind::Added,
            old: new.clone(),
            is_dir,
            number: entry.number,
            is_lost: false,
            is_later: self.is_later(&new)?,
            is_minor: false,
            new,
        });
        Ok(())
    }

    /// Keeps only what is at these places, or in them.
    pub fn select(&mut self, wanted: &[PathBuf]) {
        if wanted.is_empty() {
            return;
        }
        let is_in = |path: &Path| wanted.iter().any(|wanted| path.starts_with(wanted));
        let is_selected = |change: &Change| is_in(&change.old) || is_in(&change.new);
        let needed: HashSet<PathBuf> = self
            .changes
            .iter()
            .filter(|change| is_selected(change) && change.kind != Kind::Added)
            .flat_map(|change| change.old.ancestors().skip(1).map(Path::to_path_buf))
            .collect();
        self.changes.retain(|change| {
            let is_needed = change.is_dir
                && matches!(change.kind, Kind::Deleted | Kind::Moved)
                && needed.contains(&change.old);
            is_selected(change) || is_needed
        });
    }

    /// Makes everything as it was. What is not there any more, or not yet, is only a reason to go
    /// on, so this can be done again after an interruption.
    pub fn undo(&self) -> Result<()> {
        let top = &self.point.path;
        let of = |kind, is_dir| {
            let changes = self.changes.iter();
            changes.filter(move |change| (change.kind, change.is_dir) == (kind, is_dir))
        };
        for change in of(Kind::Added, false) {
            let place = top.join(&change.new);
            ignore_missing(fs::remove_file(&place)).map_err(failed(&place))?;
        }
        // Directories that have moved can be in the way of each other, and new ones can be in them, or
        // around them. The innermost come first, so that all others are still where they were.
        let between = top.join(format!(".undo-{}", std::process::id()));
        let has_moved = of(Kind::Moved, true).next().is_some();
        if has_moved {
            let made = DirBuilder::new().mode(0o700).create(&between);
            made.map_err(failed(&between))?;
        }
        let mut dirs: Vec<_> = of(Kind::Moved, true).chain(of(Kind::Added, true)).collect();
        dirs.sort_by(|a, b| b.new.cmp(&a.new));
        for change in dirs {
            let place = top.join(&change.new);
            let result = match change.kind {
                Kind::Moved => fs::rename(&place, between.join(change.number.to_string())),
                _ => ignore_missing(fs::remove_dir(&place)),
            };
            result.map_err(failed(&place))?;
        }
        // Those above come first.
        for change in self.changes.iter().filter(|change| change.is_dir) {
            let place = top.join(&change.old);
            match change.kind {
                Kind::Deleted => {
                    let made = DirBuilder::new().mode(0o700).create(&place);
                    made.map_err(failed(&place))?;
                }
                Kind::Moved => {
                    let from = between.join(change.number.to_string());
                    fs::rename(from, &place).map_err(failed(&place))?;
                }
                _ => {}
            }
        }
        if has_moved {
            fs::remove_dir(&between).map_err(failed(&between))?;
        }
        for kind in [Kind::Modified, Kind::Deleted] {
            for change in of(kind, false).filter(|change| !change.is_lost) {
                let place = top.join(&change.old);
                self.put_back(change.number, &place)
                    .map_err(failed(&place))?;
            }
        }
        self.put_back_details()
    }

    /// The old version gets one more name, which then takes the place of the new one.
    fn put_back(&self, number: u64, place: &Path) -> io::Result<()> {
        let version = self.point.file(number);
        let details = self.point.details(number);
        let Ok(old) = fs::symlink_metadata(&version) else {
            // Only the owner, the mode, or the times have changed.
            return copy_details(&fs::symlink_metadata(details)?, place);
        };
        if let Ok(details) = fs::symlink_metadata(&details) {
            copy_details(&details, &version)?;
        }
        let mut name = std::ffi::OsString::from(".");
        name.push(place.file_name().unwrap_or_default());
        name.push(format!(".{}", std::process::id()));
        let new = place.with_file_name(name);
        fs::hard_link(&version, &new)?;
        let is_same = fs::symlink_metadata(place).is_ok_and(|now| now.ino() == old.ino());
        let result = match is_same {
            // Moving one name of a file to another one of it does nothing.
            true => Ok(()),
            false => fs::rename(&new, place),
        };
        if result.is_err() || is_same {
            fs::remove_file(&new)?;
        }
        result
    }

    /// Directories get their old owners, modes, and times. Those inside come first, because doing
    /// it changes the time of the one above.
    fn put_back_details(&self) -> Result<()> {
        let changed: Vec<&Path> = self.changes.iter().map(|change| &*change.old).collect();
        let is_changed = |dir: &Old| {
            changed.iter().any(|path| {
                *path == dir.path || path.parent().is_some_and(|above| above == dir.path)
            })
        };
        for dir in self.old.iter().rev().filter(|dir| is_changed(dir)) {
            let Some(details) = dir.details else {
                continue;
            };
            let place = self.point.path.join(&dir.path);
            let put = || {
                let data = fs::metadata(&place)?;
                if (data.uid(), data.gid()) != (details.owner, details.group) {
                    lchown(&place, Some(details.owner), Some(details.group))?;
                }
                fs::set_permissions(&place, Permissions::from_mode(details.mode & 0o7777))?;
                let time = libc::timespec {
                    tv_sec: (details.changed / 1_000_000_000) as _,
                    tv_nsec: (details.changed % 1_000_000_000) as _,
                };
                set_times(&place, [time, time])
            };
            put().map_err(failed(&place))?;
        }
        Ok(())
    }

    /// Those that a person wants to know about.
    pub fn shown(&self) -> impl Iterator<Item = &Change> {
        self.changes.iter().filter(|change| !change.is_minor)
    }

    pub fn line(&self, change: &Change) -> String {
        let place = |path: &Path| shown(&self.point.path.join(path));
        let places = (&*place(&change.old), &*place(&change.new));
        let note = match (change.is_lost, change.is_later) {
            (true, _) => " (too large, the old contents are lost)",
            (_, true) => " (also changed later)",
            _ => "",
        };
        changes::line(change.kind, places, change.is_dir) + note
    }

    pub fn show_difference(&self, change: &Change) -> Result<()> {
        let is_shown = !change.is_dir && !change.is_lost && {
            let names = [&change.old, &change.new].map(|path| shown(&self.point.path.join(path)));
            let kept = self.point.file(change.number);
            let new = self.point.path.join(&change.new);
            let old = Some(&*kept).filter(|kept| change.kind != Kind::Added && kept.exists());
            let new = Some(&*new).filter(|_| change.kind != Kind::Deleted);
            // Only its details are different.
            let has_both = old.is_some() || change.kind == Kind::Added;
            has_both && changes::show_difference((&names[0], &names[1]), (old, new))?
        };
        if !is_shown {
            println!("{}", self.line(change));
        }
        Ok(())
    }
}

fn has_equal_contents(old: (&Path, &fs::Metadata), new: (&Path, &fs::Metadata)) -> Result<bool> {
    if old.1.len() != new.1.len() {
        return Ok(false);
    }
    // The mode of the copy can be one from later.
    match old.1.mode() == new.1.mode() {
        true => is_equal(old, new),
        false => is_equal(old, (new.0, old.1)),
    }
}

fn copy_details(old: &fs::Metadata, place: &Path) -> io::Result<()> {
    let now = fs::symlink_metadata(place)?;
    if (now.uid(), now.gid()) != (old.uid(), old.gid()) {
        lchown(place, Some(old.uid()), Some(old.gid()))?;
    }
    if now.is_symlink() {
        return Ok(());
    }
    fs::set_permissions(place, Permissions::from_mode(old.mode() & 0o7777))?;
    let time = |seconds, nanos| libc::timespec {
        tv_sec: seconds,
        tv_nsec: nanos,
    };
    set_times(
        place,
        [
            time(old.atime(), old.atime_nsec()),
            time(old.mtime(), old.mtime_nsec()),
        ],
    )
}

/// Without opening it, which could need rights that nobody has.
fn set_times(place: &Path, times: [libc::timespec; 2]) -> io::Result<()> {
    let path = CString::new(place.as_os_str().as_bytes())?;
    let flags = libc::AT_SYMLINK_NOFOLLOW;
    // SAFETY: The path ends with a zero, and both stay until the call is over.
    match unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
