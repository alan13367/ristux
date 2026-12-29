//! What `/proc` says about a process.

use alloc::{string::String, sync::Arc, vec::Vec};

use super::{
    ExitReason, Limits, Pid, Process, ProcessState, ThreadEntry, current_credentials,
    with_current_thread, with_table,
};
use crate::{
    fs::{File, FsResult, Terminal, VfsError},
    memory::address_space::{Mapping, Sizes},
    process::{Memory, limits::Resource},
    sched::{self, CpuTime, Parameters},
    security::Credentials,
};

/// A process, or one of its threads.
#[derive(Clone, Copy)]
pub struct Task {
    pub pid: Pid,
    pub thread: Option<Pid>,
}

impl From<Pid> for Task {
    fn from(pid: Pid) -> Self {
        Self { pid, thread: None }
    }
}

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
    pub time: CpuTime,
    pub children_time: CpuTime,
    pub parameters: Parameters,
    /// The CPU that it ran on last, and those that it may use, as bits.
    pub cpu: usize,
    pub allowed_cpus: u64,
    /// The mode of its first thread, and how many it has.
    pub filters: (u8, usize),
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

pub fn report(task: Task) -> Option<Report> {
    with_table(|table| table.get(task.pid)?.report(task.thread))
}

/// The process that has a thread, which has to run.
pub fn process_of(thread: Pid) -> Option<Pid> {
    with_table(|table| {
        let mut processes = table.processes.iter();
        let process = processes.find(|process| process.live_thread(thread).is_some())?;
        Some(process.pid)
    })
}

/// The numbers of the threads of a process. One that has ended still has the first.
pub fn thread_numbers(pid: Pid) -> Vec<Pid> {
    with_table(|table| {
        let threads = table.get(pid).map(|process| process.threads.iter());
        let threads = threads.into_iter().flatten();
        threads.map(|thread| thread.tid).collect()
    })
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

/// The same, each with the pages that are in memory, and those of them that were changed.
pub fn used_mappings(pid: Pid) -> Option<Vec<(Mapping, usize, usize)>> {
    let memory = with_table(|table| table.get(pid)?.memory.clone())?;
    let mappings = memory.mappings().into_iter();
    let with_use = |mapping: Mapping| {
        let (present, changed) = memory.used_pages(mapping.range.clone());
        (mapping, present, changed)
    };
    Some(mappings.map(with_use).collect())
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
                    && (!process.is_private || super::current_pid() == Some(pid))
            })
        })
}

/// What a process has open under a number, or nothing if there is no such process for the current one.
pub fn opened(pid: Pid, number: usize) -> Option<FsResult<File>> {
    with_table(|table| table.get_visible(pid).is_some()).then(|| {
        match OpenPlace::Descriptor(pid, number).file() {
            Ok(Some(file)) => Ok(file),
            Err(VfsError::PermissionDenied) => Err(VfsError::PermissionDenied),
            _ => Err(VfsError::BadFd),
        }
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
    fn live_thread(&self, tid: Pid) -> Option<&ThreadEntry> {
        self.threads.iter().find(|thread| thread.tid == tid)
    }

    /// What is different for each thread is that of the first one, unless `thread` names another.
    fn report(&self, thread: Option<Pid>) -> Option<Report> {
        let only = match thread {
            Some(tid) => Some(self.live_thread(tid)?),
            None => None,
        };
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
            _ => {
                let own = only.and_then(|entry| entry.handle.as_ref());
                let is_asleep = match own {
                    Some(thread) => thread.is_asleep(),
                    None => threads().all(|thread| thread.is_asleep()),
                };
                let state = if is_asleep {
                    State::Sleeping
                } else {
                    State::Running
                };
                (state, 0)
            }
        };
        let entry = only.or(self.threads.first());
        let first = match only {
            Some(entry) => entry.handle.as_ref(),
            None => threads().next(),
        };
        let (ignored, caught) = self.actions.sets();
        let name = only.and_then(|entry| entry.name.as_ref());
        Some(Report {
            name: name.unwrap_or(&self.name).clone(),
            state,
            parent: self.parent,
            group: self.pgrp,
            session: self.sid,
            terminal: self.terminal,
            credentials: self.credentials.clone(),
            umask: self.umask,
            threads: threads().count(),
            started: self.started,
            time: match only {
                Some(entry) => entry
                    .handle
                    .as_deref()
                    .map(sched::time_of)
                    .unwrap_or_default(),
                None => self.time(),
            },
            children_time: self.children_time,
            parameters: first.map_or(Parameters::DEFAULT, sched::parameters),
            cpu: first.map_or(0, |thread| thread.last_cpu()),
            allowed_cpus: first.map_or(0, |thread| sched::allowed_cpus(thread)),
            filters: first.map_or((0, 0), |thread| super::filter_mode(thread)),
            pending: entry.map_or(0, |entry| entry.pending.set()),
            shared_pending: self.pending.set(),
            blocked: entry.map_or(0, |entry| entry.mask >> 1),
            ignored,
            caught,
            file_slots: self.files.slots(),
            wait_status,
            memory: self.memory.clone(),
        })
    }
}

/// The name of the current thread.
pub fn name() -> Option<String> {
    with_current_thread(|process, index| {
        let own = process.threads[index].name.as_ref();
        own.unwrap_or(&process.name).clone()
    })
}

/// Names the current thread, and with the first one the process.
pub fn set_name(name: &str) {
    let _ = with_current_thread(|process, index| {
        let name = String::from(name);
        if process.threads[index].tid == process.pid {
            process.name = name;
        } else {
            process.threads[index].name = Some(name);
        }
    });
}

/// All open files, and the users of the programs that have them.
fn all_files() -> Vec<(File, u32)> {
    with_table(|table| {
        let processes = table.processes.iter();
        processes
            .flat_map(|process| {
                let user = process.credentials.euid;
                process.files.iter().map(move |file| (file.clone(), user))
            })
            .collect()
    })
}

/// All sockets for programs of the same computer that are open, with their numbers as files.
pub fn open_unix_sockets() -> Vec<(Arc<crate::net::unix::Socket>, u64)> {
    let mut found = Vec::new();
    for (file, _) in &all_files() {
        if let Some(crate::fs::special::Special::Unix(socket)) = file.special()
            && let Some(number) = file.number()
        {
            found.push((Arc::clone(socket), number));
        }
    }
    // Several programs can have the same one.
    found.sort_by_key(|(_, number)| *number);
    found.dedup_by_key(|(_, number)| *number);
    found
}

/// All sockets of the network that programs have open, their numbers as files, and the
/// users of these programs.
pub fn open_sockets() -> Vec<(Arc<crate::net::socket::Socket>, u64, u32)> {
    let files = all_files();
    let sockets = files.iter();
    sockets
        .filter_map(|(file, user)| Some((file.internet_socket()?, file.number()?, *user)))
        .collect()
}
