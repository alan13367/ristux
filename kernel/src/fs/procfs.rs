//! `/proc`: what the kernel knows about itself and its processes, as text. The names and
//! the formats are those of Linux, because programs read them.

use alloc::{
    string::{String, ToString},
    vec::Vec,
};

mod process_files;
mod system_files;

use super::node::{DirectoryEntry, FsResult, Ino, NodeInfo, NodeKind, VfsError, VolumeStats};
use crate::{
    process::{self, OpenPlace, Pid},
    security::FileMetadata,
};
use process_files::ProcessFile;
use system_files::{ENTRIES, Entry};

const ROOT: Ino = 1;
const SELF: Ino = 2;
/// Then come those in `ENTRIES`.
const FIRST_ENTRY: Ino = 3;
/// A process has its directory at `pid * PROCESS_SPACE`, and its files after it.
const PROCESS_SPACE: Ino = 128;
/// The place of the directory `fd` after the process.
const DESCRIPTORS: Ino = PROCESS_SPACE - 1;
/// The links in it have the numbers `FIRST_DESCRIPTOR + pid * MOST_DESCRIPTORS + number`.
const FIRST_DESCRIPTOR: Ino = 1 << 60;
const MOST_DESCRIPTORS: Ino = 1 << 24;

const _: () = assert!(FIRST_ENTRY as usize + ENTRIES.len() <= PROCESS_SPACE as usize);

/// What a file or directory outside those of the processes contains.
enum Content {
    Directory,
    Text(fn() -> String),
    Mounts,
}

