//! Sandboxes: a process with everything that it starts, and what these may do.
//!
//! Whoever creates one has it as an open file, and sets it up from outside. Everything is
//! over when nobody has that file any more. What it may use is in `security::sandbox`,
//! and which files it sees in `fs`.
//!
//! A group is the same without any rules: it only counts, limits, and ends its programs. Root
//! makes them, for services. They are always around sandboxes, and never inside of one.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use super::{
    Process, ProcessState, ProcessTable, current_credentials, record, with_current, with_table,
};
use crate::{
    fs::{self, File, PollReady, special::new_id},
    sched::{self, Event},
    security::sandbox::{DEEPEST, Place, SandboxId, UNLIMITED},
    signal::Signal,
    sync::spinlock::SpinLock,
};

pub struct Sandbox {
    id: SandboxId,
    is_group: bool,
    /// Also keeps that one from going.
    outer: Option<Arc<Sandbox>>,
    /// For the event that tells about its end.
    event: usize,
    is_entered: AtomicBool,
    /// No process or thread can be added.
    is_over: AtomicBool,
    thread_limit: AtomicU64,
    /// On which CPUs its threads may run, as bits.
    cpus: AtomicU64,
    most_threads: AtomicU64,
    /// Nanoseconds on a CPU of the processes that have ended.
    ended_runtime: AtomicU64,
    pub(super) record: record::Slot,
    /// What is `/` for the programs, if it is not the same as outside.
    root: SpinLock<Option<File>>,
}

