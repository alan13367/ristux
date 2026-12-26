//! The files that a user has chosen for a program, which can see nothing else outside.
//!
//! The directory for them has a numbered one for each file. The programs can only read it, and see
//! it under the same path as everybody.
//!
//! - **What is opened** gets an empty file there, and the kernel shows the programs the real one in
//!   its place. So nothing is copied, and a directory works as well.
//! - **What is saved** goes into a directory that the programs can write. They often write another
//!   file first and rename it, and this way it does not matter how. Whenever a file with the right
//!   name is complete, it gets a second name where the user wants it, or is copied to another
//!   volume. The programs could make a link out of it, so links are never followed.

use std::{
    collections::HashMap,
    ffi::{CString, OsStr, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};

use ristux_programs::sandbox::{READ, Sandbox, WRITE};

pub struct Documents {
    directory: PathBuf,
    /// Where programs see everything anyway.
    shared: Option<PathBuf>,
    count: u32,
    sandboxes: HashMap<u32, Sandbox>,
    /// What is opened, by its volume and number.
    opened: HashMap<(u64, u64), PathBuf>,
    saves: HashMap<i32, Save>,
    watch: File,
}

/// Where something goes that a program saves.
pub struct Save {
    directory: File,
    name: OsString,
    target: PathBuf,
}

fn text(bytes: &OsStr) -> io::Result<CString> {
    CString::new(bytes.as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    match result {
        -1 => Err(io::Error::last_os_error()),
        result => Ok(result),
    }
}

/// Something that can be read when a file is complete.
#[cfg(target_os = "linux")]
fn watcher() -> io::Result<File> {
    // SAFETY: the new descriptor is ours.
    unsafe {
        let fd = check(libc::inotify_init1(libc::IN_CLOEXEC))?;
        Ok(File::from(OwnedFd::from_raw_fd(fd)))
    }
}

#[cfg(target_os = "linux")]
fn add_watch(watch: &File, directory: &Path) -> io::Result<i32> {
    let path = text(directory.as_os_str())?;
    let what = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO;
    // SAFETY: the path is a string that ends with a zero.
    check(unsafe { libc::inotify_add_watch(watch.as_raw_fd(), path.as_ptr(), what) })
}

/// Only the tests run elsewhere.
#[cfg(not(target_os = "linux"))]
fn watcher() -> io::Result<File> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(target_os = "linux"))]
fn add_watch(_: &File, _: &Path) -> io::Result<i32> {
    Err(io::ErrorKind::Unsupported.into())
}

impl Documents {
    /// Starts with an empty directory, because nothing can still use what was there.
    pub fn new(directory: PathBuf, shared: Option<PathBuf>) -> io::Result<Self> {
        match fs::remove_dir_all(&directory) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        Ok(Self {
            directory: fs::canonicalize(directory)?,
            shared,
            count: 0,
            sandboxes: HashMap::new(),
            opened: HashMap::new(),
            saves: HashMap::new(),
            watch: watcher()?,
        })
    }

    /// For the thread that waits for news about what is saved.
    pub fn watch(&self) -> io::Result<File> {
        self.watch.try_clone()
    }

    pub fn add_sandbox(&mut self, number: u32, sandbox: Sandbox) {
        self.sandboxes.insert(number, sandbox);
    }

    pub fn remove_sandbox(&mut self, number: u32) {
        self.sandboxes.remove(&number);
    }

    fn is_shared(&self, path: &Path) -> bool {
        let shared = self.shared.as_ref();
        shared.is_some_and(|shared| path.starts_with(shared))
    }

    fn new_directory(&mut self) -> io::Result<PathBuf> {
        self.count += 1;
        let place = self.directory.join(self.count.to_string());
        fs::DirBuilder::new().mode(0o700).create(&place)?;
        Ok(place)
    }

    /// Does something with each sandbox. One of them has to work: that of a program that has just
    /// ended does not matter.
    fn for_each(&self, action: impl Fn(&Sandbox) -> io::Result<()>) -> io::Result<()> {
        let mut result = Err(io::Error::other("the program does not run here"));
        for sandbox in self.sandboxes.values() {
            match action(sandbox) {
                Ok(()) => result = Ok(()),
                Err(error) if result.is_err() => result = Err(error),
                Err(_) => {}
            }
        }
        result
    }

    /// Shows the programs a file or directory, and returns its path for them.
    pub fn open(&mut self, path: &Path) -> io::Result<PathBuf> {
        let path = fs::canonicalize(path)?;
        if self.is_shared(&path) {
            return Ok(path);
        }
        let info = fs::metadata(&path)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let key = (info.dev(), info.ino());
        let place = match self.opened.get(&key) {
            Some(place) if place.file_name() == Some(name) => place.clone(),
            _ => {
                let place = self.new_directory()?.join(name);
                if info.is_dir() {
                    fs::create_dir(&place)?;
                } else {
                    File::create_new(&place)?;
                }
                place
            }
        };
        self.for_each(|sandbox| {
            match sandbox.replace(&place, &path) {
                // It is there from the time before.
                Err(error) if error.raw_os_error() != Some(libc::EINVAL) => Err(error),
                _ => sandbox.allow(&path, READ, true),
            }
        })?;
        self.opened.insert(key, place.clone());
        Ok(place)
    }

