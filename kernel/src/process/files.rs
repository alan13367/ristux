//! Open files and the working directory of a process.
//!
//! Dropping the last handle of a file closes it, which takes the lock of the
//! file layer. So files leave the process table before they are dropped.

use alloc::vec::Vec;

use super::{Pid, Process, with_current, with_current_read, with_table};
use crate::{
    fs::{self, File, FsResult, Terminal, VfsError},
    security::{Credentials, sandbox::SandboxId},
};

/// The files that a process has open, sorted by descriptor number.
#[derive(Clone, Default)]
pub struct FileTable {
    descriptors: Vec<Descriptor>,
}

#[derive(Clone)]
pub(super) struct Descriptor {
    number: usize,
    pub(super) file: File,
    close_on_exec: bool,
}

/// What decides which file a path means and what may be done with it.
pub struct FileContext {
    /// If `/` is not the root of the whole tree.
    pub root: Option<File>,
    /// None at the root of the whole tree.
    pub cwd: Option<File>,
    pub credentials: Credentials,
    pub umask: u16,
    pub terminal: Option<Terminal>,
}

impl FileTable {
    pub fn len(&self) -> usize {
        self.descriptors.len()
    }

    pub fn try_clone(&self) -> Option<Self> {
        let mut descriptors = Vec::new();
        descriptors.try_reserve_exact(self.len()).ok()?;
        descriptors.extend(self.descriptors.iter().cloned());
        Some(Self { descriptors })
    }

    /// Where a number is, or where it belongs.
    fn position(&self, number: usize) -> Result<usize, usize> {
        self.descriptors
            .binary_search_by_key(&number, |descriptor| descriptor.number)
    }

    pub(super) fn get(&self, number: usize) -> FsResult<&Descriptor> {
        let index = self.position(number).map_err(|_| VfsError::BadFd)?;
        Ok(&self.descriptors[index])
    }

    /// The numbers up to here can be in use, as a multiple of 64.
    pub(super) fn slots(&self) -> usize {
        let last = self
            .descriptors
            .last()
            .map_or(0, |descriptor| descriptor.number);
        (last + 1).next_multiple_of(64)
    }

    fn get_mut(&mut self, number: usize) -> FsResult<&mut Descriptor> {
        let index = self.position(number).map_err(|_| VfsError::BadFd)?;
        Ok(&mut self.descriptors[index])
    }

    /// Adds a file with the lowest free number from `minimum` to `limit`.
    pub fn add(
        &mut self,
        file: File,
        close_on_exec: bool,
        minimum: usize,
        limit: usize,
    ) -> FsResult<usize> {
        let mut number = minimum;
        let mut index = self.position(minimum).unwrap_or_else(|index| index);
        while self
            .descriptors
            .get(index)
            .is_some_and(|descriptor| descriptor.number == number)
        {
            number += 1;
            index += 1;
        }
        if number >= limit {
            return Err(VfsError::TooManyOpenFiles);
        }
        self.descriptors
            .try_reserve(1)
            .map_err(|_| VfsError::OutOfMemory)?;
        self.descriptors.insert(
            index,
            Descriptor {
                number,
                file,
                close_on_exec,
            },
        );
        Ok(number)
    }

    /// Gives a file a certain number, and returns the file that had it.
    fn replace(
        &mut self,
        number: usize,
        file: File,
        close_on_exec: bool,
        limit: usize,
    ) -> FsResult<Option<File>> {
        if let Ok(old) = self.get_mut(number) {
            old.close_on_exec = close_on_exec;
            return Ok(Some(core::mem::replace(&mut old.file, file)));
        }
        if number >= limit {
            return Err(VfsError::BadFd);
        }
        self.add(file, close_on_exec, number, limit)?;
        Ok(None)
    }

    fn remove(&mut self, number: usize) -> FsResult<File> {
        let index = self.position(number).map_err(|_| VfsError::BadFd)?;
        Ok(self.descriptors.remove(index).file)
    }

    pub fn iter(&self) -> impl Iterator<Item = &File> {
        self.descriptors.iter().map(|descriptor| &descriptor.file)
    }

