//! `ptrace`: one program stops the threads of another one, and looks at what they do.
//!
//! A thread that stops puts its registers into its entry of the table, tells the other program,
//! which hears of it from `wait4`, and sleeps. That one changes the registers there, and lets the
//! thread go on until the next signal, call, or instruction.
//!
//! Whoever may do this can do everything that the other program can. So both need the same user,
//! nothing outside of a sandbox can be reached from inside, and programs that had more rights
//! than their user are out of reach (`is_private`).

use alloc::vec::Vec;

use super::{
    Cause, ChildChange, Delivery, ExitReason, INIT_PID, Pid, Process, ProcessState, ProcessTable,
    WaitOptions, WaitSelector, WaitStatus, with_current_thread, with_table,
};
use crate::{
    arch::x86_64::{fpu::FpuState, idt::TrapFrame},
    sched::{self, Event, Thread},
    signal::Signal,
};

/// What the other program wants to know. The numbers are those of Linux.
pub mod option {
    pub const CALLS: u32 = 1;
    pub const FORK: u32 = 1 << 1;
    pub const VFORK: u32 = 1 << 2;
    pub const CLONE: u32 = 1 << 3;
    pub const EXEC: u32 = 1 << 4;
    pub const VFORK_DONE: u32 = 1 << 5;
    /// The threads end together with the program that watches them.
    pub const KILL: u32 = 1 << 20;
    pub const ALL: u32 = CALLS | FORK | VFORK | CLONE | EXEC | VFORK_DONE | KILL;
}

/// Why a thread stops, besides signals and calls.
mod event {
    pub const FORK: u32 = 1;
    pub const VFORK: u32 = 2;
    pub const CLONE: u32 = 3;
    pub const EXEC: u32 = 4;
    pub const VFORK_DONE: u32 = 5;
    pub const STOP: u32 = 128;
}

/// Instead of the number of a call, when a thread does not stop in one.
pub const NO_CALL: u64 = u64::MAX;
/// What a call returns that starts again. Only the other program sees it.
const STARTS_AGAIN: u64 = -512i64 as u64;
/// So many threads can end before the program that watched them asks for them.
const MOST_ENDED: usize = 1 << 16;
/// Makes the processor stop after each instruction.
pub const SINGLE_STEP: u64 = 1 << 8;

/// Until when a thread goes on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Go {
    /// The next signal.
    On,
    /// The next call, or its end.
    ToCall,
    OneStep,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopKind {
    Signal,
    CallStart,
    CallEnd,
    Event,
    /// Together with the whole process.
    Group,
}

/// All registers of a thread that has stopped.
#[derive(Clone, Copy)]
pub struct Registers {
    pub frame: TrapFrame,
    /// The number of the call, or `NO_CALL`.
    pub call: u64,
    pub fs_base: u64,
    pub gs_base: u64,
    pub fpu: FpuState,
}

struct Stop {
    kind: StopKind,
    /// The signal, and an event in the next byte.
    status: u32,
    /// What happens to the thread when it goes on.
    signal: Option<(Signal, Cause)>,
    /// Has one element. A vector can fail to get memory.
    registers: Vec<Registers>,
    is_reported: bool,
    is_over: bool,
}

/// What a thread does while its process is stopped.
#[derive(Clone, Copy, Eq, PartialEq)]
enum InGroup {
    Stops,
    /// The other program has let it go on nevertheless.
    GoesOn,
    /// It waits like all others until the process goes on, and then says so.
    Listens,
}

/// The other program, and what it wants.
pub(super) struct Trace {
    tracer: Pid,
    options: u32,
    /// With `PTRACE_SEIZE`, it does not get signals that were not sent.
    is_seized: bool,
    stop: Option<Stop>,
    /// More about the last event.
    message: u64,
    steps: bool,
    in_group: InGroup,
    /// It should stop as soon as possible.
    wants_stop: bool,
    /// The other program no longer cares.
    is_over: bool,
}

/// Why a thread has to stop before it returns to its program.
pub enum TraceStop {
    Signal(Signal, Cause),
    Group(Signal),
    /// Because the other program asks for it.
    Asked,
}

/// How a thread or process was made.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Making {
    Fork,
    Vfork,
    Clone,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TraceError {
    /// There is no such thread, or it has not stopped.
    NoSuchThread,
    Forbidden,
    Invalid,
}

