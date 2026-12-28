//! Restore points and where they are. `docs/abi.md` says what the kernel writes there.
//!
//! Each one is a numbered directory of the user, with a `store` for the kernel, and `about`, which
//! says for what it is. As long as something is kept there, somebody has `lock` locked.

use std::{
    collections::HashMap,
    env,
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{DirBuilderExt, MetadataExt},
        },
    },
    path::{Path, PathBuf},
};

use ristux_programs::{
    changes::{failed, look, nanos},
    dates,
};
use serde_json::{Value, json};

use crate::Result;

const RESTORE_POINT: libc::c_long = 4111;
/// For directories on other volumes, inside of these.
pub const OWN: &str = ".undo";
/// How many stay for each directory, and for how long.
const MOST: usize = 20;
const LONGEST: i64 = 14 * 24 * 60 * 60;
/// The oldest ones go when less of the volume is free, in percent.
const LEAST_FREE: u64 = 10;

pub struct Point {
    place: PathBuf,
    pub number: u32,
    /// The directory that it is for.
    pub path: PathBuf,
    /// The number of that in the file system.
    pub top: u64,
    /// In seconds since 1970.
    pub made: i64,
    /// What ran then.
    pub title: String,
    pub is_active: bool,
}

/// One that is active until this is dropped.
pub struct Active {
    pub point: Point,
    /// Closed first, because others can look at everything once the lock is gone.
    _kept: OwnedFd,
    _lock: File,
}

/// Owner, mode, and time of a directory.
#[derive(Clone, Copy, Debug)]
pub struct Details {
    pub mode: u32,
    pub owner: u32,
    pub group: u32,
    pub changed: i128,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sort {
    Directory,
    Other,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: OsString,
    pub sort: Sort,
    pub number: u64,
}

/// Where the user has files that belong to programs.
fn state() -> Result<PathBuf> {
    let set = |name| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let state = set("XDG_STATE_HOME").or_else(|| Some(set("HOME")?.join(".local/state")));
    Ok(state.ok_or("HOME is not set")?)
}

/// Whether a directory has nothing that should be undone. Programs write to the hidden ones in the
/// home directory all the time.
pub fn is_skipped(place: &Path) -> bool {
    let name = place.file_name().unwrap_or_default();
    let home = env::var_os("HOME");
    let is_in_home = || home.is_some_and(|home| place.parent() == Some(Path::new(&home)));
    name == OWN
        || name.as_bytes().starts_with(b".") && is_in_home()
        || state().is_ok_and(|state| state == place)
}

/// Both places that can have restore points for a directory.
fn homes(dir: &Path) -> Result<Vec<PathBuf>> {
    let own = dir.ancestors().map(|above| above.join(OWN));
    let own = own.filter(|place| place.is_dir());
    Ok([state()?.join("undo")].into_iter().chain(own).collect())
}

/// All restore points for a directory and those above it, the oldest first.
pub fn all(dir: &Path) -> Result<Vec<Point>> {
    let mut points = Vec::new();
    for home in homes(dir)? {
        let entries = match fs::read_dir(&home) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            result => result.map_err(failed(&home))?,
        };
        for entry in entries.flatten() {
            let number = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok());
            // One without `about` was not finished.
            if let Some(point) = number.and_then(|number| Point::open(entry.path(), number)) {
                points.push(point);
            }
        }
    }
    points.sort_by_key(|point| point.number);
    Ok(points)
}

fn device(path: &Path) -> Result<u64> {
    Ok(fs::metadata(path).map_err(failed(path))?.dev())
}

impl Point {
    fn open(place: PathBuf, number: u32) -> Option<Self> {
        let about = fs::read(place.join("about")).ok()?;
        let about: Value = serde_json::from_slice(&about).ok()?;
        let path = about["path"].as_array()?.iter();
        let path = path.map(|byte| u8::try_from(byte.as_u64()?).ok());
        let is_active = File::open(place.join("lock"))
            .ok()?
            .try_lock_shared()
            .is_err();
        Some(Self {
            number,
            path: PathBuf::from(OsString::from_vec(path.collect::<Option<_>>()?)),
            top: about["top"].as_u64()?,
            made: about["made"].as_i64()?,
            title: about["title"].as_str()?.into(),
            is_active,
            place,
        })
    }