/// What a program has open that created a sandbox.
pub struct Holder(Arc<Sandbox>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SandboxError {
    /// There are as many as the kernel can have, or too many inside of each other.
    TooMany,
    /// Only root makes groups, and not in a sandbox.
    NotRoot,
    /// Groups have no rules.
    IsGroup,
    /// Only a program directly outside may do this.
    NotOutside,
    IsOver,
    /// No thread fits in any more.
    IsFull,
    /// Somebody records it already.
    HasRecord,
}

/// How much its programs use, in bytes, threads, and nanoseconds.
#[derive(Clone, Copy, Default)]
pub struct SandboxUsage {
    pub threads: u64,
    pub most_threads: u64,
    pub memory: u64,
    pub most_memory: u64,
    pub disk: u64,
    pub runtime: u64,
}

impl Sandbox {
    /// This one and those around it.
    pub(super) fn chain(&self) -> impl Iterator<Item = &Self> {
        core::iter::successors(Some(self), |inner| inner.outer.as_deref())
    }

    /// The innermost one with rules.
    fn fence(&self) -> Option<SandboxId> {
        self.chain()
            .find(|level| !level.is_group)
            .map(|level| level.id)
    }

    /// Those of these CPUs that a thread inside may use, or all that it may use if there are none.
    fn limited(&self, cpus: u64) -> u64 {
        let allowed = self.allowed_cpus();
        match cpus & allowed & sched::online_cpus() {
            0 => allowed,
            both => both,
        }
    }

    /// The CPUs that this one and those around it allow.
    fn allowed_cpus(&self) -> u64 {
        let levels = self.chain().map(|level| level.cpus.load(Relaxed));
        levels.fold(u64::MAX, |all, cpus| all & cpus)
    }
}

/// Takes the lock of the file system, so it must not be dropped under a lock.
impl Drop for Sandbox {
    fn drop(&mut self) {
        if !self.is_group {
            fs::remove_fence(self.id);
        }
        self.id.free();
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        self.end();
    }
}

impl Holder {
    /// A sandbox or a group inside that of the current program.
    pub fn new(is_group: bool) -> Result<Self, SandboxError> {
        // Its programs can be setuid, so nobody else may end or limit them.
        if is_group && !current_credentials().may_administer() {
            return Err(SandboxError::NotRoot);
        }
        let outer = with_current(|process| process.sandbox.clone()).flatten();
        let depth = outer.as_ref().map_or(0, |outer| {
            let same = outer.chain().filter(|level| level.is_group == is_group);
            same.count()
        });
        if depth >= DEEPEST {
            return Err(SandboxError::TooMany);
        }
        let outer_id = outer.as_ref().map(|outer| outer.id);
        let id = SandboxId::new(outer_id, is_group).ok_or(SandboxError::TooMany)?;
        if !is_group {
            fs::add_fence(id, outer.as_ref().and_then(|outer| outer.fence()));
        }
        Ok(Self(Arc::new(Sandbox {
            id,
            is_group,
            outer,
            event: new_id(),
            is_entered: AtomicBool::new(false),
            is_over: AtomicBool::new(false),
            thread_limit: AtomicU64::new(UNLIMITED),
            cpus: AtomicU64::new(u64::MAX),
            most_threads: AtomicU64::new(0),
            ended_runtime: AtomicU64::new(0),
            record: record::Slot::new(None),
            root: SpinLock::new(None),
        })))
    }

    /// Its number, for a program that is directly outside. Others must not change it.
    pub fn id(&self) -> Result<SandboxId, SandboxError> {
        let own = with_current(|process| Some(process.sandbox.as_ref()?.id)).flatten();
        if own == self.0.outer.as_ref().map(|outer| outer.id) {
            Ok(self.0.id)
        } else {
            Err(SandboxError::NotOutside)
        }
    }

    /// The same for what gives it rules.
    pub fn fence(&self) -> Result<SandboxId, SandboxError> {
        if self.0.is_group {
            return Err(SandboxError::IsGroup);
        }
        self.id()
    }

    pub(super) fn sandbox(&self) -> Arc<Sandbox> {
        Arc::clone(&self.0)
    }

    pub fn set_thread_limit(&self, limit: u64) {
        self.0.thread_limit.store(limit, Relaxed);
    }

    /// Sets the CPUs for those who enter from now on. Returns whether one of them is online, and
    /// allowed for the sandboxes around this one.
    pub fn set_cpus(&self, cpus: u64) -> bool {
        let outer = self.0.outer.as_ref();
        let outer = outer.map_or(u64::MAX, |outer| outer.allowed_cpus());
        let is_possible = cpus & outer & sched::online_cpus() != 0;
        if is_possible {
            self.0.cpus.store(cpus, Relaxed);
        }
        is_possible
    }

    /// Gives those who enter from now on another root.
    pub fn set_root(&self, directory: File) {
        let _old = self.0.root.lock().replace(directory);
    }

    /// Puts the current process inside, from where there is no way back.
    pub fn enter(&self) -> Result<(), SandboxError> {
        let id = self.id()?;
        let pid = super::current_pid().ok_or(SandboxError::NotOutside)?;
        let (old, threads) = with_table(|table| {
            let count = table.get(pid).map_or(0, |process| process.threads.len());
            table.check_room(&self.0, count as u64)?;
            self.0.is_entered.store(true, Relaxed);
            let process = table.get_mut(pid).ok_or(SandboxError::NotOutside)?;
            process.credentials.sandbox = self.0.fence();
            let threads = process.threads.iter().filter_map(|it| it.handle.clone());
            let threads: Vec<_> = threads.collect();
            // A setuid program could still have the rights of its owner.
            Ok((process.sandbox.replace(Arc::clone(&self.0)), threads))
        })?;
        drop(old);
        for thread in threads {
            sched::set_allowed_cpus(&thread, self.0.limited(sched::allowed_cpus(&thread)));
        }
        if let Some(memory) = sched::current().and_then(sched::Thread::memory) {
            memory.join(id.place());
        }
        let root = self.0.root.lock().clone();
        if let Some(root) = root {
            super::set_root(root.clone());
            super::set_cwd(root);
        }
        Ok(())
    }

    /// Ends all processes inside.
    pub fn end(&self) {
        with_table(|table| {
            self.0.is_over.store(true, Relaxed);
            let members = table.processes.iter().filter(|p| p.is_in(self.0.id));
            let members: Vec<_> = members.map(|process| process.pid).collect();
            for pid in members {
                table.post(pid, Signal::Kill);
            }
        });
        sched::notify(self.event());
        self.0.notify_record();
    }

    /// Gives a signal to all processes inside, also to those that are just being made.
    pub fn signal(&self, signal: Signal) {
        with_table(|table| {
            let members: Vec<_> = table.living_in(self.0.id).map(|it| it.pid).collect();
            for pid in members {
                table.post(pid, signal);
            }
        });
    }

    /// The numbers of all processes inside.
    pub fn members(&self) -> Vec<super::Pid> {
        with_table(|table| table.living_in(self.0.id).map(|it| it.pid).collect())
    }

    pub fn event(&self) -> Event {
        Event::Special(self.0.event)
    }

    /// Readable when all processes that were inside have ended.
    pub fn poll(&self) -> PollReady {
        PollReady {
            read: has_ended(&self.0),
            ..PollReady::default()
        }
    }

    pub fn usage(&self) -> SandboxUsage {
        let sizes = self.0.id.usage();
        let (threads, running) = with_table(|table| {
            let members = table.living_in(self.0.id);
            members.fold((0, 0), |(threads, runtime), process| {
                let count = process.threads.len() as u64;
                (threads + count, runtime + process.runtime())
            })
        });
        SandboxUsage {
            threads,
            most_threads: self.0.most_threads.load(Relaxed),
            memory: sizes.memory,
            most_memory: sizes.most_memory,
            disk: sizes.disk,
            runtime: running + self.0.ended_runtime.load(Relaxed),
        }
    }
}

/// Where the memory of the current process counts.
pub(super) fn current_place() -> Place {
    let place = with_current(|process| Some(process.sandbox.as_ref()?.id.place()));
    place.flatten().unwrap_or(0)
}

/// The CPUs that the sandbox of a process allows, as bits.
pub fn sandbox_cpus(pid: super::Pid) -> u64 {
    let sandbox = with_table(|table| table.get(pid)?.sandbox.clone());
    // It may be the last one that holds it, so this comes after the lock.
    sandbox.map_or(u64::MAX, |sandbox| sandbox.allowed_cpus())
}

/// Whether programs were inside, or can never be, and none is any more.
pub(super) fn has_ended(sandbox: &Sandbox) -> bool {
    let had_any = sandbox.is_entered.load(Relaxed) || sandbox.is_over.load(Relaxed);
    had_any && with_table(|table| !table.lives_in(sandbox.id))
}

impl Process {
    pub(super) fn is_in(&self, sandbox: SandboxId) -> bool {
        let own = self.sandbox.as_ref();
        own.is_some_and(|own| own.id.is_within(sandbox))
    }

    /// Whether programs in a sandbox know about this process.
    pub(super) fn is_visible_in(&self, sandbox: Option<SandboxId>) -> bool {
        sandbox.is_none_or(|sandbox| self.is_in(sandbox))
    }
}

impl ProcessTable {
    fn living_in(&self, sandbox: SandboxId) -> impl Iterator<Item = &Process> {
        self.processes.iter().filter(move |process| {
            process.is_in(sandbox) && !matches!(process.state, ProcessState::Zombie(_))
        })
    }

    fn lives_in(&self, sandbox: SandboxId) -> bool {
        self.living_in(sandbox).next().is_some()
    }

    /// A process, if the current program may know about it.
    pub(super) fn get_visible(&self, pid: super::Pid) -> Option<&Process> {
        let own = super::current_pid().and_then(|own| self.get(own));
        let sandbox = own.and_then(|own| own.credentials.sandbox);
        self.get(pid)
            .filter(|process| process.is_visible_in(sandbox))
    }

    /// Whether so many threads can be added to a sandbox. Processes that have ended count
    /// until their parent has asked for them, because they are in the table, too.
    pub(super) fn check_room(&self, sandbox: &Sandbox, added: u64) -> Result<(), SandboxError> {
        for level in sandbox.chain() {
            if level.is_over.load(Relaxed) {
                return Err(SandboxError::IsOver);
            }
            let members = self.processes.iter().filter(|p| p.is_in(level.id));
            let count: u64 = members.map(|process| process.threads.len() as u64).sum();
            if count + added > level.thread_limit.load(Relaxed) {
                return Err(SandboxError::IsFull);
            }
            level.most_threads.fetch_max(count + added, Relaxed);
        }
        Ok(())
    }

    /// Whether another thread is too much for the sandbox of a process.
    pub(super) fn is_sandbox_full(&self, process: &Process) -> bool {
        let sandbox = process.sandbox.as_deref();
        sandbox.is_some_and(|sandbox| self.check_room(sandbox, 1).is_err())
    }

    /// A process in a sandbox has ended.
    pub(super) fn leave_sandbox(&self, process: &Process) {
        if let Some(sandbox) = &process.sandbox {
            record::add_end(sandbox, process);
        }
        for level in process.sandbox.iter().flat_map(|sandbox| sandbox.chain()) {
            level.ended_runtime.fetch_add(process.runtime(), Relaxed);
            if !self.lives_in(level.id) {
                sched::notify(Event::Special(level.event));
                level.notify_record();
            }
        }
    }
}