impl Trace {
    fn new(tracer: Pid, options: u32, is_seized: bool) -> Self {
        Self {
            tracer,
            options,
            is_seized,
            stop: None,
            message: 0,
            steps: false,
            in_group: InGroup::Stops,
            wants_stop: false,
            is_over: false,
        }
    }

    /// Lets a thread go on, unless it has done so already.
    fn release(&mut self) {
        if let Some(stop) = &mut self.stop {
            stop.is_over = true;
        }
    }
}

impl Process {
    pub(super) fn is_traced(&self) -> bool {
        self.threads.iter().any(super::ThreadEntry::is_traced)
    }

    /// Whether a thread that waits with its stopped process has something else to do.
    pub(super) fn leaves_group_stop(&self, tid: Pid) -> bool {
        let thread = self.threads.iter().find(|thread| thread.tid == tid);
        let trace = thread.and_then(|thread| thread.trace.as_ref());
        trace.is_some_and(|trace| {
            !trace.is_over && (trace.wants_stop || trace.in_group != InGroup::Listens)
        })
    }

    /// The process goes on after a stop.
    pub(super) fn end_group_stop(&mut self) {
        for thread in &mut self.threads {
            if let Some(trace) = &mut thread.trace {
                if trace.in_group == InGroup::Listens {
                    trace.wants_stop = true;
                }
                trace.in_group = InGroup::Stops;
            }
        }
    }

    /// What the thread at `index` has to do for whoever watches it. `None` if it goes on as usual.
    pub(super) fn trace_stop(&mut self, index: usize) -> Option<Delivery> {
        let state = self.state;
        let trace = self.threads[index].trace.as_mut()?;
        if trace.is_over {
            self.threads[index].trace = None;
            return self.trace_stop(index);
        }
        if core::mem::take(&mut trace.wants_stop) {
            return Some(Delivery::Traced(TraceStop::Asked));
        }
        match (state, trace.in_group) {
            (ProcessState::Stopped(signal), InGroup::Stops) => {
                let signal = Signal::from_number(signal)?;
                Some(Delivery::Traced(TraceStop::Group(signal)))
            }
            _ => None,
        }
    }

    pub(super) fn ignores_group_stop(&self, index: usize) -> bool {
        let trace = self.threads[index].trace.as_ref();
        trace.is_some_and(|trace| trace.in_group == InGroup::GoesOn)
    }
}

impl ProcessTable {
    /// Tells the other program that one of its threads has stopped or ended.
    fn tell_tracer(&mut self, tracer: Pid, change: ChildChange) {
        let wants_signal = self.get(tracer).is_some_and(|tracer| {
            let flags = tracer.actions.get(Signal::Child).flags;
            let is_stop = matches!(change.status, WaitStatus::Traced(_));
            !is_stop || flags & super::SIGNAL_FLAG_NOCLDSTOP == 0
        });
        if wants_signal {
            self.post_with(tracer, Signal::Child, Cause::Child(change));
        }
        sched::notify(Event::Child(tracer));
    }

    /// A thread has ended. Whoever watched it hears of it, unless its parent does so anyway.
    pub(super) fn end_trace(&mut self, trace: Option<Trace>, change: ChildChange) {
        let Some(trace) = trace.filter(|trace| !trace.is_over) else {
            return;
        };
        let Some(tracer) = self.get_mut(trace.tracer) else {
            return;
        };
        let has_room = tracer.ended_tracees.len() < MOST_ENDED;
        if has_room && tracer.ended_tracees.try_reserve(1).is_ok() {
            tracer.ended_tracees.push(change);
            self.tell_tracer(trace.tracer, change);
        }
    }

    /// Whether the same program is the parent of a process and watches its first thread.
    pub(super) fn is_watched_by_parent(&self, index: usize) -> bool {
        let process = &self.processes[index];
        let trace = process
            .threads
            .first()
            .and_then(|first| first.trace.as_ref());
        trace.is_some_and(|trace| !trace.is_over && Some(trace.tracer) == process.parent)
    }

    /// Nobody would let a new thread go on if the program that should watch it has ended.
    pub(super) fn check_trace(&self, thread: &mut super::ThreadEntry) {
        let tracer = thread.trace.as_ref().map(|trace| self.get(trace.tracer));
        let has_ended = |tracer: &Process| matches!(tracer.state, ProcessState::Zombie(_));
        if tracer.is_some_and(|tracer| tracer.is_none_or(has_ended)) {
            thread.trace = None;
            thread.pending = super::Pending::new();
        }
    }

