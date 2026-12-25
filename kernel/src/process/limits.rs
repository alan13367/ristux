//! What a process may use at most (`setrlimit`). Children inherit it.
//!
//! Some of these limit things that do not exist here, such as core dumps and locked
//! memory. They are kept, and nobody can exceed them.

use super::{
    MAX_FDS, Pid, Process, ProcessState, ProcessTable, current_credentials, current_pid,
    with_current, with_table,
};
use crate::{
    memory::{
        address_space::{MAX_STACK, MemoryLimits},
        frame_allocator::{self, FRAME_SIZE},
    },
    sched::{self, Event},
    security::Credentials,
    signal::Signal,
};

pub const UNLIMITED: u64 = u64::MAX;

const NANOS: u64 = 1_000_000_000;
const DEFAULT_FDS: u64 = 1024;
const DEFAULT_STACK: u64 = 16 * 1024 * 1024;
/// Of all memory, the part that the kernel stacks of one user's threads may take up.
const STACKS_PART: usize = 8;

/// The numbers are those of Linux.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum Resource {
    /// In seconds.
    CpuTime,
    FileSize,
    /// Memory that belongs to the process alone and can be changed.
    Data,
    Stack,
    CoreDump,
    ResidentMemory,
    /// Threads of the same user.
    Threads,
    Files,
    LockedMemory,
    AddressSpace,
    FileLocks,
    PendingSignals,
    MessageQueues,
    /// Up to which priority a user may go, from 1 for the lowest to 40.
    Nice,
    RealTimePriority,
    /// Of a real-time thread that does not sleep. Not supported.
    RealTimeTime,
}

impl Resource {
    const ALL: [Self; 16] = [
        Self::CpuTime,
        Self::FileSize,
        Self::Data,
        Self::Stack,
        Self::CoreDump,
        Self::ResidentMemory,
        Self::Threads,
        Self::Files,
        Self::LockedMemory,
        Self::AddressSpace,
        Self::FileLocks,
        Self::PendingSignals,
        Self::MessageQueues,
        Self::Nice,
        Self::RealTimePriority,
        Self::RealTimeTime,
    ];

