//! Layers: what commands change in directories, kept apart from these until somebody decides.
//!
//! Each layer has a name and is a directory of the user, with a numbered one for each
//! directory that it covers. That has the `path` and the `changes`, which the kernel writes:
//! `files` with everything new or different, and `gone` with an empty file for each name that
//! was removed.

use std::{
    collections::BTreeSet,
    env, fs,
    fs::{File, Metadata, Permissions},
    io::{self, Read},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, PermissionsExt, chown, lchown, symlink},
    },
    path::{Path, PathBuf},
    process::Command,
};

use ristux_programs::{describe, path};

use super::{Result, open_directories};

/// Changes to one directory.
pub struct Part {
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Change {
    pub kind: Kind,
    /// In the directory that is covered.
    pub path: PathBuf,
    pub is_dir: bool,
    /// Somebody else has changed it, too.
    pub is_conflict: bool,
}

fn failed(place: &Path) -> impl Fn(io::Error) -> String {
    let place = place.display().to_string();
    move |err| format!("{place}: {}", describe(&err))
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
        open_directories(&self.place);
        fs::remove_dir_all(&self.place).map_err(failed(&self.place))
    }
}

impl Part {
    fn open(place: &Path) -> Result<Self> {
        let path = place.join("path");
        let real = fs::read(&path).map_err(failed(&path))?;
        let data = fs::metadata(&path).map_err(failed(&path))?;
        Ok(Self {
            real: PathBuf::from(std::ffi::OsString::from_vec(real)),
            changes: place.join("changes"),
            since: nanos(data.mtime(), data.mtime_nsec()),
        })
    }

    /// The new contents of something.
    pub fn new_file(&self, change: &Change) -> PathBuf {
        self.changes.join("files").join(&change.path)
    }

    /// Everything that `apply` would do, in this order.
    pub fn changes(&self) -> Result<Vec<Change>> {
        let mut found = Vec::new();
        self.compare(Path::new(""), true, &mut found)?;
        Ok(found)
    }

