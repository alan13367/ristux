//! What commands changed in `/etc`, and the way back.
//!
//! The settings of the system are few and small, so all of them are read before a command and
//! after it. What is different gets kept where only root can read it.

use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::{
        self,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

use ristux_programs::describe;
use serde_json::{Value, json};

pub const SETTINGS: &str = "/etc";
const KEPT: &str = "/var/lib/requests";
/// How many commands can be taken back. Those before them are forgotten.
const MOST_KEPT: usize = 50;
/// What larger files had is not kept.
const LARGEST: u64 = 1 << 20;

#[derive(Clone, Debug, Eq, PartialEq)]
enum Kind {
    File(Vec<u8>),
    /// Too large to keep: its size, and when it was changed.
    Large(u64, i64),
    Link(String),
    Directory,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Entry {
    kind: Kind,
    mode: u32,
    user: u32,
    group: u32,
}

/// Everything below a directory. Names that are not text are left out.
pub struct State(BTreeMap<String, Entry>);

#[derive(Debug, Eq, PartialEq)]
struct Change {
    path: String,
    before: Option<Entry>,
    after: Option<Entry>,
}

/// What one command changed.
#[derive(Debug, Eq, PartialEq)]
pub struct Changes(Vec<Change>);

impl Entry {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        let meta = match fs::symlink_metadata(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            meta => meta?,
        };
        let kind = if meta.is_symlink() {
            Kind::Link(fs::read_link(path)?.to_string_lossy().into_owned())
        } else if meta.is_dir() {
            Kind::Directory
        } else if meta.is_file() && meta.len() <= LARGEST {
            Kind::File(fs::read(path)?)
        } else {
            Kind::Large(meta.len(), meta.mtime())
        };
        Ok(Some(Self {
            kind,
            mode: meta.mode() & 0o7777,
            user: meta.uid(),
            group: meta.gid(),
        }))
    }

    /// Puts it at a path. A file is complete there at any time, or not there yet.
    fn write(&self, path: &Path) -> io::Result<()> {
        let mut name = path.as_os_str().to_owned();
        name.push(".request-undo");
        let new = PathBuf::from(name);
        let owner = (Some(self.user), Some(self.group));
        let permissions = fs::Permissions::from_mode(self.mode);
        match &self.kind {
            Kind::Directory => {
                if !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
                    DirBuilder::new().mode(0o700).create(path)?;
                }
                unix::fs::chown(path, owner.0, owner.1)?;
                return fs::set_permissions(path, permissions);
            }
            Kind::Link(target) => {
                let _ = fs::remove_file(&new);
                unix::fs::symlink(target, &new)?;
                unix::fs::lchown(&new, owner.0, owner.1)?;
            }
            Kind::File(text) => {
                let _ = fs::remove_file(&new);
                let mut options = OpenOptions::new();
                let mut file = options.write(true).create_new(true).mode(0o600).open(&new)?;
                file.write_all(text)?;
                // The owner comes first, because a change of it takes the setuid bit away.
                unix::fs::fchown(&file, owner.0, owner.1)?;
                file.set_permissions(permissions)?;
                file.sync_all()?;
            }
            Kind::Large(..) => return Err(io::ErrorKind::FileTooLarge.into()),
        }
        fs::rename(&new, path)
    }

    fn to_json(&self) -> Value {
        let (kind, value) = match &self.kind {
            Kind::File(bytes) => match std::str::from_utf8(bytes) {
                Ok(text) => ("file", json!(text)),
                Err(_) => ("file", json!(bytes)),
            },
            Kind::Large(size, time) => ("large", json!([size, time])),
            Kind::Link(target) => ("link", json!(target)),
            Kind::Directory => ("directory", Value::Null),
        };
        json!({"kind": kind, "value": value, "mode": self.mode, "user": self.user, "group": self.group})
    }

    fn from_json(value: &Value) -> Option<Self> {
        let content = &value["value"];
        let number = |name: &str| value[name].as_u64()?.try_into().ok();
        let kind = match value["kind"].as_str()? {
            "file" => Kind::File(match content {
                Value::String(text) => text.clone().into_bytes(),
                bytes => {
                    let bytes = bytes.as_array()?.iter();
                    let bytes: Option<_> = bytes.map(|it| it.as_u64()?.try_into().ok()).collect();
                    bytes?
                }
            }),
            "large" => Kind::Large(content[0].as_u64()?, content[1].as_i64()?),
            "link" => Kind::Link(content.as_str()?.to_owned()),
            "directory" => Kind::Directory,
            _ => return None,
        };
        Some(Self {
            kind,
            mode: number("mode")?,
            user: number("user")?,
            group: number("group")?,
        })
    }
}