    /// Keeps the old versions of everything in a directory from now on.
    pub fn start(dir: &Path, title: String) -> Result<Active> {
        let data = fs::metadata(dir).map_err(failed(dir))?;
        let mut maker = DirBuilder::new();
        maker.recursive(true).mode(0o700);
        let mut home = state()?.join("undo");
        maker.create(&home).map_err(failed(&home))?;
        if device(&home)? != data.dev() {
            home = dir.join(OWN);
            maker.create(&home).map_err(failed(&home))?;
            // Git should not see it.
            let ignore = home.join(".gitignore");
            fs::write(&ignore, "*\n").map_err(failed(&ignore))?;
        }
        make_room(dir)?;
        let last = all(dir)?.last().map_or(0, |point| point.number);
        maker.recursive(false);
        let mut number = last + 1;
        let place = loop {
            let place = home.join(number.to_string());
            match maker.create(&place) {
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => number += 1,
                result => break result.map(|()| place.clone()).map_err(failed(&place))?,
            }
        };
        let point = Self {
            place,
            number,
            path: dir.to_path_buf(),
            top: data.ino(),
            made: dates::now(),
            title,
            is_active: true,
        };
        point.begin(&maker).inspect_err(|_| {
            let _ = fs::remove_dir_all(&point.place);
        })?;
        Active::new(point)
    }

    fn begin(&self, maker: &DirBuilder) -> Result<()> {
        maker.create(self.store()).map_err(failed(&self.place))?;
        let lock = self.place.join("lock");
        File::create(&lock).map_err(failed(&lock))?;
        Ok(())
    }

    fn store(&self) -> PathBuf {
        self.place.join("store")
    }

    pub fn delete(&self) -> Result<()> {
        if self.is_active {
            return Err(format!("{} is still active", self.number));
        }
        // What is left after an interruption is no restore point any more.
        let about = self.place.join("about");
        match fs::remove_file(&about) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            result => result.map_err(failed(&about))?,
        }
        fs::remove_dir_all(&self.place).map_err(failed(&self.place))
    }

    /// When the last change was kept, in nanoseconds. Nothing if that is not known, because the
    /// computer was turned off before.
    pub fn end(&self) -> Result<Option<i128>> {
        let ended = look(&self.store().join("ended"))?;
        Ok(ended.map(|data| nanos(data.mtime(), data.mtime_nsec())))
    }

    /// The old version of a file, if it is another one than now.
    pub fn file(&self, number: u64) -> PathBuf {
        self.store().join(format!("files/{number}"))
    }

    pub fn details(&self, number: u64) -> PathBuf {
        self.store().join(format!("details/{number}"))
    }

    pub fn was_too_large(&self, number: u64) -> bool {
        self.store().join(format!("large/{number}")).exists()
    }

    pub fn is_gone(&self, number: u64) -> bool {
        self.store().join(format!("gone/{number}")).exists()
    }

    /// What was in a directory, if that was different.
    pub fn names(&self, number: u64) -> Result<Option<(Details, Vec<Entry>)>> {
        for part in ["gone", "dirs"] {
            let path = self.store().join(format!("{part}/{number}"));
            let text = match fs::read(&path) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                result => result.map_err(failed(&path))?,
            };
            let names = read_names(&text);
            return Ok(Some(
                names.ok_or_else(|| format!("{}: this is damaged", path.display()))?,
            ));
        }
        Ok(None)
    }

    /// Whether nothing has changed at all, as far as the store knows.
    pub fn is_empty(&self) -> bool {
        ["files", "details", "dirs", "gone", "large"]
            .iter()
            .all(|part| {
                fs::read_dir(self.store().join(part))
                    .is_ok_and(|mut entries| entries.next().is_none())
            })
    }
}

impl Active {
    fn new(point: Point) -> Result<Self> {
        let lock = point.place.join("lock");
        let lock = File::open(&lock).map_err(failed(&lock))?;
        lock.lock().map_err(failed(&point.place))?;
        let open = |path: &Path| File::open(path).map_err(failed(path));
        let (top, store) = (open(&point.path)?, open(&point.store())?);
        // SAFETY: Both descriptors are open during the call.
        let kept = unsafe {
            libc::syscall(
                RESTORE_POINT as _,
                top.as_raw_fd(),
                store.as_raw_fd(),
                libc::O_CLOEXEC,
            )
        };
        if kept < 0 {
            let err = failed(&point.path)(io::Error::last_os_error());
            let _ = fs::remove_dir_all(&point.place);
            return Err(err);
        }
        // SAFETY: The kernel has just made this descriptor for us.
        let kept = unsafe { OwnedFd::from_raw_fd(kept as RawFd) };
        let path = point.path.as_os_str().as_bytes();
        let about = json!({
            "path": path,
            "top": point.top,
            "made": point.made,
            "title": point.title,
        });
        let place = point.place.join("about");
        fs::write(&place, about.to_string()).map_err(failed(&place))?;
        Ok(Self {
            point,
            _kept: kept,
            _lock: lock,
        })
    }

