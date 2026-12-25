//! Tells when a file changes, also when it does not exist yet, or is replaced.

use std::{
    fs, io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    path::Path,
};

/// It can be read when something in the directory of the file has changed.
pub struct Watcher(OwnedFd);

#[cfg(target_os = "linux")]
impl Watcher {
    /// Watches one file. Editors and `Settings::save` replace it, so this watches its directory.
    pub fn new(path: &Path) -> io::Result<Self> {
        let directory = path.parent().unwrap_or(Path::new("/"));
        fs::create_dir_all(directory)?;
        Self::directory(directory)
    }

    /// Watches what is in a directory.
    pub fn directory(directory: &Path) -> io::Result<Self> {
        use std::os::{fd::FromRawFd, unix::ffi::OsStrExt};
        let name = std::ffi::CString::new(directory.as_os_str().as_bytes())?;
        const WHAT: u32 = libc::IN_CLOSE_WRITE
            | libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO;
        // SAFETY: the name ends with a zero, and the number is that of a new file.
        unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let watcher = Self(OwnedFd::from_raw_fd(fd));
            if libc::inotify_add_watch(fd, name.as_ptr(), WHAT) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(watcher)
        }
    }
}

/// Only the tests run elsewhere.
#[cfg(not(target_os = "linux"))]
impl Watcher {
    pub fn new(path: &Path) -> io::Result<Self> {
        fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))?;
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn directory(_: &Path) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl Watcher {
    /// Takes the news away, so that the next ones can be noticed.
    pub fn clear(&self) {
        use std::os::fd::AsRawFd;
        let mut bytes = [0u8; 4096];
        let fd = self.0.as_raw_fd();
        // SAFETY: the kernel writes at most as many bytes as there are.
        while unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) } > 0 {}
    }
}

impl AsFd for Watcher {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
