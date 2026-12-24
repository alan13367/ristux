//! `/proc`: what the kernel knows about itself and its processes, as text.

use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};

use super::node::{DirectoryEntry, FsResult, Ino, NodeInfo, NodeKind, VfsError, VolumeStats};
use crate::{process, security::FileMetadata};

const ROOT: Ino = 1;
const SELF: Ino = 2;
const MOUNTS: Ino = 3;
const FIRST_FILE: Ino = 3;
const FILES: [&str; 8] = [
    "mounts", "cmdline", "meminfo", "netinfo", "stat", "uptime", "version", "loadavg",
];
/// A process has its directory at `pid * 16`, and its files after it.
const PROCESS_SPACE: Ino = 16;
/// The directory about the network, and its files after it.
const NETWORK: Ino = 12;
const NETWORK_FILES: [&str; 2] = ["pnp", "sockets"];
const PROCESS_FILES: [&str; 4] = ["status", "cmdline", "mounts", "mountinfo"];
/// The place of the directory `fd` after the process.
const DESCRIPTORS: Ino = 15;
/// The links in it have the numbers `FIRST_DESCRIPTOR + pid * MOST_DESCRIPTORS + number`.
const FIRST_DESCRIPTOR: Ino = 1 << 60;
const MOST_DESCRIPTORS: Ino = 1 << 24;

