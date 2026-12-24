//! What `/proc` says about a process.

use alloc::{string::String, sync::Arc, vec::Vec};

use super::{ExitReason, Limits, Pid, Process, ProcessState, current_credentials, with_table};
use crate::{
    fs::{File, FsResult, Terminal, VfsError},
    memory::address_space::{Mapping, Sizes},
    process::{Memory, limits::Resource},
    sched::{self, Parameters},
    security::Credentials,
};

pub struct Report {
    pub name: String,
    pub state: State,
    pub parent: Option<Pid>,
    pub group: Pid,
    pub session: Pid,
    pub terminal: Option<Terminal>,
    pub credentials: Credentials,
    pub umask: u16,
    pub threads: usize,
    /// Nanoseconds after the start of the system.
    pub started: u64,
    /// Nanoseconds on a CPU, of itself and of children that it waited for.
    pub runtime: u64,
    pub children_runtime: u64,
    pub parameters: Parameters,
    /// The CPU that it ran on last, and those that it may use, as bits.
    pub cpu: usize,
    pub allowed_cpus: u64,
    /// Sets of signals. The first bit is that of signal 1.
    pub pending: u64,
    pub shared_pending: u64,
    pub blocked: u64,
    pub ignored: u64,
    pub caught: u64,
    pub file_slots: usize,
    /// As `wait` gives it, once it has ended.
    pub wait_status: u32,
    memory: Option<Arc<Memory>>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum State {
    Running,
    Sleeping,
    Stopped,
    Zombie,
}

impl Report {
    /// Takes the lock of the address space, so the caller must not hold any that comes later.
    pub fn sizes(&self) -> Sizes {
        self.memory
            .as_ref()
            .map_or(Sizes::default(), |memory| memory.sizes())
    }
}

pub fn report(pid: Pid) -> Option<Report> {
    with_table(|table| table.get(pid).map(Process::report))
}

/// When it began, in nanoseconds after the start of the system.
pub fn started(pid: Pid) -> Option<u64> {
    with_table(|table| Some(table.get(pid)?.started))
}

/// The regions of its memory. Nothing while it ends.
pub fn mappings(pid: Pid) -> Option<Vec<Mapping>> {
    let memory = with_table(|table| table.get(pid)?.memory.clone())?;
    Some(memory.mappings())
}

/// The arguments of its program, each with a zero at the end.
pub fn arguments(pid: Pid) -> Option<Arc<[u8]>> {
    with_table(|table| Some(Arc::clone(&table.get(pid)?.program.arguments)))
}

/// The environment with which its program started, in the same form.
pub fn environment(pid: Pid) -> Option<Arc<[u8]>> {
    with_table(|table| Some(Arc::clone(&table.get(pid)?.program.environment)))
}

/// The path of its program.
pub fn program_path(pid: Pid) -> Option<Arc<str>> {
    with_table(|table| Some(Arc::clone(&table.get(pid)?.program.path)))
}

/// The name, the unit, and the present and highest value of all limits.
pub fn limit_values(pid: Pid) -> Option<Vec<(Resource, super::Limit)>> {
    let limits: Limits = with_table(|table| Some(table.get(pid)?.limits))?;
    Some(limits.all().collect())
}

/// Something open that belongs to a process, and that `/proc` has a link to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenPlace {
    Descriptor(Pid, usize),
    Directory(Pid),
    Root(Pid),
}

/// Whether the current program may look into another one.
pub fn may_examine(pid: Pid) -> bool {
    let own = current_credentials();
    own.is_superuser()
        || with_table(|table| {
            table.get(pid).is_some_and(|process| {
                let other = &process.credentials;
                [other.uid, other.euid, other.suid] == [own.uid; 3]
            })
        })
}

impl OpenPlace {
    /// Calls `f` with the file, or with nothing for the root of the system. This takes the
    /// lock of the process table, so `f` must not drop files.
    pub fn with_file<T>(self, f: impl FnOnce(Option<&File>) -> T) -> FsResult<T> {
        let (Self::Descriptor(pid, _) | Self::Directory(pid) | Self::Root(pid)) = self;
        if !may_examine(pid) {
            return Err(VfsError::PermissionDenied);
        }
        with_table(|table| {
            let process = table.get(pid).ok_or(VfsError::NotFound)?;
            let file = match self {
                Self::Descriptor(_, number) => {
                    let descriptor = process.files.get(number);
                    Some(&descriptor.map_err(|_| VfsError::NotFound)?.file)
                }
                Self::Directory(_) => process.cwd.as_ref(),
                Self::Root(_) => process.root.as_ref(),
            };
            Ok(f(file))
        })
    }

    /// The open file, or nothing for the root of the system.
    pub fn file(self) -> FsResult<Option<File>> {
        self.with_file(|file| file.cloned())
    }
}

impl Process {
    fn report(&self) -> Report {
        let threads = || {
            let threads = self.threads.iter();
            threads.filter_map(|thread| thread.handle.as_ref())
        };
        let (state, wait_status) = match self.state {
            ProcessState::Zombie(ExitReason::Exited(status)) => {
                (State::Zombie, (status as u32 & 0xff) << 8)
            }
            ProcessState::Zombie(ExitReason::Signaled(signal)) => {
                (State::Zombie, u32::from(signal))
            }
            ProcessState::Stopped(_) => (State::Stopped, 0),
            _ if threads().all(|thread| thread.is_asleep()) => (State::Sleeping, 0),
            _ => (State::Running, 0),
        };
        let first = threads().next();
        let entry = self.threads.first();
        let (ignored, caught) = self.actions.sets();
        Report {
            name: self.name.clone(),
            state,
            parent: self.parent,
            group: self.pgrp,
            session: self.sid,
            terminal: self.terminal,
            credentials: self.credentials.clone(),
            umask: self.umask,
            threads: threads().count(),
            started: self.started,
            runtime: self.runtime(),
            children_runtime: self.children_runtime,
            parameters: first.map_or(Parameters::DEFAULT, sched::parameters),
            cpu: first.map_or(0, |thread| thread.last_cpu()),
            allowed_cpus: first.map_or(0, |thread| sched::allowed_cpus(thread)),
            pending: entry.map_or(0, |entry| entry.pending.set()),
            shared_pending: self.pending.set(),
            blocked: entry.map_or(0, |entry| entry.mask >> 1),
            ignored,
            caught,
            file_slots: self.files.slots(),
            wait_status,
            memory: self.memory.clone(),
        }
    }
}

/// The name of the current process.
pub fn name() -> Option<String> {
    super::with_current(|process| process.name.clone())
}

/// Names the current process, if its first thread asks. Others have no names of their own.
pub fn set_name(name: &str) {
    if super::current_tid() == super::current_pid() {
        super::with_current(|process| process.name = String::from(name));
    }
}

/// All sockets of the network that programs have open, their numbers as files, and the
/// users of these programs.
pub fn open_sockets() -> Vec<(Arc<crate::net::socket::Socket>, u64, u32)> {
    let files: Vec<(File, u32)> = with_table(|table| {
        let processes = table.processes.iter();
        processes
            .flat_map(|process| {
                let user = process.credentials.euid;
                process.files.iter().map(move |file| (file.clone(), user))
            })
            .collect()
    });
    let sockets = files.iter();
    sockets
        .filter_map(|(file, user)| Some((file.internet_socket()?, file.number()?, *user)))
        .collect()
}