impl State {
    pub fn read(root: &Path) -> Self {
        let mut state = BTreeMap::new();
        let mut directories = vec![root.to_owned()];
        while let Some(directory) = directories.pop() {
            for found in fs::read_dir(directory).into_iter().flatten().flatten() {
                let path = found.path();
                let (Some(name), Ok(Some(entry))) = (path.to_str(), Entry::read(&path)) else {
                    continue;
                };
                state.insert(name.to_owned(), entry.clone());
                if entry.kind == Kind::Directory {
                    directories.push(path);
                }
            }
        }
        Self(state)
    }

    pub fn changes(mut self, mut after: Self) -> Changes {
        let mut paths: Vec<_> = self.0.keys().chain(after.0.keys()).cloned().collect();
        paths.sort_unstable();
        paths.dedup();
        let changes = paths.into_iter().map(|path| Change {
            before: self.0.remove(&path),
            after: after.0.remove(&path),
            path,
        });
        Changes(changes.filter(|it| it.before != it.after).collect())
    }
}

/// The numbers of what is kept, from the oldest on.
fn numbers(kept: &Path) -> Vec<u32> {
    let files = fs::read_dir(kept).into_iter().flatten().flatten();
    let number = |file: fs::DirEntry| file.file_name().to_str()?.strip_suffix(".json")?.parse().ok();
    let mut numbers: Vec<u32> = files.filter_map(number).collect();
    numbers.sort_unstable();
    numbers
}