enum Node {
    Root,
    /// A link to the process that asks.
    Current,
    Network,
    NetworkFile(&'static str),
    File(&'static str),
    Process(process::Pid),
    ProcessFile(process::Pid, &'static str),
    /// The directory with the open files of a process.
    Descriptors(process::Pid),
    Descriptor(process::Pid, usize),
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
            index => PROCESS_FILES
                .get(index as usize - 1)
                .map(|name| Node::ProcessFile(pid, name)),
        }
    };
    match ino {
        ROOT => Some(Node::Root),
        SELF => Some(Node::Current),
        NETWORK => Some(Node::Network),
        NETWORK..PROCESS_SPACE => NETWORK_FILES
            .get((ino - NETWORK) as usize - 1)
            .map(|name| Node::NetworkFile(name)),
        FIRST_FILE..NETWORK => FILES
            .get((ino - FIRST_FILE) as usize)
            .map(|name| Node::File(name)),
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
    let mut owner = (0, 0);
    let (kind, mode) = match node(ino)? {
        Node::Root | Node::Network => (NodeKind::Directory, 0o555),
        Node::Current => (NodeKind::Symlink, 0o777),
        Node::File(_) | Node::NetworkFile(_) => (NodeKind::File, 0o444),
        Node::Process(pid) => {
            owner = process::owner(pid).ok_or(VfsError::NotFound)?;
            (NodeKind::Directory, 0o555)
        }
        Node::ProcessFile(pid, _) => {
            owner = process::owner(pid).ok_or(VfsError::NotFound)?;
            (NodeKind::File, 0o444)
        }
        Node::Descriptors(pid) => {
            owner = process::owner(pid).ok_or(VfsError::NotFound)?;
            (NodeKind::Directory, 0o500)
        }
        Node::Descriptor(pid, _) => {
            owner = process::owner(pid).ok_or(VfsError::NotFound)?;
            (NodeKind::Symlink, 0o700)
        }
    };
    let now = crate::time::now_nanos();
    Ok(NodeInfo {
        ino,
        kind,
        metadata: FileMetadata::new(owner.0, owner.1, mode),
        // As on Linux: nobody knows it before the text is read.
        size: 0,
        links: if kind == NodeKind::Directory { 2 } else { 1 },
        sectors: 0,
        atime: now,
        mtime: now,
        ctime: now,
    })
}

pub fn lookup(directory: Ino, name: &str) -> FsResult<Option<Ino>> {
    let index = |names: &[&str]| names.iter().position(|other| *other == name);
    match node(directory)? {
        Node::Root => Ok(match name {
            "." | ".." => Some(ROOT),
            "self" => Some(SELF),
            "net" => Some(NETWORK),
            _ => match index(&FILES) {
                Some(index) => Some(FIRST_FILE + index as Ino),
                None => name
                    .parse()
                    .ok()
                    .filter(|pid: &process::Pid| pid.to_string() == name)
                    .filter(|pid| process::process_exists(*pid))
                    .map(|pid| pid * PROCESS_SPACE),
            },
        }),
        Node::Network => Ok(match name {
            "." => Some(directory),
            ".." => Some(ROOT),
            _ => index(&NETWORK_FILES).map(|index| directory + 1 + index as Ino),
        }),
        Node::Process(_) => Ok(match name {
            "." => Some(directory),
            ".." => Some(ROOT),
            "fd" => Some(directory + DESCRIPTORS),
            _ => index(&PROCESS_FILES).map(|index| directory + 1 + index as Ino),
        }),
        Node::Descriptors(pid) => Ok(match name {
            "." => Some(directory),
            ".." => Some(pid * PROCESS_SPACE),
            _ => name
                .parse()
                .ok()
                .filter(|number: &usize| number.to_string() == name)
                .filter(|number| process::has_file(pid, *number))
                .map(|number| descriptor(pid, number)),
        }),
        _ => Err(VfsError::NotDirectory),
    }
}

pub fn list(directory: Ino) -> FsResult<Vec<DirectoryEntry>> {
    let entry = |name: &str, ino, kind| DirectoryEntry {
        name: String::from(name),
        ino,
        kind,
    };
    let mut entries = Vec::new();
    match node(directory)? {
        Node::Root => {
            entries.push(entry("self", SELF, NodeKind::Symlink));
            entries.push(entry("net", NETWORK, NodeKind::Directory));
            for (index, name) in FILES.iter().enumerate() {
                entries.push(entry(name, FIRST_FILE + index as Ino, NodeKind::File));
            }
            let mut pid = 0;
            while let Some(next) = process::next_process_after(pid) {
                pid = next;
                entries.push(entry(
                    &pid.to_string(),
                    pid * PROCESS_SPACE,
                    NodeKind::Directory,
                ));
            }
        }
        Node::Network => {
            for (index, name) in NETWORK_FILES.iter().enumerate() {
                entries.push(entry(name, directory + 1 + index as Ino, NodeKind::File));
            }
        }
        Node::Process(_) => {
            entries.push(entry("fd", directory + DESCRIPTORS, NodeKind::Directory));
            for (index, name) in PROCESS_FILES.iter().enumerate() {
                entries.push(entry(name, directory + 1 + index as Ino, NodeKind::File));
            }
        }
        Node::Descriptors(pid) => {
            for number in process::file_numbers(pid) {
                let ino = descriptor(pid, number);
                entries.push(entry(&number.to_string(), ino, NodeKind::Symlink));
            }
        }
        _ => return Err(VfsError::NotDirectory),
    }
    Ok(entries)
}

pub fn read_link(ino: Ino) -> FsResult<Vec<u8>> {
    match node(ino)? {
        Node::Current => process::current_pid()
            .map(|pid| pid.to_string().into_bytes())
            .ok_or(VfsError::NotFound),
        _ => Err(VfsError::Invalid),
    }
}

fn descriptor(pid: process::Pid, number: usize) -> Ino {
    FIRST_DESCRIPTOR + pid * MOST_DESCRIPTORS + number as Ino
}

/// If this is a link in `/proc/self/fd`, the number of the open file. It leads to the file
/// itself, which need not have a name. Nobody can use the files of others.
pub fn open_file(ino: Ino) -> FsResult<Option<usize>> {
    if ino < FIRST_DESCRIPTOR {
        return Ok(None);
    }
    match node(ino)? {
        Node::Descriptor(pid, number) if Some(pid) == process::current_pid() => Ok(Some(number)),
        _ => Err(VfsError::PermissionDenied),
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
    if ino == MOUNTS {
        return Some(MountList::Short);
    }
    match node(ino).ok()? {
        Node::ProcessFile(_, "mounts") => Some(MountList::Short),
        Node::ProcessFile(_, "mountinfo") => Some(MountList::Full),
        _ => None,
    }
}

pub fn text(ino: Ino) -> FsResult<String> {
    match node(ino)? {
        Node::File(name) => Ok(file_text(name)),
        Node::NetworkFile("pnp") => Ok(crate::net::resolver_text()),
        Node::NetworkFile(_) => Ok(crate::net::sockets_text()),
        Node::ProcessFile(pid, name) => process_text(pid, name).ok_or(VfsError::NotFound),
        Node::Current | Node::Descriptor(..) => Err(VfsError::Invalid),
        Node::Root | Node::Network | Node::Process(_) | Node::Descriptors(_) => {
            Err(VfsError::IsDirectory)
        }
    }
}

fn file_text(name: &str) -> String {
    match name {
        "meminfo" => {
            let stats = crate::memory::stats();
            let kib = |pages: usize| pages * 4;
            // Files in memory make room when somebody needs it.
            let available = stats.frames.free_frames + stats.cache.pages - stats.cache.dirty;
            format!(
                "MemTotal: {} kB\nMemFree: {} kB\nMemAvailable: {} kB\nCached: {} kB\n\
                 Dirty: {} kB\nHeapUsed: {} bytes\nHeapFree: {} bytes\n",
                kib(stats.frames.total_frames),
                kib(stats.frames.free_frames),
                kib(available),
                kib(stats.cache.pages),
                kib(stats.cache.dirty),
                stats.heap.used_bytes,
                stats.heap.free_bytes
            )
        }
        "cmdline" => format!("{}\n", crate::boot_config::command_line().unwrap_or("")),
        "stat" => {
            let stats = process::stats();
            format!(
                "cpu  0 0 0 {}\nprocesses {}\nprocs_running {}\nfd_count {}\n",
                crate::time::monotonic_ticks(),
                stats.process_count,
                stats.process_count,
                stats.fd_count
            )
        }
        "uptime" => {
            let millis = crate::time::uptime_millis();
            format!("{}.{:02} 0.00\n", millis / 1000, millis % 1000 / 10)
        }
        "loadavg" => {
            let [short, medium, long] =
                crate::sched::loads().map(|load| format!("{}.{:02}", load / 100, load % 100));
            let threads = process::stats().thread_count;
            let last = process::last_id();
            format!(
                "{short} {medium} {long} {}/{threads} {last}\n",
                crate::sched::running()
            )
        }
        "netinfo" => crate::net::describe(),
        "version" => String::from("ristux 0.1\n"),
        _ => String::new(),
    }
}

fn process_text(pid: process::Pid, name: &str) -> Option<String> {
    let info = process::info(pid)?;
    if name == "cmdline" {
        return Some(format!("{}\0", info.name));
    }
    let or_dash = |value: Option<String>| value.unwrap_or_else(|| String::from("-"));
    Some(format!(
        "pid: {}\nname: {}\nstate: {}\nparent: {}\nexit: {}\nthreads: {}\nmemory: {} kB\n",
        pid,
        info.name,
        info.state,
        or_dash(info.parent.map(|parent| parent.to_string())),
        or_dash(info.exit_status.map(|status| status.to_string())),
        info.threads,
        process::resident_pages(pid) * 4
    ))
}