    pub fn from_number(number: i32) -> Option<Self> {
        Self::ALL.get(usize::try_from(number).ok()?).copied()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limit {
    pub now: u64,
    /// Up to which the process may raise it.
    pub highest: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LimitError {
    NoSuchProcess,
    PermissionDenied,
    Invalid,
}

#[derive(Clone, Copy)]
pub(super) struct Limits([Limit; Resource::ALL.len()]);

impl Limits {
    /// For the first program.
    pub(super) fn new() -> Self {
        let threads = frame_allocator::stats().total_frames / STACKS_PART / sched::STACK_FRAMES;
        Self(Resource::ALL.map(|resource| {
            let (now, highest) = match resource {
                Resource::Files => (DEFAULT_FDS, MAX_FDS as u64),
                Resource::Stack => (DEFAULT_STACK, UNLIMITED),
                Resource::CoreDump => (0, UNLIMITED),
                Resource::Threads => (threads as u64, threads as u64),
                Resource::Nice | Resource::RealTimePriority => (0, 0),
                _ => (UNLIMITED, UNLIMITED),
            };
            Limit { now, highest }
        }))
    }

    pub(super) fn get(&self, resource: Resource) -> Limit {
        self.0[resource as usize]
    }

    /// When to look at the time of a new process, if it is limited: at once.
    pub(super) fn first_cpu_check(&self) -> Option<u64> {
        let Limit { now, highest } = self.get(Resource::CpuTime);
        (now.min(highest) != UNLIMITED).then_some(0)
    }

    pub(super) fn all(&self) -> impl Iterator<Item = (Resource, Limit)> {
        Resource::ALL.into_iter().zip(self.0)
    }

    /// The limits for its address space.
    pub(super) fn memory(&self) -> MemoryLimits {
        let bytes = |resource| usize::try_from(self.get(resource).now).unwrap_or(usize::MAX);
        MemoryLimits {
            all: bytes(Resource::AddressSpace),
            data: bytes(Resource::Data),
        }
    }

    /// How much address space the stack of a new program gets.
    pub(super) fn stack_len(&self) -> usize {
        const LEAST: usize = 256 * 1024;
        // As much as is possible must still work on a computer with little memory.
        let most = (frame_allocator::stats().total_frames / 2 * FRAME_SIZE).min(MAX_STACK);
        let wanted = usize::try_from(self.get(Resource::Stack).now).unwrap_or(usize::MAX);
        wanted.clamp(LEAST, most) & !(FRAME_SIZE - 1)
    }
}

impl Process {
    /// Whether another one may see and change the limits.
    fn lets_limit(&self, user: Credentials) -> bool {
        let own = self.credentials;
        user.euid == 0
            || [own.uid, own.euid, own.suid] == [user.uid; 3]
                && [own.gid, own.egid, own.sgid] == [user.gid; 3]
    }

    /// When to look at the time that it has used, if that is limited.
    fn next_cpu_check(&self, now: u64, used: u64) -> Option<u64> {
        let Limit { now: soft, highest } = self.limits.get(Resource::CpuTime);
        let limit = soft.min(highest);
        if matches!(self.state, ProcessState::Zombie(_)) {
            return None;
        }
        let until_limit =
            (limit != UNLIMITED).then(|| limit.saturating_mul(NANOS).saturating_sub(used));
        let left = until_limit
            .into_iter()
            .chain(self.time_until_cpu_alarm(used))
            .min()?;
        let running = self.threads.iter().filter(|thread| !thread.has_ended());
        let at_once = running.count().clamp(1, sched::cpu_count()) as u64;
        Some(now.saturating_add((left / at_once).max(NANOS / 500)))
    }
}

impl ProcessTable {
    /// Whether a user has as many threads as `process` may have.
    pub(super) fn has_too_many_threads(&self, process: &Process) -> bool {
        let limit = process.limits.get(Resource::Threads).now;
        let uid = process.credentials.uid;
        if limit == UNLIMITED || process.credentials.euid == 0 || uid == 0 {
            return false;
        }
        let processes = self.processes.iter();
        let threads = processes
            .filter(|other| other.credentials.uid == uid)
            .map(|other| other.threads.len() as u64);
        threads.sum::<u64>() >= limit
    }

    /// When the first process has to be looked at.
    pub(super) fn next_cpu_check(&self) -> Option<u64> {
        self.processes.iter().filter_map(|p| p.cpu_check).min()
    }

    /// Tells processes that have used all of their time on the CPU, and ends those that
    /// go on.
    pub(super) fn check_cpu_times(&mut self, now: u64) {
        for index in 0..self.processes.len() {
            let process = &mut self.processes[index];
            if process.cpu_check.is_none_or(|at| at > now) {
                continue;
            }
            let used = process.runtime();
            let limit = &mut process.limits.0[Resource::CpuTime as usize];
            let is_over = |limit: u64| limit != UNLIMITED && used >= limit.saturating_mul(NANOS);
            let signal = if is_over(limit.highest) {
                Some(Signal::Kill)
            } else if is_over(limit.now) {
                // The next warning comes after another second.
                limit.now += 1;
                Some(Signal::Xcpu)
            } else {
                None
            };
            let alarms = process.take_cpu_alarms(used);
            process.cpu_check = process.next_cpu_check(now, used);
            let pid = process.pid;
            for signal in alarms {
                self.post(pid, signal);
            }
            if let Some(signal) = signal {
                self.post(pid, signal);
            }
        }
    }
}

/// A limit of a process, or of the current one.
pub fn limit(pid: Option<Pid>, resource: Resource) -> Result<Limit, LimitError> {
    let user = current_credentials();
    let current = current_pid();
    with_table(|table| {
        let process = pid.or(current).and_then(|pid| table.get_visible(pid));
        let process = process.ok_or(LimitError::NoSuchProcess)?;
        if pid.is_some() && pid != current && !process.lets_limit(user) {
            return Err(LimitError::PermissionDenied);
        }
        Ok(process.limits.get(resource))
    })
}

/// Returns the old one.
pub fn set_limit(pid: Option<Pid>, resource: Resource, new: Limit) -> Result<Limit, LimitError> {
    let user = current_credentials();
    let current = current_pid();
    let is_supported = resource != Resource::RealTimeTime || new.now == UNLIMITED;
    if new.now > new.highest || !is_supported {
        return Err(LimitError::Invalid);
    }
    let (old, memory, limits) = with_table(|table| {
        let process = pid
            .or(current)
            .filter(|pid| table.get_visible(*pid).is_some())
            .and_then(|pid| table.get_mut(pid));
        let process = process.ok_or(LimitError::NoSuchProcess)?;
        let is_foreign = pid.is_some() && pid != current && !process.lets_limit(user);
        let old = process.limits.get(resource);
        let is_raised = new.highest > old.highest;
        let is_possible = resource != Resource::Files || new.highest <= MAX_FDS as u64;
        if is_foreign || is_raised && user.euid != 0 || !is_possible {
            return Err(LimitError::PermissionDenied);
        }
        process.limits.0[resource as usize] = new;
        if resource == Resource::CpuTime {
            // The thread that looks at it finds out when it has to do so again.
            process.cpu_check = Some(0);
        }
        Ok((old, process.memory.clone(), process.limits.memory()))
    })?;
    match resource {
        Resource::CpuTime => sched::notify(Event::Alarm),
        Resource::Data | Resource::AddressSpace => {
            if let Some(memory) = memory {
                memory.change(|space| space.limits = limits);
            }
        }
        _ => {}
    }
    Ok(old)
}

/// Up to which size the current process may write files.
pub fn file_size_limit() -> u64 {
    with_current(|process| process.limits.get(Resource::FileSize).now).unwrap_or(UNLIMITED)
}