    /// Lets everything go on that a program watched until it ended.
    pub(super) fn end_tracing_by(&mut self, tracer: Pid) {
        for index in 0..self.processes.len() {
            let process = &mut self.processes[index];
            let (mut found, mut must_end) = (false, false);
            for thread in &mut process.threads {
                if let Some(trace) = thread.trace.as_mut().filter(|trace| trace.tracer == tracer) {
                    trace.release();
                    trace.is_over = true;
                    found = true;
                    must_end |= trace.options & option::KILL != 0;
                    if let Some(handle) = &thread.handle {
                        handle.set_stops_at_calls(false);
                    }
                }
            }
            let pid = process.pid;
            if must_end {
                self.post(pid, Signal::Kill);
            }
            if found {
                sched::notify(Event::Continue(pid));
            }
        }
    }

    /// Looks for a thread that has stopped or ended, for the program that watches it. The first
    /// value says whether it watches any that fits.
    pub(super) fn take_trace_change(
        &mut self,
        pid: Pid,
        selector: WaitSelector,
        options: WaitOptions,
    ) -> (bool, Option<ChildChange>) {
        let mut watches = false;
        for process in &mut self.processes {
            let (uid, runtime) = (process.credentials.uid, process.total_runtime());
            let is_in_group =
                matches!(selector, WaitSelector::ProcessGroup(group) if group == process.pgrp);
            for thread in &mut process.threads {
                let is_meant = match selector {
                    WaitSelector::Any => true,
                    WaitSelector::Pid(wanted) => wanted == thread.tid,
                    WaitSelector::ProcessGroup(_) => is_in_group,
                };
                let trace = thread
                    .trace
                    .as_mut()
                    .filter(|trace| is_meant && trace.tracer == pid && !trace.is_over);
                let Some(trace) = trace else {
                    continue;
                };
                watches = true;
                let stop = trace.stop.as_mut();
                if let Some(stop) = stop.filter(|stop| !stop.is_reported && !stop.is_over) {
                    stop.is_reported = !options.keep;
                    let change = ChildChange {
                        pid: thread.tid,
                        uid,
                        status: WaitStatus::Traced(stop.status),
                        runtime,
                    };
                    return (true, Some(change));
                }
            }
        }
        let Some(own) = self.get_mut(pid).filter(|_| options.ended) else {
            return (watches, None);
        };
        let ended = own.ended_tracees.iter().position(|change| match selector {
            WaitSelector::Any => true,
            WaitSelector::Pid(wanted) => wanted == change.pid,
            WaitSelector::ProcessGroup(_) => false,
        });
        let change = ended.map(|index| match options.keep {
            true => own.ended_tracees[index],
            false => own.ended_tracees.remove(index),
        });
        (watches || change.is_some(), change)
    }

    /// Whether a program may do everything with another one.
    fn may_trace(&self, caller: Pid, target: Pid) -> bool {
        let (Some(caller), Some(target)) = (self.get(caller), self.get_visible(target)) else {
            return false;
        };
        if caller.pid == target.pid {
            return true;
        }
        let (from, to) = (&caller.credentials, &target.credentials);
        if from.is_superuser() {
            return target.pid != INIT_PID;
        }
        !target.is_private
            && [to.uid, to.euid, to.suid] == [from.uid; 3]
            && [to.gid, to.egid, to.sgid] == [from.gid; 3]
            && from.euid == from.uid
    }

    /// The thread with this number, if the current program watches it.
    fn tracee(&mut self, tracer: Pid, tid: Pid) -> Option<(Pid, &mut super::ThreadEntry)> {
        self.processes.iter_mut().find_map(|process| {
            let pid = process.pid;
            let thread = process
                .threads
                .iter_mut()
                .find(|thread| thread.tid == tid)?;
            let trace = thread.trace.as_ref()?;
            (trace.tracer == tracer && !trace.is_over).then_some((pid, thread))
        })
    }
}