enum Node {
    Root,
    /// A link to the process that asks.
    Current,
    Entry(&'static Entry),
    Process(Pid),
    ProcessFile(Pid, &'static ProcessFile),
    /// The directory with the open files of a process.
    Descriptors(Pid),
    Descriptor(Pid, usize),
}

fn node(ino: Ino) -> FsResult<Node> {
    let of_process = |ino: Ino| {
        let pid = ino / PROCESS_SPACE;
        if !process::process_exists(pid) {
            return None;
        }
        match ino % PROCESS_SPACE {
            0 => Some(Node::Process(pid)),
            DESCRIPTORS => Some(Node::Descriptors(pid)),
            index => process_files::FILES
                .get(index as usize - 1)
                .map(|file| Node::ProcessFile(pid, file)),
        }
    };
    match ino {
        ROOT => Some(Node::Root),
        SELF => Some(Node::Current),
        FIRST_ENTRY..PROCESS_SPACE => ENTRIES.get((ino - FIRST_ENTRY) as usize).map(Node::Entry),
        FIRST_DESCRIPTOR.. => {
            let pid = (ino - FIRST_DESCRIPTOR) / MOST_DESCRIPTORS;
            let number = (ino % MOST_DESCRIPTORS) as usize;
            process::has_file(pid, number).then_some(Node::Descriptor(pid, number))
        }
        _ => of_process(ino),
    }
    .ok_or(VfsError::NotFound)
}

pub fn root() -> Ino {
    ROOT
}

pub fn stats() -> VolumeStats {
    VolumeStats {
        magic: 0x9fa0,
        block_size: 4096,
        blocks: 0,
        blocks_free: 0,
        files: 0,
        files_free: 0,
    }
}

pub fn info(ino: Ino) -> FsResult<NodeInfo> {
    let (kind, mode, pid) = match node(ino)? {
        Node::Root => (NodeKind::Directory, 0o555, None),
        Node::Current => (NodeKind::Symlink, 0o777, None),
        Node::Entry(entry) => match entry.content {
            Content::Directory => (NodeKind::Directory, 0o555, None),
            _ => (NodeKind::File, 0o444, None),
        },
        Node::Process(pid) => (NodeKind::Directory, 0o555, Some(pid)),
        Node::ProcessFile(pid, file) => (file.kind(), file.mode, Some(pid)),
        Node::Descriptors(pid) => (NodeKind::Directory, 0o500, Some(pid)),
        Node::Descriptor(pid, _) => (NodeKind::Symlink, 0o700, Some(pid)),
    };
    let (owner, group) = match pid {
        Some(pid) => process::owner(pid).ok_or(VfsError::NotFound)?,
        None => (0, 0),
    };
    // When the process or the system began. Programs would wonder about a time that comes
    // after the one that they asked for before.
    let started = pid.and_then(process::started).unwrap_or(0);
    let time = (crate::time::now_nanos() - crate::time::uptime_nanos()).saturating_add(started);
    Ok(NodeInfo {
        ino,
        kind,
        metadata: FileMetadata::new(owner, group, mode),
        // As on Linux: nobody knows it before the text is read.
        size: 0,
        links: if kind == NodeKind::Directory { 2 } else { 1 },
        sectors: 0,
        atime: time,
        mtime: time,
        ctime: time,
    })
}

/// The entries of a directory outside those of the processes.
fn entries_in(directory: Ino) -> impl Iterator<Item = (Ino, &'static Entry)> {
    let entries = (FIRST_ENTRY..).zip(ENTRIES);
    entries.filter(move |(_, entry)| entry.directory() == directory)
}

/// The number that a name stands for, if it is written as usual.
fn number<T: core::str::FromStr + ToString>(name: &str) -> Option<T> {
    name.parse()
        .ok()
        .filter(|number: &T| number.to_string() == name)
}

pub fn lookup(directory: Ino, name: &str) -> FsResult<Option<Ino>> {
    let entry = || {
        entries_in(directory)
            .find(|(_, entry)| entry.name == name)
            .map(|(ino, _)| ino)
    };
    match (node(directory)?, name) {
        (Node::Root, "." | "..") => Ok(Some(ROOT)),
        (Node::Root, "self") => Ok(Some(SELF)),
        (Node::Root, _) => Ok(entry().or_else(|| {
            number(name)
                .filter(|pid| process::process_exists(*pid))
                .map(|pid: Pid| pid * PROCESS_SPACE)
        })),
        (Node::Entry(own), _) if matches!(own.content, Content::Directory) => Ok(match name {
            "." => Some(directory),
            ".." => Some(own.directory()),
            _ => entry(),
        }),
        (Node::Process(_) | Node::Descriptors(_), ".") => Ok(Some(directory)),
        (Node::Process(_), "..") => Ok(Some(ROOT)),
        (Node::Process(_), "fd") => Ok(Some(directory + DESCRIPTORS)),
        (Node::Process(_), _) => {
            let index = process_files::FILES
                .iter()
                .position(|file| file.name == name);
            Ok(index.map(|index| directory + 1 + index as Ino))
        }
        (Node::Descriptors(pid), "..") => Ok(Some(pid * PROCESS_SPACE)),
        (Node::Descriptors(pid), _) => Ok(number(name)
            .filter(|number| process::has_file(pid, *number))
            .map(|number| descriptor(pid, number))),
        _ => Err(VfsError::NotDirectory),
    }
}

pub fn list(directory: Ino) -> FsResult<Vec<DirectoryEntry>> {
    let entry = |name: &str, ino, kind| DirectoryEntry {
        name: String::from(name),
        ino,
        kind,
    };
    let mut found = Vec::new();
    for (ino, own) in entries_in(directory) {
        let kind = match own.content {
            Content::Directory => NodeKind::Directory,
            _ => NodeKind::File,
        };
        found.push(entry(own.name, ino, kind));
    }
    match node(directory)? {
        Node::Root => {
            found.push(entry("self", SELF, NodeKind::Symlink));
            let mut pid = 0;
            while let Some(next) = process::next_process_after(pid) {
                pid = next;
                let ino = pid * PROCESS_SPACE;
                found.push(entry(&pid.to_string(), ino, NodeKind::Directory));
            }
        }
        Node::Entry(own) if matches!(own.content, Content::Directory) => {}
        Node::Process(_) => {
            found.push(entry("fd", directory + DESCRIPTORS, NodeKind::Directory));
            for (ino, file) in (directory + 1..).zip(process_files::FILES) {
                found.push(entry(file.name, ino, file.kind()));
            }
        }
        Node::Descriptors(pid) => {
            for number in process::file_numbers(pid) {
                let ino = descriptor(pid, number);
                found.push(entry(&number.to_string(), ino, NodeKind::Symlink));
            }
        }
        _ => return Err(VfsError::NotDirectory),
    }
    Ok(found)
}

/// Links that lead to a path. For others, see `open_place`.
pub fn read_link(ino: Ino) -> FsResult<Vec<u8>> {
    match node(ino)? {
        Node::Current => process::current_pid()
            .map(|pid| pid.to_string().into_bytes())
            .ok_or(VfsError::NotFound),
        Node::ProcessFile(pid, file) if file.is_program() => {
            if !process::may_examine(pid) {
                return Err(VfsError::PermissionDenied);
            }
            let path = process::program_path(pid).ok_or(VfsError::NotFound)?;
            Ok(path.as_bytes().to_vec())
        }
        _ => Err(VfsError::Invalid),
    }
}

fn descriptor(pid: Pid, number: usize) -> Ino {
    FIRST_DESCRIPTOR + pid * MOST_DESCRIPTORS + number as Ino
}

/// If this is a link to something that a process has open, what it is. That need not have
/// a name.
pub fn open_place(ino: Ino) -> FsResult<Option<OpenPlace>> {
    match node(ino)? {
        Node::Descriptor(pid, number) => Ok(Some(OpenPlace::Descriptor(pid, number))),
        Node::ProcessFile(pid, file) => Ok(file.open_place(pid)),
        _ => Ok(None),
    }
}

/// The ways to list the mounts, which only the file layer knows.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum MountList {
    /// As in `/etc/mtab`.
    Short,
    /// As in `/proc/self/mountinfo`.
    Full,
}

/// How a file lists the mounts, if it does.
pub fn mount_list(ino: Ino) -> Option<MountList> {
    match node(ino).ok()? {
        Node::Entry(entry) => matches!(entry.content, Content::Mounts).then_some(MountList::Short),
        Node::ProcessFile(_, file) => file.mount_list(),
        _ => None,
    }
}

/// The contents of a file. The caller must not hold the lock of the file system.
pub fn text(ino: Ino) -> FsResult<Vec<u8>> {
    match node(ino)? {
        Node::Entry(entry) => match entry.content {
            Content::Text(text) => Ok(text().into_bytes()),
            Content::Directory => Err(VfsError::IsDirectory),
            Content::Mounts => Err(VfsError::Invalid),
        },
        Node::ProcessFile(pid, file) => file.text(pid),
        Node::Current | Node::Descriptor(..) => Err(VfsError::Invalid),
        Node::Root | Node::Process(_) | Node::Descriptors(_) => Err(VfsError::IsDirectory),
    }
}
