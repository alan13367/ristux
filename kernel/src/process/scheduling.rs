//! Finding threads for the scheduler's system calls, and the time on a CPU.

use alloc::{sync::Arc, vec::Vec};

use super::{Pid, Process, Resource, current_pid, with_current, with_table};
use crate::{
    sched::{self, CpuTime, Thread},
    security::Credentials,
};

/// Which threads `setpriority` means.
#[derive(Clone, Copy)]
pub enum ThreadSelector {
    Thread(Pid),
    ProcessGroup(Pid),
    User(u32),
}

/// A thread that a program wants to look at or change.
pub struct FoundThread {
    pub handle: Arc<Thread>,
    /// Whether the caller belongs to the same user, or is root.
    pub is_own: bool,
    /// The best nice value that its limit allows, as 20 minus the value.
    pub best_nice: u64,
    /// The highest real-time priority that its limit allows.
    pub best_priority: u64,
}

#[derive(Clone, Copy, Default)]
pub struct CpuTimes {
    pub own: CpuTime,
    /// Of children that have ended and were waited for.
    pub children: CpuTime,
}

impl Process {
    pub(super) fn time(&self) -> CpuTime {
        let running: CpuTime = self
            .threads
            .iter()
            .filter_map(|thread| thread.handle.as_deref())
            .map(sched::time_of)
            .sum();
        self.ended_time + running
    }

    pub(super) fn runtime(&self) -> u64 {
        self.time().total
    }

    /// What the parent adds to its own numbers.
    pub(super) fn total_time(&self) -> CpuTime {
        self.time() + self.children_time
    }
}

/// The threads that exist and match. Nothing if there is no memory for the list.
pub fn find_threads(selector: ThreadSelector) -> Option<Vec<FoundThread>> {
    let caller: Credentials = with_current(|process| process.credentials.clone())?;
    let is_own = |process: &Process| {
        let owner = &process.credentials;
        caller.is_superuser() || [owner.uid, owner.euid].contains(&caller.euid)
    };
    with_table(|table| {
        let mut found = Vec::new();
        let visible = |process: &&Process| process.is_visible_in(caller.sandbox);
        for process in table.processes.iter().filter(visible) {
            for thread in &process.threads {
                let matches = match selector {
                    ThreadSelector::Thread(tid) => thread.tid == tid,
                    ThreadSelector::ProcessGroup(pgrp) => process.pgrp == pgrp,
                    ThreadSelector::User(uid) => process.credentials.uid == uid,
                };
                if let Some(handle) = thread.handle.as_ref().filter(|_| matches) {
                    found.try_reserve(1).ok()?;
                    found.push(FoundThread {
                        handle: Arc::clone(handle),
                        is_own: is_own(process),
                        best_nice: process.limits.get(Resource::Nice).now,
                        best_priority: process.limits.get(Resource::RealTimePriority).now,
                    });
                }
            }
        }
        Some(found)
    })
}

/// Of the current process.
/// How long a process has used CPUs, or a thread of the current one.
pub fn runtime_of(number: u64, is_thread: bool) -> Option<u64> {
    let own = current_pid()?;
    with_table(|table| {
        if !is_thread {
            return table.get_visible(number).map(Process::runtime);
        }
        let threads = &table.get(own)?.threads;
        let thread = threads.iter().find(|thread| thread.tid == number)?;
        thread.handle.as_deref().map(sched::runtime)
    })
}

pub fn cpu_times() -> CpuTimes {
    with_current(|process| CpuTimes {
        own: process.time(),
        children: process.children_time,
    })
    .unwrap_or_default()
}

pub fn current_group() -> Option<Pid> {
    current_pid()?;
    with_current(|process| process.pgrp)
}