/// Runs something with the trace of a thread that has stopped for the current program.
fn with_stopped<T>(
    tid: Pid,
    f: impl FnOnce(&mut Trace, Option<&Thread>) -> Result<T, TraceError>,
) -> Result<(Pid, T), TraceError> {
    let tracer = super::current_pid().ok_or(TraceError::NoSuchThread)?;
    with_table(|table| {
        let (pid, thread) = table.tracee(tracer, tid).ok_or(TraceError::NoSuchThread)?;
        let handle = thread.handle.as_deref();
        let trace = thread.trace.as_mut().ok_or(TraceError::NoSuchThread)?;
        if trace.stop.as_ref().is_none_or(|stop| stop.is_over) {
            return Err(TraceError::NoSuchThread);
        }
        f(trace, handle).map(|value| (pid, value))
    })
}

// What the program that watches does

/// The parent of the current process watches it from now on.
pub fn trace_me() -> Result<(), TraceError> {
    let is_done = with_table(|table| {
        let own = table.get(super::current_pid()?)?;
        let parent = own.parent?;
        // Init would never let it go on.
        if parent == INIT_PID || table.get(parent).is_none() {
            return None;
        }
        let tid = super::current_tid()?;
        let own = table.get_mut(super::current_pid()?)?;
        let thread = own.threads.iter_mut().find(|thread| thread.tid == tid)?;
        if thread.is_traced() {
            return None;
        }
        thread.trace = Some(Trace::new(parent, 0, false));
        Some(())
    });
    is_done.ok_or(TraceError::Forbidden)
}

/// Starts to watch a thread. Without `options`, it gets a signal to stop.
pub fn attach(tid: Pid, options: Option<u32>) -> Result<(), TraceError> {
    let tracer = super::current_pid().ok_or(TraceError::NoSuchThread)?;
    let pid = super::process_of_thread(tid).ok_or(TraceError::NoSuchThread)?;
    with_table(|table| {
        if pid == tracer || !table.may_trace(tracer, pid) {
            return Err(TraceError::Forbidden);
        }
        let uid = table.get(tracer).map_or(0, |tracer| tracer.credentials.uid);
        let process = table.get_mut(pid).ok_or(TraceError::NoSuchThread)?;
        let has_stopped = matches!(process.state, ProcessState::Stopped(_));
        if process.ending.is_some() || matches!(process.state, ProcessState::Zombie(_)) {
            return Err(TraceError::Forbidden);
        }
        let thread = process.threads.iter_mut().find(|thread| thread.tid == tid);
        let thread = thread.ok_or(TraceError::NoSuchThread)?;
        if thread.is_traced() || thread.has_ended() {
            return Err(TraceError::Forbidden);
        }
        // It may not have noticed yet that the last one lets it go on.
        let stop = thread.trace.take().and_then(|old| old.stop);
        thread.trace = Some(Trace {
            stop,
            ..Trace::new(tracer, options.unwrap_or(0), options.is_some())
        });
        if options.is_none() && !has_stopped {
            thread
                .pending
                .add(Signal::Stop, Cause::Process { pid: tracer, uid });
        }
        thread.interrupt();
        // It can wait with its process.
        sched::notify(Event::Continue(pid));
        Ok(())
    })
}

/// Lets a thread go on, with a signal or without. With `ends`, nobody watches it any more.
pub fn go_on(tid: Pid, go: Go, signal: Option<Signal>, ends: bool) -> Result<(), TraceError> {
    let tracer = super::current_pid().ok_or(TraceError::NoSuchThread)?;
    let uid = super::current_credentials().uid;
    let (pid, late) = with_stopped(tid, |trace, handle| {
        let stop = trace.stop.as_mut().ok_or(TraceError::NoSuchThread)?;
        let mut late = None;
        if stop.kind == StopKind::Signal {
            stop.signal = signal.map(|signal| match stop.signal {
                Some((old, cause)) if old == signal => (old, cause),
                _ => (signal, Cause::Process { pid: tracer, uid }),
            });
        } else {
            stop.signal = None;
            late = signal.filter(|_| matches!(stop.kind, StopKind::CallStart | StopKind::CallEnd));
        }
        if stop.kind == StopKind::Group {
            trace.in_group = InGroup::GoesOn;
        }
        stop.is_over = true;
        trace.steps = go == Go::OneStep;
        trace.is_over = ends;
        if let Some(handle) = handle {
            handle.set_stops_at_calls(go == Go::ToCall && !ends);
        }
        Ok(late)
    })?;
    if let Some(signal) = late {
        super::send_signal_to_thread(pid, tid, signal);
    }
    sched::notify(Event::Continue(pid));
    Ok(())
}

