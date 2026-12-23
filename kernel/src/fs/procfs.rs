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
const FILES: [&str; 7] = [
    "mounts", "cmdline", "meminfo", "netinfo", "stat", "uptime", "version",
];
/// A process has its directory at `pid * 16`, and its files after it.
const PROCESS_SPACE: Ino = 16;
const PROCESS_FILES: [&str; 2] = ["status", "cmdline"];

enum Node {
    Root,
    /// A link to the process that asks.
    Current,
    File(&'static str),
    Process(process::Pid),
    ProcessFile(process::Pid, &'static str),
}

fn node(ino: Ino) -> FsResult<Node> {
    let of_process = |ino: Ino| {
        let pid = ino / PROCESS_SPACE;
        if !process::process_exists(pid) {
            return None;
        }
        match ino % PROCESS_SPACE {
            0 => Some(Node::Process(pid)),
            index => PROCESS_FILES
                .get(index as usize - 1)
                .map(|name| Node::ProcessFile(pid, name)),
        }
    };
    match ino {
        ROOT => Some(Node::Root),
        SELF => Some(Node::Current),
        FIRST_FILE..PROCESS_SPACE => FILES
            .get((ino - FIRST_FILE) as usize)
            .map(|name| Node::File(name)),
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
        Node::Root => (NodeKind::Directory, 0o555),
        Node::Current => (NodeKind::Symlink, 0o777),
        Node::File(_) => (NodeKind::File, 0o444),
        Node::Process(pid) => {
            owner = process::owner(pid).ok_or(VfsError::NotFound)?;
            (NodeKind::Directory, 0o555)
        }
        Node::ProcessFile(pid, _) => {
            owner = process::owner(pid).ok_or(VfsError::NotFound)?;
            (NodeKind::File, 0o444)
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
        Node::Process(_) => Ok(match name {
            "." => Some(directory),
            ".." => Some(ROOT),
            _ => index(&PROCESS_FILES).map(|index| directory + 1 + index as Ino),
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
            for (index, name) in FILES.iter().enumerate() {
                entries.push(entry(name, FIRST_FILE + index as Ino, NodeKind::File));
            }
            let mut pid = 0;
            while let Some(next) = process::next_process_pid_after(pid) {
                pid = next;
                entries.push(entry(
                    &pid.to_string(),
                    pid * PROCESS_SPACE,
                    NodeKind::Directory,
                ));
            }
        }
        Node::Process(_) => {
            for (index, name) in PROCESS_FILES.iter().enumerate() {
                entries.push(entry(name, directory + 1 + index as Ino, NodeKind::File));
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

/// Whether a file lists the mounts, which only the file layer knows.
pub fn is_mounts(ino: Ino) -> bool {
    ino == MOUNTS
}

pub fn text(ino: Ino) -> FsResult<String> {
    match node(ino)? {
        Node::File(name) => Ok(file_text(name)),
        Node::ProcessFile(pid, name) => process_text(pid, name).ok_or(VfsError::NotFound),
        Node::Current => Err(VfsError::Invalid),
        Node::Root | Node::Process(_) => Err(VfsError::IsDirectory),
    }
}

fn file_text(name: &str) -> String {
    match name {
        "meminfo" => {
            let stats = crate::memory::stats();
            format!(
                "MemTotal: {} kB\nMemFree: {} kB\nHeapUsed: {} bytes\nHeapFree: {} bytes\n",
                stats.frames.total_frames * 4,
                stats.frames.free_frames * 4,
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
        "netinfo" => network_text(),
        "version" => String::from("ristux 0.1\n"),
        _ => String::new(),
    }
}

fn process_text(pid: process::Pid, name: &str) -> Option<String> {
    let (program, state, parent, exit_status) = process::get_process_info(pid)?;
    if name == "cmdline" {
        return Some(format!("{program}\0"));
    }
    let state = match state {
        process::ProcessState::Ready => "ready",
        process::ProcessState::Running => "running",
        process::ProcessState::Blocked(_) => "blocked",
        process::ProcessState::Stopped(_) => "stopped",
        process::ProcessState::Zombie(_) => "zombie",
    };
    let or_dash = |value: Option<String>| value.unwrap_or_else(|| String::from("-"));
    Some(format!(
        "pid: {}\nname: {}\nstate: {}\nparent: {}\nexit: {}\n",
        pid,
        program,
        state,
        or_dash(parent.map(|parent| parent.to_string())),
        or_dash(exit_status.map(|status| status.to_string()))
    ))
}

fn network_text() -> String {
    let ip = crate::net::local_ip();
    let mac = crate::net::local_mac();
    let stats = crate::net::stats();
    let dhcp = crate::net::dhcp_status();

    let subnet = crate::net::subnet_mask()
        .map(|m| format!("{}.{}.{}.{}", m.0[0], m.0[1], m.0[2], m.0[3]))
        .unwrap_or_else(|| String::from("none"));

    let gateway = crate::net::gateway()
        .map(|g| format!("{}.{}.{}.{}", g.0[0], g.0[1], g.0[2], g.0[3]))
        .unwrap_or_else(|| String::from("none"));

    let dns = crate::net::dns_server()
        .map(|d| format!("{}.{}.{}.{}", d.0[0], d.0[1], d.0[2], d.0[3]))
        .unwrap_or_else(|| String::from("none"));

    format!(
        "Interface: eth0\n\
         MAC Address: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n\
         IP Address: {}.{}.{}.{}\n\
         Subnet Mask: {}\n\
         Default Gateway: {}\n\
         DNS Server: {}\n\
         DHCP Status: {}\n\
         Rx Frames: {}\n\
         Tx Frames: {}\n\
         Arp Cache Entries: {}\n",
        mac.0[0],
        mac.0[1],
        mac.0[2],
        mac.0[3],
        mac.0[4],
        mac.0[5],
        ip.0[0],
        ip.0[1],
        ip.0[2],
        ip.0[3],
        subnet,
        gateway,
        dns,
        dhcp,
        stats.rx_frames,
        stats.tx_frames,
        stats.arp_entries
    )
}