    /// Prepares a place for a file that a program will save, and returns the path for it.
    pub fn save(&mut self, target: &Path) -> io::Result<PathBuf> {
        let name = target.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let above = fs::canonicalize(target.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let target = above.join(name);
        if self.is_shared(&target) {
            return Ok(target);
        }
        let place = self.new_directory()?;
        let mut options = OpenOptions::new();
        let options = options.read(true).custom_flags(libc::O_DIRECTORY);
        let directory = options.open(&place)?;
        self.for_each(|sandbox| sandbox.allow(&place, READ | WRITE, true))?;
        let watch = add_watch(&self.watch, &place)?;
        let save = Save {
            directory,
            name: name.into(),
            target,
        };
        self.saves.insert(watch, save);
        Ok(place.join(name))
    }

    /// What has to be kept when a file with this name is complete.
    pub fn save_for(&self, watch: i32, name: &OsStr) -> Option<Save> {
        let save = self.saves.get(&watch).filter(|save| save.name == name)?;
        Some(Save {
            directory: save.directory.try_clone().ok()?,
            name: save.name.clone(),
            target: save.target.clone(),
        })
    }
}

impl Save {
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// Gives the file its place outside. This can take a while on another volume.
    pub fn keep(&self) -> io::Result<()> {
        static COUNT: AtomicU32 = AtomicU32::new(0);

        let name = text(&self.name)?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        // SAFETY: the name is a string that ends with a zero, and the new descriptor is ours.
        let mut file = unsafe {
            let fd = check(libc::openat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                flags,
            ))?;
            File::from(OwnedFd::from_raw_fd(fd))
        };
        let info = file.metadata()?;
        if !info.is_file() {
            return Err(io::Error::other("it is not a file"));
        }
        let is_it = |path: &Path| {
            let other = fs::symlink_metadata(path);
            other.is_ok_and(|other| (other.dev(), other.ino()) == (info.dev(), info.ino()))
        };
        if is_it(&self.target) {
            // It already has this place, and was only changed.
            return Ok(());
        }
        let number = COUNT.fetch_add(1, Ordering::Relaxed);
        let new = format!(".saving-{}-{number}", std::process::id());
        let new = self.target.with_file_name(new);
        let place = text(new.as_os_str())?;
        // SAFETY: both names are strings that end with a zero.
        let linked = check(unsafe {
            let from = self.directory.as_raw_fd();
            libc::linkat(from, name.as_ptr(), libc::AT_FDCWD, place.as_ptr(), 0)
        });
        let result = match linked {
            Ok(_) if is_it(&new) => Ok(()),
            // Somebody was quick, and has put another file there.
            Ok(_) => Err(io::Error::other("it has changed")),
            Err(_) => {
                let mut options = OpenOptions::new();
                let copy = options
                    .write(true)
                    .create_new(true)
                    .mode(info.mode() & 0o777);
                copy.open(&new).and_then(|mut copy| {
                    io::copy(&mut file, &mut copy)?;
                    copy.sync_all()
                })
            }
        };
        let result = result.and_then(|()| fs::rename(&new, &self.target));
        if result.is_err() {
            let _ = fs::remove_file(&new);
        }
        result
    }
}

/// The watches and names in what the kernel says about files.
pub fn news(data: &[u8]) -> Vec<(i32, OsString)> {
    const HEAD: usize = 16;

    let mut news = Vec::new();
    let mut rest = data;
    while let Some(head) = rest.get(..HEAD) {
        let number = |at: usize| i32::from_ne_bytes([0, 1, 2, 3].map(|it| head[at + it]));
        let len = number(12) as usize;
        let Some(name) = rest.get(HEAD..HEAD + len) else {
            break;
        };
        let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
        news.push((number(0), OsStr::from_bytes(name).to_os_string()));
        rest = &rest[HEAD + len..];
    }
    news
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn saved_files_go_where_the_user_wants() {
        let root = std::env::temp_dir().join(format!("portal-{}", std::process::id()));
        let (inside, outside) = (root.join("in"), root.join("out"));
        fs::create_dir_all(&inside).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let save = Save {
            directory: File::open(&inside).unwrap(),
            name: "a.txt".into(),
            target: outside.join("mine.txt"),
        };
        assert!(save.keep().is_err());
        fs::write(inside.join("a.txt"), "one").unwrap();
        save.keep().unwrap();
        save.keep().unwrap();
        assert_eq!(fs::read(save.target()).unwrap(), b"one");
        // Another file under the same name.
        fs::write(inside.join("b"), "two").unwrap();
        fs::rename(inside.join("b"), inside.join("a.txt")).unwrap();
        save.keep().unwrap();
        assert_eq!(fs::read(save.target()).unwrap(), b"two");
        // Nothing gets out through a link.
        fs::write(root.join("secret"), "secret").unwrap();
        fs::remove_file(inside.join("a.txt")).unwrap();
        symlink(root.join("secret"), inside.join("a.txt")).unwrap();
        assert!(save.keep().is_err());
        assert_eq!(fs::read(save.target()).unwrap(), b"two");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn news_have_names() {
        let mut data = Vec::new();
        for (watch, name) in [(3, &b"a.txt\0\0\0"[..]), (4, b""), (5, b"b\0\0\0")] {
            for number in [watch, 8, 0, name.len() as i32] {
                data.extend_from_slice(&number.to_ne_bytes());
            }
            data.extend_from_slice(name);
        }
        let expected = [(3, "a.txt"), (4, ""), (5, "b")];
        assert_eq!(
            news(&data),
            expected.map(|(watch, name)| (watch, name.into()))
        );
        assert_eq!(news(&data[..data.len() - 1]).len(), 2);
    }
}