/// Leaves a thread stopped together with its process, but hears of it when that goes on.
pub fn listen(tid: Pid) -> Result<(), TraceError> {
    let (pid, ()) = with_stopped(tid, |trace, _| {
        let stop = trace.stop.as_mut().ok_or(TraceError::NoSuchThread)?;
        if !trace.is_seized || stop.kind != StopKind::Group {
            return Err(TraceError::Invalid);
        }
        stop.is_over = true;
        trace.in_group = InGroup::Listens;
        Ok(())
    })?;
    sched::notify(Event::Continue(pid));
    Ok(())
}

/// Asks a thread to stop, without a signal.
pub fn ask_to_stop(tid: Pid) -> Result<(), TraceError> {
    let tracer = super::current_pid().ok_or(TraceError::NoSuchThread)?;
    with_table(|table| {
        let (pid, thread) = table.tracee(tracer, tid).ok_or(TraceError::NoSuchThread)?;
        let trace = thread.trace.as_mut().ok_or(TraceError::NoSuchThread)?;
        if !trace.is_seized {
            return Err(TraceError::Invalid);
        }
        trace.wants_stop = true;
        thread.interrupt();
        sched::notify(Event::Continue(pid));
        Ok(())
    })
}

pub fn set_trace_options(tid: Pid, options: u32) -> Result<(), TraceError> {
    with_stopped(tid, |trace, _| {
        trace.options = options;
        Ok(())
    })
    .map(drop)
}

/// More about the event for which a thread has stopped, such as the number of a new process.
pub fn trace_message(tid: Pid) -> Result<u64, TraceError> {
    with_stopped(tid, |trace, _| Ok(trace.message)).map(|(_, message)| message)
}

/// The signal for which a thread has stopped.
pub fn trace_signal(tid: Pid) -> Result<(Signal, Cause), TraceError> {
    let found = with_stopped(tid, |trace, _| {
        let stop = trace.stop.as_ref().ok_or(TraceError::NoSuchThread)?;
        match (stop.kind, stop.signal) {
            (StopKind::Signal, Some(signal)) => Ok(signal),
            (StopKind::Group, _) => Err(TraceError::Invalid),
            _ => {
                let code = stop.status as i32;
                Ok((Signal::Trap, Cause::Error { code, addr: 0 }))
            }
        }
    });
    found.map(|(_, signal)| signal)
}

/// Looks at the registers of a thread that has stopped, and can change them.
pub fn with_registers<T>(
    tid: Pid,
    f: impl FnOnce(&mut Registers, StopKind) -> T,
) -> Result<T, TraceError> {
    let found = with_stopped(tid, |trace, _| {
        let stop = trace.stop.as_mut().ok_or(TraceError::NoSuchThread)?;
        let kind = stop.kind;
        let registers = stop.registers.first_mut();
        registers
            .map(|it| f(it, kind))
            .ok_or(TraceError::NoSuchThread)
    });
    found.map(|(_, value)| value)
}

/// The blocked signals of a thread that has stopped, and new ones for it.
pub fn trace_mask(tid: Pid, new: Option<u64>) -> Result<u64, TraceError> {
    with_registers(tid, |_, _| ())?;
    let tracer = super::current_pid().ok_or(TraceError::NoSuchThread)?;
    with_table(|table| {
        let (_, thread) = table.tracee(tracer, tid).ok_or(TraceError::NoSuchThread)?;
        let old = thread.mask;
        thread.mask = new.unwrap_or(old);
        Ok(old)
    })
}

/// The memory of a thread that has stopped.
pub fn traced_memory(tid: Pid) -> Result<alloc::sync::Arc<super::Memory>, TraceError> {
    let (_, memory) = with_stopped(tid, |_, handle| {
        handle
            .and_then(Thread::memory)
            .ok_or(TraceError::NoSuchThread)
    })?;
    Ok(memory)
}