    fn compare(&self, dir: &Path, is_real: bool, found: &mut Vec<Change>) -> Result<()> {
        let (files, gone) = (self.changes.join("files"), self.changes.join("gone"));
        let mut names = BTreeSet::new();
        // In something new, nothing can be gone.
        let trees = [Some(&files), Some(&gone).filter(|_| is_real)];
        for tree in trees.into_iter().flatten() {
            let place = tree.join(dir);
            let entries = match fs::read_dir(&place) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                result => result.map_err(failed(&place))?,
            };
            for entry in entries {
                names.insert(entry.map_err(failed(&place))?.file_name());
            }
        }
        for name in names {
            let path = dir.join(name);
            let new = look(&files.join(&path))?;
            let is_gone = is_real && look(&gone.join(&path))?.is_some_and(|data| !data.is_dir());
            let mut old = match is_real {
                true => look(&self.real.join(&path))?,
                false => None,
            };
            let stays = |old: &Metadata| {
                let is_dir = |data: &Metadata| data.is_dir();
                !is_gone && new.as_ref().is_some_and(is_dir) == old.is_dir()
            };
            let mut change = |kind, is_dir, is_conflict| {
                let path = path.clone();
                found.push(Change {
                    kind,
                    path,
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
                let is_new = self.is_newer(&self.real.join(&path), &data)?;
                change(Kind::Deleted, data.is_dir(), is_new);
            }
            let Some(new) = new else {
                continue;
            };
            match old {
                Some(old) if new.is_dir() => {
                    if old.mode() != new.mode() && old.uid() == new.uid() {
                        change(Kind::Modified, true, false);
                    }
                }
                Some(old) => {
                    let real = self.real.join(&path);
                    if !is_equal((&real, &old), (&files.join(&path), &new))? {
                        change(Kind::Modified, false, self.is_newer(&real, &old)?);
                    }
                }
                None => change(Kind::Added, new.is_dir(), false),
            }
            if new.is_dir() {
                self.compare(
                    &path,
                    old_is_dir(&self.real, &path, is_real && !is_gone),
                    found,
                )?;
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

    /// Does everything for real. If it fails, it can go on later.
    pub fn apply(&self, changes: &[Change]) -> Result<()> {
        for change in changes {
            let (new, real) = (self.new_file(change), self.real.join(&change.path));
            let result = match (change.kind, change.is_dir) {
                (Kind::Deleted, true) => {
                    open_directories(&real);
                    fs::remove_dir_all(&real)
                }
                (Kind::Deleted, false) => fs::remove_file(&real),
                // It gets its mode at the end, because that can forbid to write to it.
                (Kind::Added, true) => fs::DirBuilder::new().mode(0o700).create(&real),
                (Kind::Modified, true) => Ok(()),
                (_, false) => move_file(&new, &real),
            };
            result.map_err(failed(&real))?;
        }
        for change in changes.iter().rev() {
            if change.is_dir && change.kind != Kind::Deleted {
                let (new, real) = (self.new_file(change), self.real.join(&change.path));
                let data = fs::metadata(&new).map_err(failed(&new))?;
                keep_owner(&real, &data)
                    .and_then(|()| fs::set_permissions(&real, data.permissions()))
                    .map_err(failed(&real))?;
            }
        }
        Ok(())
    }
}

fn old_is_dir(real: &Path, path: &Path, is_real: bool) -> bool {
    is_real && fs::symlink_metadata(real.join(path)).is_ok_and(|data| data.is_dir())
}

fn nanos(seconds: i64, nanos: i64) -> i128 {
    i128::from(seconds) * 1_000_000_000 + i128::from(nanos)
}

/// Nothing if there is no such file.
fn look(place: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(place) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) if err.kind() == io::ErrorKind::NotADirectory => Ok(None),
        result => result.map(Some).map_err(failed(place)),
    }
}

/// Programs often write the same again.
fn is_equal(
    (old, old_data): (&Path, &Metadata),
    (new, new_data): (&Path, &Metadata),
) -> Result<bool> {
    if old_data.mode() != new_data.mode() || old_data.len() != new_data.len() {
        return Ok(false);
    }
    if old_data.is_symlink() {
        let read = |place: &Path| fs::read_link(place).map_err(failed(place));
        return Ok(read(old)? == read(new)?);
    }
    if !old_data.is_file() {
        return Ok(true);
    }
    let open = |place: &Path| File::open(place).map_err(failed(place));
    let (mut old_file, mut new_file) = (open(old)?, open(new)?);
    let (mut a, mut b) = (vec![0; 65536], vec![0; 65536]);
    loop {
        let count = old_file.read(&mut a).map_err(failed(old))?;
        if count == 0 {
            return Ok(true);
        }
        match new_file.read_exact(&mut b[..count]) {
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            result => result.map_err(failed(new))?,
        }
        if a[..count] != b[..count] {
            return Ok(false);
        }
    }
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
    if !data.is_file() {
        // Pipes and sockets are of no use without the programs that made them.
        return Err(io::Error::from(io::ErrorKind::Unsupported));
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

/// How a user would name something from the working directory.
fn shown(place: &Path) -> PathBuf {
    let here = env::current_dir().unwrap_or_default();
    match place.strip_prefix(here) {
        Ok(short) if !short.as_os_str().is_empty() => short.to_path_buf(),
        _ => place.to_path_buf(),
    }
}

/// What `changes` prints for one of them.
fn line(part: &Part, change: &Change) -> String {
    let letter = match change.kind {
        Kind::Added => 'A',
        Kind::Modified => 'M',
        Kind::Deleted => 'D',
    };
    let place = shown(&part.real.join(&change.path));
    let end = if change.is_dir { "/" } else { "" };
    let note = match change.is_conflict {
        true => " (also changed outside)",
        false => "",
    };
    format!("{letter} {}{end}{note}", place.display())
}

fn show_difference(part: &Part, change: &Change) -> Result<()> {
    if change.is_dir {
        println!("{}", line(part, change));
        return Ok(());
    }
    let (real, new) = (part.real.join(&change.path), part.new_file(change));
    let none = PathBuf::from("/dev/null");
    let name = shown(&real);
    let name = name.strip_prefix("/").unwrap_or(&name);
    let label = |side: &str| format!("--label={side}/{}", name.display());
    let mut command = Command::new("diff");
    let (old, new) = match change.kind {
        Kind::Added => (none, new),
        Kind::Modified => (real, new),
        Kind::Deleted => (real, none),
    };
    command.arg("-u").arg(label("a")).arg(label("b"));
    let status = command.arg("--").arg(old).arg(new).status();
    let status = status.map_err(|err| format!("diff: {}", describe(&err)))?;
    match status.code() {
        Some(0) => println!("{}", line(part, change)),
        Some(1) => {}
        _ => return Err("diff has failed".into()),
    }
    Ok(())
}

/// `sandbox changes`
pub fn show(name: &str, as_difference: bool) -> Result<()> {
    let layer = Layer::existing(name, false)?;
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
    let parts = layer.parts.iter();
    let parts = parts.map(|part| Ok((part, part.changes()?)));
    let parts: Vec<_> = parts.collect::<Result<_>>()?;
    let all = parts.iter().flat_map(|(part, changes)| {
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
    for (part, changes) in &parts {
        part.apply(changes)?;
    }
    drop(parts);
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
mod tests {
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
        part.apply(&part.changes().unwrap()).unwrap();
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