fn place(kept: &Path, number: u32) -> PathBuf {
    kept.join(format!("{number}.json"))
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|change| &*change.path)
    }

    /// Writes them down, and gives their number.
    pub fn keep(&self) -> io::Result<u32> {
        self.keep_in(Path::new(KEPT))
    }

    fn keep_in(&self, kept: &Path) -> io::Result<u32> {
        DirBuilder::new().recursive(true).mode(0o700).create(kept)?;
        let changes = self.0.iter().map(|change| {
            let entry = |entry: &Option<Entry>| entry.as_ref().map(Entry::to_json);
            json!({"path": change.path, "before": entry(&change.before), "after": entry(&change.after)})
        });
        let text = Value::from_iter(changes).to_string();
        let old = numbers(kept);
        let mut number = old.last().map_or(1, |last| last + 1);
        let mut file = loop {
            let mut options = OpenOptions::new();
            let file = options.write(true).create_new(true).mode(0o600);
            match file.open(place(kept, number)) {
                // Another command has ended at the same time.
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => number += 1,
                file => break file?,
            }
        };
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        File::open(kept)?.sync_all()?;
        for number in old.iter().rev().skip(MOST_KEPT - 1) {
            let _ = fs::remove_file(place(kept, *number));
        }
        Ok(number)
    }

    pub fn load(number: u32) -> Result<Self, String> {
        Self::load_from(Path::new(KEPT), number)
    }

    fn load_from(kept: &Path, number: u32) -> Result<Self, String> {
        let text = fs::read(place(kept, number)).map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => format!("nothing is kept with the number {number}"),
            _ => describe(&err),
        })?;
        let value: Value = serde_json::from_slice(&text).unwrap_or_default();
        let change = |value: &Value| {
            let entry = |value: &Value| match value {
                Value::Null => Some(None),
                value => Entry::from_json(value).map(Some),
            };
            Some(Change {
                path: value["path"].as_str()?.to_owned(),
                before: entry(&value["before"])?,
                after: entry(&value["after"])?,
            })
        };
        let changes = value.as_array().and_then(|all| all.iter().map(change).collect());
        changes.map(Self).ok_or_else(|| "what was kept is damaged".into())
    }

    /// Puts everything back, or changes nothing if something is no longer as the command left it.
    pub fn undo(&self) -> Result<(), String> {
        for Change { path, before, after } in &self.0 {
            let failed = |err: io::Error| format!("{path}: {}", describe(&err));
            if Entry::read(Path::new(path)).map_err(failed)? != *after {
                return Err(format!("{path} was changed again since then, so nothing was undone"));
            }
            let is_lost = |entry: &Option<Entry>| {
                matches!(entry, Some(Entry { kind: Kind::Large(..), .. }))
            };
            if is_lost(before) || is_lost(after) {
                return Err(format!("{path} was too large to keep, so nothing was undone"));
            }
        }
        // What is in a directory has to go before it, and can only come back after it. Something
        // that is of another kind now is in the way, too.
        let is_directory =
            |entry: &Option<Entry>| entry.as_ref().is_some_and(|it| it.kind == Kind::Directory);
        for Change { path, before, after } in self.0.iter().rev() {
            let failed = |err: io::Error| format!("{path}: {}", describe(&err));
            if is_directory(after) && !is_directory(before) {
                fs::remove_dir(path).map_err(failed)?;
            } else if after.is_some() && (before.is_none() || is_directory(before) && !is_directory(after)) {
                fs::remove_file(path).map_err(failed)?;
            }
        }
        for Change { path, before, .. } in &self.0 {
            if let Some(entry) = before {
                let written = entry.write(Path::new(path));
                written.map_err(|err| format!("{path}: {}", describe(&err)))?;
            }
        }
        Ok(())
    }

    /// What would happen to each file, with its text if everybody may read it.
    pub fn explain(&self) -> Vec<(String, Option<Vec<u8>>)> {
        let explain = |Change { path, before, .. }: &Change| match before {
            None => (format!("{path} goes away."), None),
            Some(Entry { kind: Kind::File(text), mode, .. }) if mode & 0o004 != 0 => {
                (format!("{path} has this again:"), Some(text.clone()))
            }
            Some(Entry { kind: Kind::Link(target), .. }) => {
                (format!("{path} leads to {target} again."), None)
            }
            Some(_) => (format!("{path} is as before again."), None),
        };
        self.0.iter().map(explain).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_a_way_back() {
        let place = std::env::temp_dir().join(format!("request-{}", std::process::id()));
        let (root, kept) = (place.join("etc"), place.join("kept"));
        let _ = fs::remove_dir_all(&place);
        fs::create_dir_all(root.join("old")).unwrap();
        for (name, text) in [("hosts", &b"one"[..]), ("bytes", &[0xff, 0]), ("old/file", b"x")] {
            fs::write(root.join(name), text).unwrap();
        }
        fs::set_permissions(root.join("hosts"), fs::Permissions::from_mode(0o640)).unwrap();
        unix::fs::symlink("hosts", root.join("link")).unwrap();
        fs::write(root.join("becomes"), "a file").unwrap();
        let read = || State::read(&root);
        assert!(read().changes(read()).is_empty());

        let before = read();
        fs::write(root.join("hosts"), "two").unwrap();
        fs::set_permissions(root.join("hosts"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(root.join("bytes"), "text").unwrap();
        fs::remove_dir_all(root.join("old")).unwrap();
        fs::remove_file(root.join("link")).unwrap();
        fs::remove_file(root.join("becomes")).unwrap();
        fs::create_dir(root.join("becomes")).unwrap();
        fs::write(root.join("becomes/inner"), "new").unwrap();
        let changes = before.changes(read());
        assert_eq!(changes.paths().count(), 7);
        let number = changes.keep_in(&kept).unwrap();
        let loaded = Changes::load_from(&kept, number).unwrap();
        assert_eq!(loaded, changes);
        assert!(Changes::load_from(&kept, number + 1).is_err());

        // Somebody else was there meanwhile.
        fs::write(root.join("bytes"), "other").unwrap();
        let other = read();
        assert!(loaded.undo().unwrap_err().contains("bytes was changed again"));
        assert!(other.changes(read()).is_empty());
        fs::write(root.join("bytes"), "text").unwrap();

        loaded.undo().unwrap();
        assert_eq!(fs::read(root.join("hosts")).unwrap(), b"one");
        let mode = fs::metadata(root.join("hosts")).unwrap().mode();
        assert_eq!(mode & 0o7777, 0o640);
        assert_eq!(fs::read(root.join("bytes")).unwrap(), [0xff, 0]);
        assert_eq!(fs::read(root.join("old/file")).unwrap(), b"x");
        assert_eq!(fs::read_link(root.join("link")).unwrap(), Path::new("hosts"));
        assert_eq!(fs::read(root.join("becomes")).unwrap(), b"a file");
        assert_eq!(read().0.len(), 6);

        for _ in 0..MOST_KEPT + 5 {
            changes.keep_in(&kept).unwrap();
        }
        let numbers = numbers(&kept);
        assert_eq!((numbers.len(), numbers[0]), (MOST_KEPT, 7));
        fs::remove_dir_all(&place).unwrap();
    }
}