/// The memory of any process, if the current one may do everything with it.
pub fn memory_of(pid: Pid) -> Result<alloc::sync::Arc<super::Memory>, TraceError> {
    let caller = super::current_pid().ok_or(TraceError::NoSuchThread)?;
    let pid = super::process_of_thread(pid).ok_or(TraceError::NoSuchThread)?;
    with_table(|table| {
        if !table.may_trace(caller, pid) {
            return Err(TraceError::Forbidden);
        }
        let process = table.get(pid).ok_or(TraceError::NoSuchThread)?;
        process.memory.clone().ok_or(TraceError::NoSuchThread)
    })
}

/// Copies from the memory of a process, if the current one may do everything with it. Returns
/// how much there was.
pub fn read_memory(pid: Pid, addr: usize, output: &mut [u8]) -> Option<usize> {
    let memory = memory_of(pid).ok()?;
    let mut done = 0;
    while done < output.len() {
        let start = addr.checked_add(done)?;
        let len = memory.whole_part(start, output.len() - done);
        if memory.read(start, &mut output[done..done + len]).is_err() {
            break;
        }
        done += len;
    }
    (done > 0 || output.is_empty()).then_some(done)
}

/// Writes there, also where the program itself may only read.
pub fn write_memory(pid: Pid, addr: usize, input: &[u8]) -> Option<usize> {
    let memory = memory_of(pid).ok()?;
    let mut done = 0;
    while done < input.len() {
        let start = addr.checked_add(done)?;
        let len = memory.whole_part(start, input.len() - done);
        if memory
            .write_forced(start, &input[done..done + len])
            .is_err()
        {
            break;
        }
        done += len;
    }
    (done > 0 || input.is_empty()).then_some(done)
}

/// Whether others with the same user may look into the current process.
pub fn is_private() -> bool {
    super::with_current_read(|process| process.is_private).unwrap_or(true)
}

pub fn set_private(is_private: bool) {
    let _ = super::with_current(|process| process.is_private = is_private);
}

/// The program that watches a thread, for `/proc`.
pub fn tracer_of(pid: Pid) -> Option<Pid> {
    with_table(|table| {
        let first = table.get(pid)?.threads.first()?;
        let trace = first.trace.as_ref().filter(|trace| !trace.is_over)?;
        Some(trace.tracer)
    })
}

// What the program that is watched does

/// Whether somebody without the rights of root watches the current program. Then a program that
/// it starts gets no more rights than it has.
pub(super) fn is_watched_by_user() -> bool {
    with_table(|table| {
        let own = super::current_pid().and_then(|pid| table.get(pid));
        own.is_some_and(|own| {
            let traces = own
                .threads
                .iter()
                .filter_map(|thread| thread.trace.as_ref());
            traces.filter(|trace| !trace.is_over).any(|trace| {
                let tracer = table.get(trace.tracer);
                tracer.is_none_or(|tracer| !tracer.credentials.is_superuser())
            })
        })
    })
}

/// How a new thread or process is watched, if its maker is.
pub(super) fn trace_for_new(making: Making) -> Option<Trace> {
    let wanted = match making {
        Making::Fork => option::FORK,
        Making::Vfork => option::VFORK,
        Making::Clone => option::CLONE,
    };
    with_current_thread(|process, index| {
        let trace = process.threads[index].trace.as_ref()?;
        if trace.is_over || trace.options & wanted == 0 {
            return None;
        }
        Some(Trace {
            wants_stop: trace.is_seized,
            ..Trace::new(trace.tracer, trace.options, trace.is_seized)
        })
    })
    .flatten()
}

impl super::ThreadEntry {
    pub(super) fn is_traced(&self) -> bool {
        self.trace.as_ref().is_some_and(|trace| !trace.is_over)
    }

    /// The first thing that a new thread does is to stop for whoever watches it.
    pub(super) fn watch(&mut self, trace: Option<Trace>) {
        let Some(trace) = trace else {
            return;
        };
        if !trace.is_seized {
            self.pending.add(Signal::Stop, Cause::Kernel);
        }
        self.trace = Some(trace);
        if let Some(handle) = &self.handle {
            handle.set_interrupted(true);
        }
    }
}