    /// Removes the files that a new program must not get.
    pub fn take_close_on_exec(&mut self) -> Self {
        let descriptors = core::mem::take(&mut self.descriptors);
        let (closed, kept) = descriptors
            .into_iter()
            .partition(|descriptor| descriptor.close_on_exec);
        self.descriptors = kept;
        Self {
            descriptors: closed,
        }
    }
}

fn change<T>(f: impl FnOnce(&mut Process) -> FsResult<T>) -> FsResult<T> {
    with_current(f).unwrap_or(Err(VfsError::BadFd))
}

pub fn file_context() -> FileContext {
    with_current_read(|process| FileContext {
        root: process.root.clone(),
        cwd: process.cwd.clone(),
        credentials: process.credentials,
        umask: process.umask,
        terminal: process.terminal,
    })
    .unwrap_or(FileContext {
        root: None,
        cwd: None,
        credentials: Credentials::root(),
        umask: 0o022,
        terminal: None,
    })
}

pub fn current_credentials() -> Credentials {
    file_context().credentials
}

/// The same as `current_credentials`, but may be called with the file system locked.
pub fn current_credentials_only() -> Credentials {
    with_current_read(|process| process.credentials).unwrap_or(Credentials::root())
}

/// The innermost sandbox of the current program. May be called with the file system locked.
pub fn current_sandbox() -> Option<SandboxId> {
    with_current_read(|process| process.credentials.sandbox).flatten()
}

pub fn set_root(directory: File) {
    let _old = with_current(|process| process.root.replace(directory));
}

pub fn set_cwd(directory: File) {
    let _old = with_current(|process| process.cwd.replace(directory));
}

pub fn file(number: usize) -> FsResult<File> {
    with_current_read(|process| Ok(process.files.get(number)?.file.clone()))
        .unwrap_or(Err(VfsError::BadFd))
}

pub fn has_file(pid: Pid, number: usize) -> bool {
    with_table(|table| {
        table
            .get(pid)
            .is_some_and(|process| process.files.get(number).is_ok())
    })
}

/// The numbers of all open files of a process.
pub fn file_numbers(pid: Pid) -> Vec<usize> {
    with_table(|table| {
        table.get(pid).map_or(Vec::new(), |process| {
            let descriptors = process.files.descriptors.iter();
            descriptors.map(|descriptor| descriptor.number).collect()
        })
    })
}

pub fn add_file(file: File, close_on_exec: bool) -> FsResult<usize> {
    add_file_from(0, file, close_on_exec)
}

pub fn add_file_from(minimum: usize, file: File, close_on_exec: bool) -> FsResult<usize> {
    let shared = file.clone();
    change(|process| {
        let limit = process.fd_limit();
        process.files.add(shared, close_on_exec, minimum, limit)
    })
}

/// Gives a file a certain number, and closes the file that had it.
pub fn replace_file(number: usize, file: File, close_on_exec: bool) -> FsResult<()> {
    let shared = file.clone();
    let old = change(|process| {
        let limit = process.fd_limit();
        process.files.replace(number, shared, close_on_exec, limit)
    })?;
    old.iter().for_each(release_records);
    Ok(())
}

pub fn close_file(number: usize) -> FsResult<()> {
    let closed = change(|process| process.files.remove(number))?;
    release_records(&closed);
    Ok(())
}

/// A process loses its locks in parts of a file with any descriptor that it closes, even
/// if it has others.
pub(super) fn release_records(closed: &File) {
    if let Some(pid) = super::current_pid()
        && closed.special().is_none()
    {
        fs::release_records(pid, Some(closed));
    }
}

pub fn close_on_exec(number: usize) -> FsResult<bool> {
    change(|process| Ok(process.files.get(number)?.close_on_exec))
}

pub fn set_close_on_exec(number: usize, close_on_exec: bool) -> FsResult<()> {
    change(|process| {
        process.files.get_mut(number)?.close_on_exec = close_on_exec;
        Ok(())
    })
}
