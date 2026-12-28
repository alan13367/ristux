//! Processes and their threads.
//!
//! The table has one spin lock. Code that holds it must not touch the memory of
//! programs, use a path, or drop a file, because all of that can take other locks.

mod alarms;
#[cfg(feature = "broken-calls")]
mod broken;
mod crashes;
mod files;
mod filters;
mod handle;
mod identity;
mod image;
mod limits;
mod memory;
mod record;
mod report;
mod sandbox;
mod scheduling;
mod signals;
mod terminals;
mod tracing;

use alloc::{string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

use crate::{
    arch::x86_64::{fpu, idt::TrapFrame},
    fs::{self, At, File, OpenOptions, Terminal, VfsError},
    memory::{address_space::is_user_range, paging::PagingError, uaccess},
    sched::{self, CpuTime, Event, Thread},
    security::{Credentials, sandbox::SandboxId},
    signal::Signal,
    sync::spinlock::SpinLock,
};

pub use alarms::{
    AlarmTimes, CpuAlarm, alarm, cpu_alarm, create_timer, delete_timer, is_timer_realtime,
    move_wall_timers, set_alarm, set_cpu_alarm, set_timer, start_alarms, timer, timer_overrun,
};
#[cfg(feature = "broken-calls")]
pub use broken::{BREAK_CALL, break_call, is_broken};
pub use crashes::{crashes, remember_crash};
pub use files::*;
pub use filters::*;
pub use handle::ProcessHandle;
pub use identity::*;
use image::Program;
pub use image::{ExecError, MAX_ARGUMENT_BYTES, NO_THREAD_DATA, SIGNAL_RESTORER, Start};
use limits::Limits;
pub use limits::{Limit, LimitError, Resource, UNLIMITED, file_size_limit, limit, set_limit};
pub use memory::*;
pub use record::{Record, add_connection};
pub use report::*;
pub use sandbox::{Holder, Sandbox, SandboxError, sandbox_cpus};
pub use scheduling::*;
use signals::Pending;
pub use signals::*;
pub use terminals::*;
pub use tracing::*;

static PROCESS_TABLE: SpinLock<ProcessTable> = SpinLock::new(ProcessTable {
    processes: Vec::new(),
});
/// Processes and threads share the numbers. The first one goes to init.
static NEXT_ID: AtomicU64 = AtomicU64::new(INIT_PID);

pub type Pid = u64;

pub const INIT_PID: Pid = 1;
/// Most open files of a process.
pub const MAX_FDS: usize = 4096;
pub const FD_CLOEXEC: u32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProcessState {
    Alive,
    /// By this signal.
    Stopped(u8),
    /// Ended, and the parent does not know yet.
    Zombie(ExitReason),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExitReason {
    Exited(i32),
    Signaled(u8),
}

/// A thread of a process.
struct ThreadEntry {
    tid: Pid,
    /// If it has another one than its process.
    name: Option<String>,
    /// Nothing once it has ended. Only the first thread stays in the list then.
    handle: Option<Arc<Thread>>,
    /// Signals that only this thread got.
    pending: Pending,
    /// Signals that wait until the thread wants them.
    mask: u64,
    /// The mask before a call such as `sigsuspend`, which uses another one meanwhile.
    old_mask: Option<u64>,
    /// Signals for which the thread waits although they are blocked.
    awaited: u64,
    /// Where handlers run that ask for it.
    signal_stack: Option<SignalStack>,
    /// Where to write 0 when the thread ends.
    clear_tid: usize,
    /// Whoever watches it with `ptrace`.
    trace: Option<tracing::Trace>,
}

pub struct Process {
    pid: Pid,
    parent: Option<Pid>,
    /// Of the program, or what it chose itself. Up to 15 bytes.
    name: String,
    program: Program,
    /// When it began, in nanoseconds after the start of the system.
    started: u64,
    /// The root if there is none.
    root: Option<File>,
    cwd: Option<File>,
    /// The parent of a `vfork` waits until its memory is no longer used.
    borrows_memory: bool,
    pgrp: Pid,
    sid: Pid,
    /// The terminal that `/dev/tty` means.
    terminal: Option<Terminal>,
    credentials: Credentials,
    /// The innermost sandbox or group. `credentials` has the innermost one with rules, and this
    /// keeps both from going.
    sandbox: Option<Arc<Sandbox>>,
    umask: u16,
    #[cfg(feature = "broken-calls")]
    broken: broken::Broken,
    limits: Limits,
    /// When to look whether it has used up its time on a CPU, if that is limited.
    cpu_check: Option<u64>,
    files: FileTable,
    /// Nothing once it has ended.
    memory: Option<Arc<Memory>>,
    state: ProcessState,
    is_stop_reported: bool,
    is_continue_reported: bool,
    /// Set as soon as it is certain that all threads end.
    ending: Option<ExitReason>,
    /// The thread that is replacing the program. All others end.
    sole_thread: Option<Pid>,
    actions: Actions,
    /// Signals that any thread can take.
    pending: Pending,
    alarm: Option<alarms::Alarm>,
    /// Those that count time on a CPU, for `ITIMER_VIRTUAL` and `ITIMER_PROF`.
    cpu_alarms: [Option<alarms::Alarm>; 2],
    timers: Vec<alarms::ProgramTimer>,
    /// What it gets when its parent ends.
    parent_death_signal: Option<Signal>,
    /// Of the threads that have ended.
    ended_time: CpuTime,
    /// The same for children that were waited for.
    children_time: CpuTime,
    /// Threads that it watched, have ended, and are not its children. It does not know yet.
    ended_tracees: Vec<ChildChange>,
    /// Others of the same user may not look into it.
    is_private: bool,
    /// The first one stays for as long as the process exists.
    threads: Vec<ThreadEntry>,
}

struct ProcessTable {
    /// Sorted by number.
    processes: Vec<Process>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitStatus {
    Exited(i32),
    Signaled(u8),
    Stopped(u8),
    Continued,
    /// For whoever watches it: the signal, and an event in the next byte.
    Traced(u32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitSelector {
    Any,
    Pid(Pid),
    ProcessGroup(Pid),
}

impl WaitSelector {
    fn matches(self, process: &Process) -> bool {
        match self {
            Self::Any => true,
            Self::Pid(pid) => process.pid == pid,
            Self::ProcessGroup(pgrp) => process.pgrp == pgrp,
        }
    }
}

/// Which changes of a child a parent wants to hear about.
#[derive(Clone, Copy)]
pub struct WaitOptions {
    pub ended: bool,
    pub stopped: bool,
    pub continued: bool,
    /// Report the same change again the next time.
    pub keep: bool,
}

/// What happened to a child.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChildChange {
    pub pid: Pid,
    pub uid: u32,
    pub status: WaitStatus,
    /// Of it and its children.
    pub runtime: CpuTime,
}

pub enum WaitOutcome {
    Found(ChildChange),
    NothingYet,
    NoChildren,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SetPgidError {
    NoSuchProcess,
    PermissionDenied,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForkError {
    NoSuchProcess,
    /// The user has as many threads as allowed.
    TooMany,
    OutOfMemory,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MmapError {
    Invalid,
    OutOfMemory,
    /// Something is there already.
    InUse,
    /// Nothing is there that could change.
    NoMapping,
    Vfs(VfsError),
}

impl ThreadEntry {
    fn new(handle: Arc<Thread>, mask: u64, clear_tid: usize) -> Self {
        Self {
            tid: handle.id(),
            name: None,
            handle: Some(handle),
            pending: Pending::new(),
            mask,
            old_mask: None,
            awaited: 0,
            signal_stack: None,
            clear_tid,
            trace: None,
        }
    }

    fn has_ended(&self) -> bool {
        self.handle.is_none()
    }
}

impl Process {
    fn fd_limit(&self) -> usize {
        (self.limits.get(Resource::Files).now as usize).min(MAX_FDS)
    }
}

impl ProcessTable {
    fn position(&self, pid: Pid) -> Result<usize, usize> {
        self.processes
            .binary_search_by_key(&pid, |process| process.pid)
    }

    fn get(&self, pid: Pid) -> Option<&Process> {
        self.position(pid).ok().map(|index| &self.processes[index])
    }

    fn get_mut(&mut self, pid: Pid) -> Option<&mut Process> {
        self.position(pid)
            .ok()
            .map(|index| &mut self.processes[index])
    }

    /// Adds a process. Gives it back if there is no memory for it.
    fn add(&mut self, process: Process) -> Result<(), Process> {
        if self.processes.try_reserve(1).is_err() {
            return Err(process);
        }
        let index = self.position(process.pid).unwrap_or_else(|index| index);
        self.processes.insert(index, process);
        Ok(())
    }

    /// Whether nobody in the session, but outside of the group, cares for the group.
    fn is_group_orphaned(&self, pgrp: Pid) -> bool {
        !self.processes.iter().any(|process| {
            process.pgrp == pgrp
                && !matches!(process.state, ProcessState::Zombie(_))
                && process
                    .parent
                    .and_then(|parent| self.get(parent))
                    .is_some_and(|parent| {
                        parent.sid == process.sid
                            && parent.pgrp != pgrp
                            // Init adopts processes, but does not control their jobs.
                            && parent.pid != INIT_PID
                            && !matches!(parent.state, ProcessState::Zombie(_))
                    })
        })
    }

    /// Gives the children of a process that ends to init.
    fn give_children_away(&mut self, pid: Pid) {
        for index in 0..self.processes.len() {
            let process = &self.processes[index];
            if process.parent == Some(pid)
                && let Some(signal) = process.parent_death_signal
            {
                self.post(process.pid, signal);
            }
        }
        let mut groups = Vec::new();
        for index in 0..self.processes.len() {
            let process = &mut self.processes[index];
            if process.parent != Some(pid) {
                continue;
            }
            process.parent = Some(INIT_PID);
            let (child, group) = (process.pid, process.pgrp);
            if !groups.contains(&group) && groups.try_reserve(1).is_ok() {
                groups.push(group);
            }
            // Init has not heard of those that had ended before it got them.
            if matches!(process.state, ProcessState::Zombie(_)) {
                self.tell_parent(child, false);
            }
        }
        // Nobody would continue a stopped job any more.
        for group in groups {
            let has_stopped = self.processes.iter().any(|process| {
                process.pgrp == group && matches!(process.state, ProcessState::Stopped(_))
            });
            if has_stopped && self.is_group_orphaned(group) {
                self.post_to_group(group, Signal::Hup);
                self.post_to_group(group, Signal::Cont);
            }
        }
    }

    /// Marks a process as ended once it has given back everything. Returns it if
    /// nobody will ask for it.
    fn finish(&mut self, pid: Pid) -> Option<Process> {
        self.give_children_away(pid);
        let index = self.position(pid).ok()?;
        let process = &mut self.processes[index];
        let reason = process.ending.unwrap_or(ExitReason::Exited(0));
        process.state = ProcessState::Zombie(reason);
        let parent = process.parent;
        if !self.is_watched_by_parent(index) {
            let process = &mut self.processes[index];
            let change = tracing::end_of(process, pid, 0);
            let trace = process
                .threads
                .first_mut()
                .and_then(|first| first.trace.take());
            self.end_trace(trace, change);
        }
        self.end_tracing_by(pid);
        sched::notify(Event::Ended(pid));
        self.leave_sandbox(&self.processes[index]);
        let is_forgotten = parent
            .and_then(|parent| self.get(parent))
            .is_none_or(|parent| parent.actions.ignore_children());
        self.tell_parent(pid, false);
        is_forgotten.then(|| self.processes.remove(index))
    }

    /// Looks for a child that changed. Those that have ended are removed.
    fn take_change(
        &mut self,
        pid: Pid,
        selector: WaitSelector,
        options: WaitOptions,
    ) -> (WaitOutcome, Option<Process>) {
        let (watches, change) = self.take_trace_change(pid, selector, options);
        if let Some(change) = change {
            return (WaitOutcome::Found(change), None);
        }
        let mut outcome = match watches {
            true => WaitOutcome::NothingYet,
            false => WaitOutcome::NoChildren,
        };
        for index in 0..self.processes.len() {
            // Its stops were reported above.
            let is_watched = self.is_watched_by_parent(index);
            let process = &mut self.processes[index];
            if process.parent != Some(pid) || !selector.matches(process) {
                continue;
            }
            let change = |process: &Process, status| {
                WaitOutcome::Found(ChildChange {
                    pid: process.pid,
                    uid: process.credentials.uid,
                    status,
                    runtime: process.total_time(),
                })
            };
            match process.state {
                ProcessState::Zombie(reason) if options.ended => {
                    let status = match reason {
                        ExitReason::Exited(status) => WaitStatus::Exited(status),
                        ExitReason::Signaled(signal) => WaitStatus::Signaled(signal),
                    };
                    let found = change(process, status);
                    if options.keep {
                        return (found, None);
                    }
                    let process = self.processes.remove(index);
                    if let Some(parent) = self.get_mut(pid) {
                        parent.children_time = parent.children_time + process.total_time();
                    }
                    return (found, Some(process));
                }
                ProcessState::Stopped(signal)
                    if options.stopped && !process.is_stop_reported && !is_watched =>
                {
                    process.is_stop_reported = !options.keep;
                    return (change(process, WaitStatus::Stopped(signal)), None);
                }
                ProcessState::Alive
                    if options.continued && !process.is_continue_reported && !is_watched =>
                {
                    process.is_continue_reported = !options.keep;
                    return (change(process, WaitStatus::Continued), None);
                }
                _ => outcome = WaitOutcome::NothingYet,
            }
        }
        (outcome, None)
    }
}

pub fn init() {
    crate::println!("Process table initialized.");
}

fn with_table<T>(f: impl FnOnce(&mut ProcessTable) -> T) -> T {
    f(&mut PROCESS_TABLE.lock())
}

/// The memory of all programs.
pub fn memories() -> Vec<Arc<Memory>> {
    with_table(|table| {
        let processes = table.processes.iter();
        processes
            .filter_map(|process| process.memory.clone())
            .collect()
    })
}

/// The memory of the programs that may end when there is not enough for all. The computer
/// does not work without init.
fn endable_memories() -> Vec<Arc<Memory>> {
    with_table(|table| {
        let init = table.get(INIT_PID).and_then(|init| init.memory.as_ref());
        let is_of_init = |memory: &Arc<Memory>| init.is_some_and(|init| Arc::ptr_eq(init, memory));
        let processes = table.processes.iter().filter(|process| !process.must_end());
        processes
            .filter_map(|process| process.memory.as_ref())
            .filter(|memory| !is_of_init(memory))
            .cloned()
            .collect()
    })
}

/// The memory of the programs in a sandbox: of those that are ending, and of the others.
fn memories_in(sandbox: SandboxId) -> (Vec<Arc<Memory>>, Vec<Arc<Memory>>) {
    with_table(|table| {
        let members = table.processes.iter().filter(|p| p.is_in(sandbox));
        let (ending, others): (Vec<_>, Vec<_>) = members.partition(|p| p.must_end());
        let memories = |processes: Vec<&Process>| {
            let memories = processes.into_iter().filter_map(|p| p.memory.clone());
            memories.collect()
        };
        (memories(ending), memories(others))
    })
}

/// Ends the processes with this memory because it takes so much.
fn end_for_memory(memory: &Arc<Memory>, pages: usize, reason: &str) {
    let ended = with_table(|table| {
        let has_it = |process: &&Process| {
            let own = process.memory.as_ref();
            own.is_some_and(|own| Arc::ptr_eq(own, memory))
        };
        let users = table.processes.iter().filter(has_it);
        let users: Vec<_> = users
            .map(|process| (process.pid, Arc::clone(&process.program.path)))
            .collect();
        for (pid, _) in &users {
            table.post(*pid, Signal::Kill);
        }
        users
    });
    for (pid, name) in ended {
        crate::println!(
            "{}: ended {} (pid {}), which had {} MiB.",
            reason,
            name,
            pid,
            pages / 256
        );
    }
}

/// Whether the current process ends as soon as it leaves the kernel.
pub fn must_end() -> bool {
    with_current_read(Process::must_end).unwrap_or(false)
}

pub fn current_pid() -> Option<Pid> {
    sched::current_process()
}

pub fn current_tid() -> Option<Pid> {
    sched::current()
        .filter(|thread| thread.is_program())
        .map(Thread::id)
}

fn with_current<T>(f: impl FnOnce(&mut Process) -> T) -> Option<T> {
    let pid = current_pid()?;
    with_table(|table| table.get_mut(pid).map(f))
}

fn with_current_read<T>(f: impl FnOnce(&Process) -> T) -> Option<T> {
    with_current(|process| f(process))
}

/// Also passes the position of the current thread.
fn with_current_thread<T>(f: impl FnOnce(&mut Process, usize) -> T) -> Option<T> {
    let tid = current_tid()?;
    with_current(|process| {
        let index = process
            .threads
            .iter()
            .position(|thread| thread.tid == tid)?;
        Some(f(process, index))
    })
    .flatten()
}

fn next_id() -> Pid {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// The number of the newest process or thread.
pub fn last_id() -> Pid {
    NEXT_ID.load(Ordering::Relaxed) - 1
}

/// Starts the first program.
pub fn start_init(path: &str) -> Result<(), ExecError> {
    let name = String::from(path);
    let args = Vec::from([Vec::from(name.as_bytes())]);
    let limits = Limits::new();
    let image = image::load(path.into(), path, args, &[], Credentials::root(), &limits)?;
    let files = init_files();
    let memory = image.memory;
    let pid = next_id();
    let frame = start_frame(&image.start);
    let handle = Thread::for_program(
        pid,
        pid,
        Arc::clone(&memory),
        &frame,
        NO_THREAD_DATA as u64,
        fpu::initial_state(),
    )
    .ok_or(ExecError::OutOfMemory)?;
    let process = Process {
        pid,
        parent: None,
        name: image.name,
        program: image.program,
        started: crate::time::uptime_nanos(),
        root: None,
        cwd: None,
        borrows_memory: false,
        pgrp: pid,
        sid: pid,
        // Sessions begin with a login.
        terminal: None,
        credentials: image.credentials,
        sandbox: None,
        umask: 0o022,
        #[cfg(feature = "broken-calls")]
        broken: broken::Broken::default(),
        limits,
        cpu_check: None,
        files,
        memory: Some(memory),
        state: ProcessState::Alive,
        is_stop_reported: true,
        is_continue_reported: true,
        ending: None,
        sole_thread: None,
        actions: Actions::new(),
        pending: Pending::new(),
        alarm: None,
        cpu_alarms: [None; 2],
        timers: Vec::new(),
        parent_death_signal: None,
        ended_time: CpuTime::default(),
        children_time: CpuTime::default(),
        ended_tracees: Vec::new(),
        is_private: false,
        threads: Vec::from([ThreadEntry::new(Arc::clone(&handle), 0, 0)]),
    };
    if with_table(|table| table.add(process)).is_err() {
        return Err(ExecError::OutOfMemory);
    }
    sched::start(handle);
    Ok(())
}

/// Standard input, output, and errors of the first program.
fn init_files() -> FileTable {
    let mut files = FileTable::default();
    let options = OpenOptions {
        read: true,
        write: true,
        ..OpenOptions::default()
    };
    for _ in 0..3 {
        let result = fs::open("/dev/console".into(), options, Credentials::root())
            .and_then(|file| files.add(file, false, 0, MAX_FDS));
        if let Err(err) = result {
            crate::println!("Cannot open the console: {}.", err);
        }
    }
    files
}

/// The registers with which a program starts.
fn start_frame(start: &Start) -> TrapFrame {
    let mut frame = TrapFrame::for_program(start.entry, start.stack_top as u64);
    if start.is_for_linux {
        return frame;
    }
    frame.rdi = start.argc as u64;
    frame.rsi = start.argv_ptr as u64;
    frame.rdx = start.envp_ptr as u64;
    frame
}

/// Where in memory the number of a new thread is stored. An address of 0 stands for nowhere.
#[derive(Clone, Copy, Default)]
pub struct NumberPlaces {
    /// In the memory of the thread that asks for the new one.
    pub parent: usize,
    /// In the memory of the new one.
    pub child: usize,
    /// It becomes 0 when the new thread ends, and whoever waits there wakes up.
    pub cleared: usize,
}

impl NumberPlaces {
    /// As on Linux, nobody hears about an address that cannot be used.
    fn store(self, number: Pid, memory: &Memory) {
        let bytes = (number as u32).to_le_bytes();
        if self.parent != 0 {
            let _ = uaccess::write_bytes(self.parent, &bytes);
        }
        if self.child != 0 && is_user_range(self.child, bytes.len()) {
            let _ = memory.write(self.child, &bytes);
        }
    }
}

/// Starts a copy of the current process with the given registers. With `lends_memory` it
/// has the same memory, and the caller must then call `wait_for_memory`.
pub fn fork(
    frame: &TrapFrame,
    fs_base: Option<u64>,
    lends_memory: bool,
    places: NumberPlaces,
    making: Making,
) -> Result<Pid, ForkError> {
    let thread = sched::current().ok_or(ForkError::NoSuchProcess)?;
    let parent = current_pid().ok_or(ForkError::NoSuchProcess)?;
    let pid = next_id();
    let memory = thread.memory().ok_or(ForkError::NoSuchProcess)?;
    // It is checked again at the end, but copying the memory first would help those who
    // want to overload the computer.
    if with_table(|table| {
        table
            .get(parent)
            .is_some_and(|own| table.has_too_many_threads(own) || table.is_sandbox_full(own))
    }) {
        return Err(ForkError::TooMany);
    }
    let memory = if lends_memory {
        memory
    } else {
        memory.copy().map_err(|err| match err {
            PagingError::OutOfFrames
            | PagingError::RefcountOverflow
            | PagingError::RefcountUnavailable => ForkError::OutOfMemory,
            _ => ForkError::NoSuchProcess,
        })?
    };
    places.store(pid, &memory);
    let mut registers = fpu::initial_state();
    fpu::save(&mut registers);
    let fs_base = fs_base.unwrap_or(thread.fs_base());
    let handle = Thread::for_program(pid, pid, Arc::clone(&memory), frame, fs_base, registers)
        .ok_or(ForkError::OutOfMemory)?;
    let mask = signal_mask();
    let mut threads = Vec::new();
    threads.try_reserve(1).map_err(|_| ForkError::OutOfMemory)?;
    threads.push(ThreadEntry {
        signal_stack: signal_stack(),
        ..ThreadEntry::new(Arc::clone(&handle), mask, places.cleared)
    });
    threads[0].watch(tracing::trace_for_new(making));
    let mut child = with_current(|process| {
        Some(Process {
            pid,
            parent: Some(parent),
            name: process.name.clone(),
            program: process.program.clone(),
            started: crate::time::uptime_nanos(),
            root: process.root.clone(),
            cwd: process.cwd.clone(),
            borrows_memory: lends_memory,
            pgrp: process.pgrp,
            sid: process.sid,
            terminal: process.terminal,
            credentials: process.credentials,
            sandbox: process.sandbox.clone(),
            umask: process.umask,
            #[cfg(feature = "broken-calls")]
            broken: process.broken,
            limits: process.limits,
            cpu_check: process.limits.first_cpu_check(),
            files: process.files.try_clone()?,
            memory: Some(memory),
            state: ProcessState::Alive,
            is_stop_reported: true,
            is_continue_reported: true,
            ending: None,
            sole_thread: None,
            actions: process.actions.clone(),
            pending: Pending::new(),
            alarm: None,
            cpu_alarms: [None; 2],
            timers: Vec::new(),
            parent_death_signal: None,
            ended_time: CpuTime::default(),
            children_time: CpuTime::default(),
            ended_tracees: Vec::new(),
            is_private: process.is_private,
            threads,
        })
    })
    .flatten()
    .ok_or(ForkError::OutOfMemory)?;
    if lends_memory && let Some(memory) = &child.memory {
        memory.lend();
    }
    let is_time_limited = child.cpu_check.is_some();
    let result = with_table(|table| {
        if table.has_too_many_threads(&child) || table.is_sandbox_full(&child) {
            return Err((child, ForkError::TooMany));
        }
        table.check_trace(&mut child.threads[0]);
        // With the lock, so that a thread which gives filters to all others cannot miss it.
        handle.set_filter(thread.filter());
        table
            .add(child)
            .map_err(|child| (child, ForkError::OutOfMemory))
    });
    if let Err((child, err)) = result {
        if let Some(memory) = &child.memory {
            memory.leave();
        }
        return Err(err);
    }
    if is_time_limited {
        sched::notify(Event::Alarm);
    }
    sched::start(handle);
    Ok(pid)
}

/// Waits until the child of a `vfork` runs another program or ends, or until this
/// process has to end.
pub fn wait_for_memory(child: Pid) {
    let Some(pid) = current_pid() else {
        return;
    };
    let events = [Event::Memory(child), Event::Continue(pid)];
    let is_over = || {
        with_table(|table| {
            let is_back = table.get(child).is_none_or(|child| !child.borrows_memory);
            (is_back || table.get(pid).is_none_or(Process::must_end)).then_some(())
        })
    };
    while sched::wait_without_signals(&events, None, is_over).is_err() {
        sched::yield_now();
    }
}

/// Tells the parent of a `vfork` that it may go on.
fn return_memory() {
    let borrowed = with_current(|process| core::mem::take(&mut process.borrows_memory));
    if borrowed == Some(true)
        && let Some(pid) = current_pid()
    {
        sched::notify(Event::Memory(pid));
    }
}

/// Starts another thread of the current process with the given registers.
pub fn create_thread(
    frame: &TrapFrame,
    fs_base: Option<u64>,
    places: NumberPlaces,
) -> Result<Pid, ForkError> {
    let current = sched::current().ok_or(ForkError::NoSuchProcess)?;
    let memory = current.memory().ok_or(ForkError::NoSuchProcess)?;
    let pid = current_pid().ok_or(ForkError::NoSuchProcess)?;
    let tid = next_id();
    let registers = fpu::initial_state();
    let fs_base = fs_base.unwrap_or(current.fs_base());
    places.store(tid, &memory);
    let handle = Thread::for_program(tid, pid, memory, frame, fs_base, registers)
        .ok_or(ForkError::OutOfMemory)?;
    let mut entry = ThreadEntry::new(Arc::clone(&handle), signal_mask(), places.cleared);
    entry.watch(tracing::trace_for_new(Making::Clone));
    with_table(|table| {
        table.check_trace(&mut entry);
        let process = table.get(pid).ok_or(ForkError::NoSuchProcess)?;
        if table.has_too_many_threads(process) || table.is_sandbox_full(process) {
            return Err(ForkError::TooMany);
        }
        let process = table.get_mut(pid).ok_or(ForkError::NoSuchProcess)?;
        // It must not appear after the others were told to end.
        let is_ending = process.ending.is_some() || process.sole_thread.is_some();
        if is_ending || process.threads.try_reserve(1).is_err() {
            return Err(ForkError::OutOfMemory);
        }
        handle.set_filter(current.filter());
        process.threads.push(entry);
        Ok(())
    })?;
    sched::start(handle);
    Ok(tid)
}

pub fn set_clear_tid(addr: usize) {
    let _ = with_current_thread(|process, index| process.threads[index].clear_tid = addr);
}

/// Replaces the program of the current process. Its files stay open, except those that
/// are marked to be closed.
/// `name` is what a script hears about itself.
pub fn exec(
    frame: &mut TrapFrame,
    program: At,
    name: &str,
    args: Vec<Vec<u8>>,
    env: &[Vec<u8>],
) -> Result<(), ExecError> {
    let limits = with_current(|process| process.limits).ok_or(ExecError::OutOfMemory)?;
    let start_entry = record::describe_start(name, &args);
    let old_tid = current_tid().unwrap_or(0);
    let image = image::load(program, name, args, env, current_credentials(), &limits)?;
    let start = image.start;
    let memory = image.memory;
    if !end_other_threads() {
        // The program ends anyway, or another thread replaces it.
        return Err(ExecError::OutOfMemory);
    }
    let old = sched::current().and_then(Thread::memory);
    sched::replace_memory(Some(Arc::clone(&memory)));
    sched::reset_registers();
    // What is removed is dropped after the table is free again.
    let removed = with_current(|process| {
        if process.credentials != image.credentials {
            process.parent_death_signal = None;
        }
        process.credentials = image.credentials;
        process.actions.reset_for_new_program();
        alarms::forget_timers(process);
        process.sole_thread = None;
        process.is_private = image.is_private;
        #[cfg(feature = "broken-calls")]
        process.broken.start_program();
        (
            core::mem::replace(&mut process.name, image.name),
            core::mem::replace(&mut process.program, image.program),
            process.memory.replace(Arc::clone(&memory)),
            process.files.take_close_on_exec(),
            process.limits.memory(),
        )
    });
    if let Some((.., closed, limits)) = &removed {
        closed.iter().for_each(files::release_records);
        // Somebody may have changed them while the program was loaded.
        memory.change(|space| space.limits = *limits);
    }
    if let Some(old) = old {
        old.leave();
    }
    return_memory();
    if let Some(entry) = start_entry {
        record::add_start(&entry);
    }
    *frame = start_frame(&start);
    tracing::stop_after_exec(frame, old_tid);
    Ok(())
}

/// Ends all other threads, and makes this one the first. Returns false if this thread
/// has to end itself.
fn end_other_threads() -> bool {
    let (Some(pid), Some(tid)) = (current_pid(), current_tid()) else {
        return false;
    };
    let is_first = with_current(|process| {
        if process.ending.is_some() || process.sole_thread.is_some() {
            return false;
        }
        process.sole_thread = Some(tid);
        for thread in process.threads.iter().filter(|thread| thread.tid != tid) {
            thread.interrupt();
        }
        true
    });
    if is_first != Some(true) {
        return false;
    }
    // Some can wait for whoever watches them.
    sched::notify(Event::Continue(pid));
    let others_ended = || {
        with_current(|process| {
            process
                .threads
                .iter()
                .all(|thread| thread.tid == tid || thread.has_ended())
        })
        .unwrap_or(true)
        .then_some(())
    };
    while sched::wait_without_signals(&[Event::Child(pid)], None, others_ended).is_err() {
        sched::yield_now();
    }
    let _ended = with_current(|process| {
        let index = process
            .threads
            .iter()
            .position(|thread| thread.tid == tid)
            .unwrap_or(0);
        process.threads.swap(0, index);
        process.threads[0].tid = pid;
        process.threads[0].clear_tid = 0;
        process.threads[0].signal_stack = None;
        process.sole_thread = Some(pid);
        process.threads.split_off(1)
    });
    if let Some(thread) = sched::current() {
        thread.set_id(pid);
    }
    true
}

/// Ends the current program with all its threads.
pub fn exit_group(reason: ExitReason) -> ! {
    let _ = with_current(|process| {
        process.ending.get_or_insert(reason);
        for thread in &process.threads {
            thread.interrupt();
        }
        sched::notify(Event::Continue(process.pid));
    });
    exit_thread(0)
}

/// Ends the current thread because of a signal, and the program if it is the first or last one.
pub fn end_thread(signal: Signal) -> ! {
    let is_only = with_current_thread(|process, index| {
        index == 0 || process.threads.iter().filter(|it| !it.has_ended()).count() == 1
    });
    if is_only == Some(false) {
        exit_thread(0);
    }
    exit_group(ExitReason::Signaled(signal.number()))
}

/// Ends the current thread, and the program if it is the first or last one.
pub fn exit_thread(status: i32) -> ! {
    let is_last = with_current_thread(|process, index| {
        index == 0 && process.ending.is_none() && process.sole_thread.is_none()
    });
    if is_last == Some(true) {
        exit_group(ExitReason::Exited(status));
    }
    let clear_tid = with_current_thread(|process, index| {
        core::mem::take(&mut process.threads[index].clear_tid)
    });
    if let Some(addr) = clear_tid.filter(|addr| *addr != 0)
        && uaccess::write_bytes(addr, &[0; 4]).is_ok()
        && let Some(memory) = sched::current().and_then(Thread::memory)
    {
        sched::notify_some(memory.futex(addr), usize::MAX);
    }
    let ended = with_current_thread(|process, index| {
        let handle = process.threads[index].handle.take();
        let time = handle.as_deref().map(sched::time_of);
        process.ended_time = process.ended_time + time.unwrap_or_default();
        let is_last = process.threads.iter().all(ThreadEntry::has_ended);
        let change = tracing::end_of(process, process.threads[index].tid, status);
        // Nobody asks for the others any more.
        let trace = match index {
            0 => None,
            _ => process.threads.remove(index).trace,
        };
        (is_last, process.pid, handle, trace, change)
    });
    if let Some((is_last, pid, handle, trace, change)) = ended {
        drop(handle);
        if trace.is_some() {
            with_table(|table| table.end_trace(trace, change));
        }
        if is_last {
            finish_process(pid);
        } else {
            sched::notify(Event::Child(pid));
        }
    }
    sched::exit()
}

/// Gives back everything that a process had. Its last thread does this.
fn finish_process(pid: Pid) {
    leave_terminal();
    let memory = sched::current().and_then(Thread::memory);
    sched::replace_memory(None);
    if let Some(memory) = memory {
        memory.leave();
    }
    let resources = with_table(|table| {
        let process = table.get_mut(pid)?;
        Some((
            core::mem::take(&mut process.files),
            process.root.take(),
            process.cwd.take(),
            process.memory.take(),
        ))
    });
    drop(resources);
    return_memory();
    crate::fs::release_records(pid, None);
    let forgotten = with_table(|table| table.finish(pid));
    drop(forgotten);
    if pid == INIT_PID {
        panic!("init ended");
    }
}

/// Looks for a child that changed.
pub fn take_change(selector: WaitSelector, options: WaitOptions) -> WaitOutcome {
    let Some(pid) = current_pid() else {
        return WaitOutcome::NoChildren;
    };
    let (outcome, _ended) = with_table(|table| table.take_change(pid, selector, options));
    outcome
}

pub fn parent() -> Option<Pid> {
    with_current_read(|process| process.parent).flatten()
}

pub fn current_pgrp() -> Option<Pid> {
    with_current_read(|process| process.pgrp)
}

pub fn setsid_current() -> Option<Pid> {
    let pid = current_pid()?;
    with_table(|table| {
        if table.processes.iter().any(|process| process.pgrp == pid) {
            return None;
        }
        let process = table.get_mut(pid)?;
        process.sid = pid;
        process.pgrp = pid;
        process.terminal = None;
        Some(pid)
    })
}

pub fn set_pgid(pid: Pid, pgid: Pid) -> Result<(), SetPgidError> {
    let caller = current_pid().ok_or(SetPgidError::NoSuchProcess)?;
    let pid = if pid == 0 { caller } else { pid };
    let pgid = if pgid == 0 { pid } else { pgid };
    with_table(|table| {
        let caller_sid = table.get(caller).ok_or(SetPgidError::NoSuchProcess)?.sid;
        let target = table.get(pid).ok_or(SetPgidError::NoSuchProcess)?;
        let is_own = pid == caller || target.parent == Some(caller);
        if !is_own || target.sid != caller_sid || target.sid == pid {
            return Err(SetPgidError::PermissionDenied);
        }
        let exists = table
            .processes
            .iter()
            .any(|process| process.sid == caller_sid && process.pgrp == pgid);
        if pgid != pid && !exists {
            return Err(SetPgidError::PermissionDenied);
        }
        table.get_mut(pid).ok_or(SetPgidError::NoSuchProcess)?.pgrp = pgid;
        Ok(())
    })
}

pub struct ProcessStats {
    pub process_count: usize,
    pub thread_count: usize,
    pub fd_count: usize,
}

pub fn stats() -> ProcessStats {
    with_table(|table| ProcessStats {
        process_count: table.processes.len(),
        thread_count: table.processes.iter().map(|p| p.threads.len()).sum(),
        fd_count: table
            .processes
            .iter()
            .map(|process| process.files.len())
            .sum(),
    })
}

/// User and group with whose rights a process runs.
pub fn owner(pid: Pid) -> Option<(u32, u32)> {
    with_table(|table| {
        let credentials = table.get_visible(pid)?.credentials;
        Some((credentials.euid, credentials.egid))
    })
}

pub fn process_exists(pid: Pid) -> bool {
    with_table(|table| table.get_visible(pid).is_some())
}

/// The process with the next higher number.
pub fn next_process_after(after: Pid) -> Option<Pid> {
    let sandbox = current_sandbox();
    with_table(|table| {
        let index = table.position(after + 1).unwrap_or_else(|index| index);
        table.processes[index..]
            .iter()
            .find(|process| process.is_visible_in(sandbox))
            .map(|process| process.pid)
    })
}

/// The living process of a group with the next higher number.
pub fn next_in_group_after(pgrp: Pid, after: Pid) -> Option<Pid> {
    let sandbox = current_sandbox();
    with_table(|table| {
        let index = table.position(after + 1).unwrap_or_else(|index| index);
        table.processes[index..]
            .iter()
            .find(|process| {
                process.pgrp == pgrp
                    && !matches!(process.state, ProcessState::Zombie(_))
                    && process.is_visible_in(sandbox)
            })
            .map(|process| process.pid)
    })
}