/// Stops the current thread, and tells whoever watches it. Gives the signal that it gets then.
fn stop(
    frame: &mut TrapFrame,
    call: &mut u64,
    kind: StopKind,
    status: u32,
    signal: Option<(Signal, Cause)>,
) -> Option<(Signal, Cause)> {
    let (Some(thread), Some(pid)) = (sched::current(), super::current_pid()) else {
        return signal;
    };
    let mut registers = Vec::new();
    if registers.try_reserve(1).is_err() {
        return signal;
    }
    frame.rflags &= !SINGLE_STEP;
    registers.push(Registers {
        frame: *frame,
        call: *call,
        fs_base: thread.fs_base(),
        gs_base: thread.gs_base(),
        fpu: FpuState::of_program(),
    });
    let tid = thread.id();
    let has_stopped = with_table(|table| {
        let process = table.get_mut(pid)?;
        if process.must_end() {
            return None;
        }
        let (uid, runtime) = (process.credentials.uid, process.total_runtime());
        let entry = process.threads.iter_mut().find(|entry| entry.tid == tid)?;
        let trace = entry.trace.as_mut().filter(|trace| !trace.is_over)?;
        trace.stop = Some(Stop {
            kind,
            status,
            signal,
            registers,
            is_reported: false,
            is_over: false,
        });
        let tracer = trace.tracer;
        let change = ChildChange {
            pid: tid,
            uid,
            status: WaitStatus::Traced(status),
            runtime,
        };
        table.tell_tracer(tracer, change);
        Some(())
    });
    if has_stopped.is_none() {
        return signal;
    }
    let goes_on = || {
        with_current_thread(|process, index| {
            let trace = process.threads[index].trace.as_ref();
            let stop = trace.and_then(|trace| trace.stop.as_ref());
            process.must_end() || stop.is_none_or(|stop| stop.is_over)
        })
        .unwrap_or(true)
        .then_some(())
    };
    while sched::wait_without_signals(&[Event::Continue(pid)], None, goes_on).is_err() {
        sched::yield_now();
    }
    let result = with_current_thread(|process, index| {
        let trace = process.threads[index].trace.as_mut()?;
        let steps = trace.steps && !trace.is_over;
        trace.stop.take().map(|stop| (stop, steps))
    });
    let (stop, steps) = result.flatten()?;
    // SIGKILL ends the stop, and nobody changed anything then.
    let registers = stop.registers.first().filter(|_| stop.is_over)?;
    *frame = registers.frame;
    *call = registers.call;
    if steps {
        frame.rflags |= SINGLE_STEP;
    }
    sched::set_fs_base(registers.fs_base);
    sched::set_gs_base(registers.gs_base);
    registers.fpu.load();
    stop.signal
}

/// Stops the current thread before it returns to its program. `restarts` says that it was in a
/// call that starts again, whose number is still in its register. Gives what to do next, or
/// `None` to look for it.
pub fn stop_traced(
    frame: &mut TrapFrame,
    restarts: &mut bool,
    reason: TraceStop,
) -> Option<Delivery> {
    let number = frame.rax;
    let mut call = NO_CALL;
    if *restarts {
        call = number;
        frame.rax = STARTS_AGAIN;
    }
    let is_seized = with_current_thread(|process, index| {
        let trace = process.threads[index].trace.as_ref();
        trace.is_some_and(|trace| trace.is_seized)
    });
    let as_event = |signal: Signal| match is_seized {
        Some(true) => (event::STOP << 8, signal),
        _ => (0, signal),
    };
    let (kind, (event, shown), signal) = match reason {
        TraceStop::Signal(signal, cause) => (StopKind::Signal, (0, signal), Some((signal, cause))),
        TraceStop::Group(signal) => (StopKind::Group, as_event(signal), None),
        TraceStop::Asked => (StopKind::Event, as_event(Signal::Trap), None),
    };
    let status = event | u32::from(shown.number());
    let signal = stop(frame, &mut call, kind, status, signal);
    if *restarts {
        // The other program has decided something else for the call.
        if call == NO_CALL || frame.rax != STARTS_AGAIN {
            *restarts = false;
        } else {
            frame.rax = number;
        }
    }
    let (signal, cause) = signal?;
    with_table(|table| table.act_on(super::current_pid()?, super::current_tid()?, signal, cause))
}

/// What to do with a call after the other program has seen it.
pub enum CallStart {
    /// Do it, with whatever is in the registers now.
    Do,
    /// Do not. The result is in its register.
    Skip,
}