    /// Ends it, and forgets it if nothing has changed.
    pub fn end(self) -> Result<Option<Point>> {
        let Self {
            mut point,
            _kept,
            _lock,
        } = self;
        drop(_kept);
        drop(_lock);
        point.is_active = false;
        match point.is_empty() {
            true => point.delete().map(|()| None),
            false => Ok(Some(point)),
        }
    }
}

/// Removes old restore points of a directory, so that a new one has room.
fn make_room(dir: &Path) -> Result<()> {
    let points = all(dir)?;
    let mut old: Vec<_> = points.iter().filter(|point| !point.is_active).collect();
    let here = old.iter().filter(|point| point.path == dir).count();
    let mut too_many = (here + 1).saturating_sub(MOST);
    let oldest = dates::now() - LONGEST;
    old.retain(|point| {
        let is_one_of_many = point.path == dir && too_many > 0;
        too_many -= usize::from(is_one_of_many);
        // If one cannot be removed, that is no reason to do nothing.
        let is_useless = point.made < oldest || !point.path.exists();
        !(is_one_of_many || is_useless) || point.delete().is_err()
    });
    for point in old {
        if has_room(dir) {
            break;
        }
        let _ = point.delete();
    }
    Ok(())
}

fn has_room(dir: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: All zeros are a valid value, the path ends with a zero, and both stay until the call
    // is over.
    let found = unsafe {
        let mut found: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &raw mut found) == 0).then_some(found)
    };
    found.is_none_or(|found| {
        let (free, all) = (u128::from(found.f_bavail), u128::from(found.f_blocks));
        free * 100 >= all * u128::from(LEAST_FREE)
    })
}

/// The first field is about the directory, and each other one about a name in it.
fn read_names(text: &[u8]) -> Option<(Details, Vec<Entry>)> {
    let mut fields = text.strip_suffix(&[0])?.split(|byte| *byte == 0);
    let about = str::from_utf8(fields.next()?).ok()?;
    let mut about = about.split(' ');
    let details = Details {
        mode: u32::from_str_radix(about.next()?, 8).ok()?,
        owner: about.next()?.parse().ok()?,
        group: about.next()?.parse().ok()?,
        changed: about.next()?.parse().ok()?,
    };
    let entry = |field: &[u8]| {
        let mut parts = field.splitn(3, |byte| *byte == b' ');
        let (kind, number, name) = (parts.next()?, parts.next()?, parts.next()?);
        Some(Entry {
            name: OsStr::from_bytes(name).to_os_string(),
            sort: match kind {
                b"d" => Sort::Directory,
                _ => Sort::Other,
            },
            number: str::from_utf8(number).ok()?.parse().ok()?,
        })
    };
    Some((details, fields.map(entry).collect::<Option<_>>()?))
}

/// What is in all directories below one, by their numbers.
#[derive(Default)]
pub struct Tree {
    pub entries: HashMap<u64, Vec<Entry>>,
    /// The number of the directory above, and the path from the top.
    pub places: HashMap<u64, (u64, PathBuf)>,
}

impl Tree {
    pub fn read(top: &Path) -> Result<Self> {
        use std::os::unix::fs::DirEntryExt;
        let data = fs::metadata(top).map_err(failed(top))?;
        let mut tree = Self::default();
        tree.places.insert(data.ino(), (0, PathBuf::new()));
        let mut waiting = vec![(data.ino(), PathBuf::new())];
        while let Some((number, path)) = waiting.pop() {
            let place = top.join(&path);
            let mut entries = Vec::new();
            let list = match fs::read_dir(&place) {
                // Somebody has removed it meanwhile.
                Err(err) if err.kind() == io::ErrorKind::NotFound && number != data.ino() => {
                    continue;
                }
                result => result.map_err(failed(&place))?,
            };
            for entry in list {
                let entry = entry.map_err(failed(&place))?;
                let is_dir = entry.file_type().map_err(failed(&place))?.is_dir();
                let (name, path) = (entry.file_name(), path.join(entry.file_name()));
                let place = top.join(&path);
                if is_dir && is_skipped(&place) {
                    continue;
                }
                if is_dir {
                    // Another volume can be there.
                    match look(&place)? {
                        Some(found) if found.dev() == data.dev() => {
                            tree.places.insert(entry.ino(), (number, path.clone()));
                            waiting.push((entry.ino(), path));
                        }
                        _ => continue,
                    }
                }
                entries.push(Entry {
                    name,
                    sort: if is_dir { Sort::Directory } else { Sort::Other },
                    number: entry.ino(),
                });
            }
            tree.entries.insert(number, entries);
        }
        Ok(tree)
    }
}