fn status_of_call() -> u32 {
    let is_marked = with_current_thread(|process, index| {
        let trace = process.threads[index].trace.as_ref();
        trace.is_some_and(|trace| trace.options & option::CALLS != 0)
    });
    u32::from(Signal::Trap.number()) | if is_marked == Some(true) { 0x80 } else { 0 }
}

/// Whether the current thread stops when a call begins or ends.
pub fn stops_at_calls() -> bool {
    sched::current().is_some_and(Thread::stops_at_calls)
}

/// `call` becomes the number of the call that the other program wants.
pub fn stop_before_call(frame: &mut TrapFrame, call: &mut u64) -> CallStart {
    const NOT_DONE: u64 = -38i64 as u64;
    frame.rax = NOT_DONE;
    stop(frame, call, StopKind::CallStart, status_of_call(), None);
    if *call as i32 == -1 || super::must_end() {
        return CallStart::Skip;
    }
    frame.rax = *call;
    CallStart::Do
}

/// `restarts` says that the call begins again, and its number is in its register. Returns the
/// same for later, because the other program can decide something else.
pub fn stop_after_call(frame: &mut TrapFrame, call: u64, restarts: bool) -> bool {
    let mut number = call;
    if restarts {
        frame.rax = STARTS_AGAIN;
    }
    stop(
        frame,
        &mut number,
        StopKind::CallEnd,
        status_of_call(),
        None,
    );
    let restarts = restarts && number == call && frame.rax == STARTS_AGAIN;
    if restarts {
        frame.rax = call;
    }
    restarts
}

/// Whether whoever watches the current thread lets it do only one instruction.
pub fn is_stepping() -> bool {
    with_current_thread(|process, index| {
        let trace = process.threads[index].trace.as_ref();
        trace.is_some_and(|trace| trace.steps && !trace.is_over)
    })
    .unwrap_or(false)
}

/// Whether somebody watches the current program.
pub fn is_watched() -> bool {
    super::with_current_read(Process::is_traced).unwrap_or(false)
}

/// Stops for an event if somebody wants to know it.
fn stop_for(frame: &mut TrapFrame, wanted: u32, event: u32, message: u64) -> bool {
    let is_wanted = with_current_thread(|process, index| {
        let trace = process.threads[index].trace.as_mut()?;
        if trace.is_over || trace.options & wanted == 0 {
            return None;
        }
        trace.message = message;
        Some(())
    });
    if is_wanted.flatten().is_none() {
        return false;
    }
    let status = event << 8 | u32::from(Signal::Trap.number());
    let mut call = NO_CALL;
    stop(frame, &mut call, StopKind::Event, status, None);
    true
}

/// The current thread has made another one.
pub fn stop_after_making(frame: &mut TrapFrame, making: Making, new: Pid) {
    let (wanted, event) = match making {
        Making::Fork => (option::FORK, event::FORK),
        Making::Vfork => (option::VFORK, event::VFORK),
        Making::Clone => (option::CLONE, event::CLONE),
    };
    stop_for(frame, wanted, event, new);
}

/// A new process no longer uses the memory of the current one.
pub fn stop_after_vfork(frame: &mut TrapFrame, new: Pid) {
    stop_for(frame, option::VFORK_DONE, event::VFORK_DONE, new);
}

/// The current thread runs another program. `old` is its number before that.
pub fn stop_after_exec(frame: &mut TrapFrame, old: Pid) {
    if stop_for(frame, option::EXEC, event::EXEC, old) {
        return;
    }
    let pid = super::current_pid().unwrap_or(0);
    let _ = with_current_thread(|process, index| {
        let uid = process.credentials.uid;
        let thread = &mut process.threads[index];
        if thread
            .trace
            .as_ref()
            .is_some_and(|trace| !trace.is_seized && !trace.is_over)
        {
            thread
                .pending
                .add(Signal::Trap, Cause::Process { pid, uid });
            thread.interrupt();
        }
    });
}

/// How a thread that has ended is reported.
pub(super) fn end_of(process: &Process, tid: Pid, status: i32) -> ChildChange {
    let status = match process.ending {
        Some(ExitReason::Exited(status)) => WaitStatus::Exited(status),
        Some(ExitReason::Signaled(signal)) => WaitStatus::Signaled(signal),
        None => WaitStatus::Exited(status),
    };
    ChildChange {
        pid: tid,
        uid: process.credentials.uid,
        status,
        runtime: process.total_runtime(),
    }
}
