//! What happens to a process or thread that gets a signal.
//!
//! A sender only marks the signal and wakes the threads. Each thread looks at its
//! signals itself before it returns to the program: only it can change its registers,
//! and it is not in the middle of anything then.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use super::{
    ChildChange, ExitReason, Pid, Process, ProcessState, ProcessTable, ThreadEntry, WaitStatus,
    with_current, with_current_thread, with_table,
};
use crate::{
    fs::{FsResult, PollReady, VfsError},
    sched::{self, CpuTime, Event, WaitError},
    signal::{DEFAULT_HANDLER, IGNORE_HANDLER, Signal},
};

/// Say nothing when a child stops or continues.
pub const SIGNAL_FLAG_NOCLDSTOP: u32 = 1;
/// Forget children at once when they end.
pub const SIGNAL_FLAG_NOCLDWAIT: u32 = 2;
/// The handler wants to know more. It is always told.
pub const SIGNAL_FLAG_SIGINFO: u32 = 4;
/// The program names the code that ends a handler.
pub const SIGNAL_FLAG_RESTORER: u32 = 0x0400_0000;
/// Start interrupted calls again.
pub const SIGNAL_FLAG_RESTART: u32 = 0x1000_0000;
/// Run the handler on the stack of `sigaltstack`.
pub const SIGNAL_FLAG_ONSTACK: u32 = 0x0800_0000;
/// Do not block the signal itself while its handler runs.
pub const SIGNAL_FLAG_NODEFER: u32 = 0x4000_0000;
/// Run the handler only once.
pub const SIGNAL_FLAG_RESETHAND: u32 = 0x8000_0000;
const ACTIONS: usize = 32;
const STOP_SIGNALS: u64 =
    bit(Signal::Stop) | bit(Signal::Tstp) | bit(Signal::Ttin) | bit(Signal::Ttou);
pub(super) const UNBLOCKABLE: u64 = bit(Signal::Kill) | bit(Signal::Stop);

const fn bit(signal: Signal) -> u64 {
    1 << signal.number()
}

fn lowest(signals: u64) -> Option<u32> {
    (signals != 0).then(|| signals.trailing_zeros())
}

/// What a program wants to happen when it gets a signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Action {
    pub handler: usize,
    /// Signals that wait while the handler runs.
    pub mask: u64,
    pub flags: u32,
    /// Code that the handler returns to.
    pub restorer: usize,
}

const DEFAULT: Action = Action {
    handler: DEFAULT_HANDLER,
    mask: 0,
    flags: 0,
    restorer: 0,
};

/// Why a signal was sent. Handlers can ask for it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cause {
    Kernel,
    /// A program sent it with `kill`.
    Process {
        pid: Pid,
        uid: u32,
    },
    /// A program sent it to one thread.
    Thread {
        pid: Pid,
        uid: u32,
    },
    Child(ChildChange),
    /// A timer of the program has run out.
    Timer {
        number: usize,
        overrun: i32,
        value: u64,
    },
    /// Something that the program did itself. The code is that of `siginfo_t`.
    Error {
        code: i32,
        addr: u64,
    },
    /// A filter of the program did not let it make a call, and says so with a number.
    Refused {
        number: u16,
        addr: u64,
        call: u32,
    },
}

/// Signals that were sent, but not handled yet.
pub(super) struct Pending {
    signals: u64,
    causes: [Cause; ACTIONS],
}

impl Pending {
    pub const fn new() -> Self {
        Self {
            signals: 0,
            causes: [Cause::Kernel; ACTIONS],
        }
    }

    /// If the signal is there already, the first cause counts.
    pub(super) fn add(&mut self, signal: Signal, cause: Cause) {
        if self.signals & bit(signal) == 0 {
            self.signals |= bit(signal);
            self.causes[signal.number() as usize] = cause;
        }
    }

    /// As bits, of which the first is for signal 1.
    pub(super) fn set(&self) -> u64 {
        self.signals >> 1
    }

    pub(super) fn contains(&self, signal: Signal) -> bool {
        self.signals & bit(signal) != 0
    }

    /// Takes the signal with the lowest number out of some.
    fn take(&mut self, signals: u64) -> Option<(Signal, Cause)> {
        let number = lowest(self.signals & signals)?;
        self.signals &= !(1 << number);
        Some((
            Signal::from_number(number as u8)?,
            self.causes[number as usize],
        ))
    }
}

#[derive(Clone)]
pub struct Actions([Action; ACTIONS]);

impl Actions {
    pub const fn new() -> Self {
        Self([DEFAULT; ACTIONS])
    }

    pub(super) fn get(&self, signal: Signal) -> Action {
        self.0[signal.number() as usize]
    }

    /// The signals that are ignored, and those with a function, as bits of which the first
    /// is for signal 1.
    pub(super) fn sets(&self) -> (u64, u64) {
        let set = |matches: fn(usize) -> bool| {
            let actions = self.0.iter().enumerate().skip(1);
            actions
                .filter(|(_, action)| matches(action.handler))
                .fold(0, |set, (number, _)| set | 1 << (number - 1))
        };
        let caught = set(|handler| handler != IGNORE_HANDLER && handler != DEFAULT_HANDLER);
        (set(|handler| handler == IGNORE_HANDLER), caught)
    }

    /// The functions of the old program are gone.
    pub fn reset_for_new_program(&mut self) {
        for action in &mut self.0 {
            if action.handler != IGNORE_HANDLER {
                *action = DEFAULT;
            }
        }
    }

    /// Whether the end of a child interests nobody, so that it needs no `wait`.
    pub fn ignore_children(&self) -> bool {
        let action = self.get(Signal::Child);
        action.handler == IGNORE_HANDLER || action.flags & SIGNAL_FLAG_NOCLDWAIT != 0
    }

    pub(super) fn ignore(&self, signal: Signal) -> bool {
        let handler = self.get(signal).handler;
        bit(signal) & UNBLOCKABLE == 0
            && (handler == IGNORE_HANDLER
                || (handler == DEFAULT_HANDLER && signal.has_ignore_default()))
    }
}

/// Memory on which handlers can run, for example after the normal stack is full.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SignalStack {
    pub start: usize,
    pub len: usize,
}

impl SignalStack {
    pub fn top(&self) -> usize {
        self.start + self.len
    }

    pub fn contains(&self, stack_pointer: usize) -> bool {
        (self.start + 1..=self.top()).contains(&stack_pointer)
    }
}

/// What a thread has to do before it returns to its program.
pub enum Delivery {
    Nothing,
    /// Run a function of the program.
    Handler(Signal, Action, Cause),
    /// Wait until the process may continue.
    Stop,
    /// End the whole program.
    EndProgram(ExitReason),
    /// By something that the program did itself.
    Crash(Signal, Cause),
    /// Another thread ended or replaced the program.
    EndThread,
    /// Tell whoever watches the program, and wait for the answer.
    Traced(super::TraceStop),
}

impl ThreadEntry {
    fn deliverable(&self, process_pending: u64) -> u64 {
        (process_pending | self.pending.signals) & !self.mask
    }

    pub(super) fn interrupt(&self) {
        if let Some(handle) = &self.handle {
            sched::interrupt(handle);
        }
    }
}

impl Process {
    fn interrupt_threads(&self) {
        // Those of a stopped process wait for this, and could be about to sleep.
        sched::notify(Event::Continue(self.pid));
        for thread in &self.threads {
            let pending = self.pending.signals | thread.pending.signals;
            if thread.deliverable(self.pending.signals) != 0 || pending & thread.awaited != 0 {
                thread.interrupt();
            }
        }
    }

    fn forget(&mut self, signals: u64) {
        self.pending.signals &= !signals;
        for thread in &mut self.threads {
            thread.pending.signals &= !signals;
        }
    }

    pub(super) fn must_end(&self) -> bool {
        self.ending.is_some()
            || self.pending.signals & bit(Signal::Kill) != 0
            || self
                .threads
                .iter()
                .any(|thread| thread.pending.signals & bit(Signal::Kill) != 0)
    }
}

impl ProcessTable {
    /// Gives a signal of the kernel to a process.
    pub(super) fn post(&mut self, pid: Pid, signal: Signal) -> bool {
        self.post_with(pid, signal, Cause::Kernel)
    }

    /// Gives a signal to a process. Returns false if there is no such process.
    pub(super) fn post_with(&mut self, pid: Pid, signal: Signal, cause: Cause) -> bool {
        let Some(process) = self.get_mut(pid) else {
            return false;
        };
        if matches!(process.state, ProcessState::Zombie(_)) {
            return true;
        }
        if signal == Signal::Cont {
            process.forget(STOP_SIGNALS);
            if matches!(process.state, ProcessState::Stopped(_)) {
                process.state = ProcessState::Alive;
                process.is_stop_reported = false;
                process.is_continue_reported = false;
                process.end_group_stop();
                sched::notify(Event::Continue(pid));
                self.tell_parent(pid, true);
            }
        } else if signal.has_stop_default() {
            process.forget(bit(Signal::Cont));
        }
        let Some(process) = self.get_mut(pid) else {
            return false;
        };
        let is_blocked = process
            .threads
            .first()
            .is_some_and(|thread| thread.mask & bit(signal) != 0);
        if process.actions.ignore(signal) && !is_blocked && !process.is_traced() {
            return true;
        }
        process.pending.add(signal, cause);
        process.interrupt_threads();
        true
    }

    /// The current process and its user.
    fn sender(&self) -> (Pid, u32) {
        let pid = super::current_pid().unwrap_or(0);
        let uid = self.get(pid).map_or(0, |process| process.credentials.uid);
        (pid, uid)
    }

    /// Gives a signal of the kernel to a process group.
    pub(super) fn post_to_group(&mut self, group: Pid, signal: Signal) -> bool {
        let mut is_delivered = false;
        // Signals change processes, but do not add or remove any.
        for index in 0..self.processes.len() {
            let process = &self.processes[index];
            if process.pgrp == group && !matches!(process.state, ProcessState::Zombie(_)) {
                let pid = process.pid;
                is_delivered |= self.post(pid, signal);
            }
        }
        is_delivered
    }

    /// Reports to the parent that a process ended, stopped, or continued.
    pub(super) fn tell_parent(&mut self, pid: Pid, is_job_control: bool) {
        let Some(parent) = self.get(pid).and_then(|process| process.parent) else {
            return;
        };
        let change = self.get(pid).map(|process| ChildChange {
            pid,
            uid: process.credentials.uid,
            status: match process.state {
                ProcessState::Alive => WaitStatus::Continued,
                ProcessState::Stopped(signal) => WaitStatus::Stopped(signal),
                ProcessState::Zombie(ExitReason::Exited(status)) => WaitStatus::Exited(status),
                ProcessState::Zombie(ExitReason::Signaled(signal)) => WaitStatus::Signaled(signal),
            },
            runtime: CpuTime::default(),
        });
        let wants_signal = self.get(parent).is_some_and(|parent| {
            let flags = parent.actions.get(Signal::Child).flags;
            !is_job_control || flags & SIGNAL_FLAG_NOCLDSTOP == 0
        });
        if wants_signal {
            let cause = change.map_or(Cause::Kernel, Cause::Child);
            self.post_with(parent, Signal::Child, cause);
        }
        sched::notify(Event::Child(parent));
    }

    /// Takes the next signal of a thread that something has to be done for.
    fn take_signal(&mut self, pid: Pid, tid: Pid) -> Delivery {
        let Some(process) = self.get_mut(pid) else {
            return Delivery::EndThread;
        };
        let is_replaced = process.sole_thread.is_some_and(|sole| sole != tid);
        if process.ending.is_some() || is_replaced {
            return Delivery::EndThread;
        }
        if process.must_end() {
            return Delivery::EndProgram(ExitReason::Signaled(Signal::Kill.number()));
        }
        let Some(index) = process.threads.iter().position(|thread| thread.tid == tid) else {
            return Delivery::EndThread;
        };
        if let Some(delivery) = process.trace_stop(index) {
            return delivery;
        }
        if matches!(process.state, ProcessState::Stopped(_)) && !process.ignores_group_stop(index) {
            return Delivery::Stop;
        }
        loop {
            let Some(process) = self.get_mut(pid) else {
                return Delivery::EndThread;
            };
            let thread = &mut process.threads[index];
            if thread.deliverable(process.pending.signals) == 0 {
                if let Some(handle) = &thread.handle {
                    handle.set_interrupted(false);
                }
                return Delivery::Nothing;
            }
            let wanted = !thread.mask;
            let taken = take_lowest(&mut thread.pending, &mut process.pending, wanted);
            let Some((signal, cause)) = taken else {
                continue;
            };
            if process.threads[index].is_traced() {
                return Delivery::Traced(super::TraceStop::Signal(signal, cause));
            }
            if let Some(delivery) = self.act_on(pid, tid, signal, cause) {
                return delivery;
            }
        }
    }

    /// What a thread has to do for a signal that it has got. `None` if that is nothing.
    pub(super) fn act_on(
        &mut self,
        pid: Pid,
        tid: Pid,
        signal: Signal,
        cause: Cause,
    ) -> Option<Delivery> {
        let is_orphaned = self
            .get(pid)
            .is_some_and(|process| self.is_group_orphaned(process.pgrp));
        let process = self.get_mut(pid)?;
        let thread = process.threads.iter_mut().find(|it| it.tid == tid)?;
        if thread.mask & bit(signal) != 0 {
            // Whoever watches the program has chosen one that it does not want now.
            thread.pending.add(signal, cause);
            return None;
        }
        if process.actions.ignore(signal) {
            return None;
        }
        let action = process.actions.get(signal);
        if action.handler != DEFAULT_HANDLER && bit(signal) & UNBLOCKABLE == 0 {
            if action.flags & SIGNAL_FLAG_RESETHAND != 0 {
                process.actions.0[signal.number() as usize] = DEFAULT;
            }
            return Some(Delivery::Handler(signal, action, cause));
        }
        if !signal.has_stop_default() {
            let is_crash = match cause {
                Cause::Error { .. } => true,
                Cause::Process { pid: sender, .. } | Cause::Thread { pid: sender, .. } => {
                    signal == Signal::Abrt && sender == pid
                }
                _ => false,
            };
            return Some(match is_crash {
                true => Delivery::Crash(signal, cause),
                false => Delivery::EndProgram(ExitReason::Signaled(signal.number())),
            });
        }
        // Nobody could continue an orphaned group.
        if signal != Signal::Stop && is_orphaned {
            return None;
        }
        process.state = ProcessState::Stopped(signal.number());
        process.is_stop_reported = false;
        process.is_continue_reported = true;
        // The other threads stop too.
        for thread in &process.threads {
            if thread.tid != tid {
                thread.interrupt();
            }
        }
        self.tell_parent(pid, true);
        Some(Delivery::Stop)
    }
}

/// Takes the signal with the lowest number from a thread or its process.
fn take_lowest(
    own: &mut Pending,
    of_process: &mut Pending,
    wanted: u64,
) -> Option<(Signal, Cause)> {
    let number = lowest((own.signals | of_process.signals) & wanted)?;
    own.take(1 << number)
        .or_else(|| of_process.take(1 << number))
}

/// What the current thread has to do before it returns to its program.
pub fn next_delivery() -> Delivery {
    let Some(thread) = sched::current().filter(|thread| thread.is_program()) else {
        return Delivery::Nothing;
    };
    with_table(|table| table.take_signal(thread.process(), thread.id()))
}

/// Waits until the current process is told to continue, or to end.
pub fn wait_while_stopped() {
    let (Some(pid), Some(tid)) = (super::current_pid(), super::current_tid()) else {
        return;
    };
    // Without memory for this, `next_delivery` asks for it again.
    let _ = sched::wait_without_signals(&[Event::Continue(pid)], None, || {
        let goes_on = with_current(|process| {
            !matches!(process.state, ProcessState::Stopped(_))
                || process.must_end()
                || process.leaves_group_stop(tid)
        });
        goes_on.unwrap_or(true).then_some(())
    });
}

/// Gives a signal of the current process to another one.
pub fn send_signal(pid: Pid, signal: Signal) -> bool {
    with_table(|table| {
        let (sender, uid) = table.sender();
        table.post_with(pid, signal, Cause::Process { pid: sender, uid })
    })
}

/// The same, not on behalf of the program that runs now.
pub fn send_signal_from_kernel(pid: Pid, signal: Signal) -> bool {
    with_table(|table| table.post(pid, signal))
}

pub fn send_signal_to_group(group: Pid, signal: Signal) -> bool {
    with_table(|table| table.post_to_group(group, signal))
}

/// Gives a signal to one thread. Returns false if there is no such thread.
pub fn send_signal_to_thread(pid: Pid, tid: Pid, signal: Signal) -> bool {
    with_table(|table| {
        let (sender, uid) = table.sender();
        let cause = Cause::Thread { pid: sender, uid };
        let Some(process) = table.get_mut(pid) else {
            return false;
        };
        let mut threads = process.threads.iter().filter(|thread| !thread.has_ended());
        let Some(thread) = threads.find(|thread| thread.tid == tid) else {
            return false;
        };
        let is_for_all = signal.has_stop_default() || matches!(signal, Signal::Kill | Signal::Cont);
        if is_for_all {
            return table.post_with(pid, signal, cause);
        }
        if process.actions.ignore(signal) && thread.mask & bit(signal) == 0 {
            return true;
        }
        for thread in &mut process.threads {
            if thread.tid == tid {
                thread.pending.add(signal, cause);
            }
        }
        process.interrupt_threads();
        true
    })
}

/// The process to which a thread belongs.
pub fn process_of_thread(tid: Pid) -> Option<Pid> {
    let sandbox = super::current_sandbox();
    with_table(|table| {
        let has_thread =
            |process: &&Process| process.threads.iter().any(|thread| thread.tid == tid);
        table
            .processes
            .iter()
            .filter(|process| process.is_visible_in(sandbox))
            .find(has_thread)
            .map(|process| process.pid)
    })
}

/// Gives the current thread a signal for something that it did itself.
pub fn raise(signal: Signal) {
    raise_with(signal, Cause::Kernel, false);
}

/// The same for an error in the program, which cannot avoid the signal.
pub fn raise_error(signal: Signal, code: i32, addr: u64) {
    raise_with(signal, Cause::Error { code, addr }, true);
}

/// The same for a call that a filter refused at this address.
pub fn raise_refused(number: u16, addr: u64, call: u32) {
    let cause = Cause::Refused { number, addr, call };
    raise_with(Signal::Sys, cause, true);
}

fn raise_with(signal: Signal, cause: Cause, is_error: bool) {
    let _ = with_current_thread(|process, index| {
        let is_blocked = process.threads[index].mask & bit(signal) != 0;
        if is_error && (is_blocked || process.actions.ignore(signal)) {
            process.actions.0[signal.number() as usize] = DEFAULT;
            process.threads[index].mask &= !bit(signal);
        } else if process.actions.ignore(signal) && !is_blocked && !process.is_traced() {
            return;
        }
        process.threads[index].pending.add(signal, cause);
        if process.threads[index].deliverable(0) != 0 {
            process.threads[index].interrupt();
        }
    });
}

/// Whether the current process may send a signal to another one.
pub fn can_signal(target: Pid, signal: Option<Signal>) -> bool {
    let Some(caller) = super::current_pid() else {
        return false;
    };
    with_table(|table| {
        let (Some(caller), Some(target)) = (table.get(caller), table.get_visible(target)) else {
            return false;
        };
        let (from, to) = (&caller.credentials, &target.credentials);
        caller.pid == target.pid
            || from.is_superuser()
            || (signal == Some(Signal::Cont) && caller.sid == target.sid)
            || [from.uid, from.euid]
                .iter()
                .any(|uid| [to.uid, to.euid, to.suid].contains(uid))
    })
}

pub fn signal_mask() -> u64 {
    with_current_thread(|process, index| process.threads[index].mask).unwrap_or(0)
}

/// Returns the old mask.
pub fn set_signal_mask(mask: u64) -> u64 {
    with_current_thread(|process, index| {
        let thread = &mut process.threads[index];
        let old = core::mem::replace(&mut thread.mask, mask & !UNBLOCKABLE);
        if thread.deliverable(process.pending.signals) != 0 {
            thread.interrupt();
        }
        old
    })
    .unwrap_or(0)
}

/// Uses another mask until `restore_signal_mask`, or until a handler has run.
pub fn set_temporary_mask(mask: u64) {
    let old = set_signal_mask(mask);
    let _ = with_current_thread(|process, index| process.threads[index].old_mask = Some(old));
}

/// Returns to the mask before `set_temporary_mask`. Returns whether there was one.
pub fn restore_signal_mask() -> bool {
    let old = take_old_mask();
    if let Some(mask) = old {
        set_signal_mask(mask);
    }
    old.is_some()
}

pub fn take_old_mask() -> Option<u64> {
    with_current_thread(|process, index| process.threads[index].old_mask.take()).flatten()
}

/// Waits until one of these signals arrives, and takes it. The program has blocked them.
pub fn wait_for_signal(signals: u64, deadline: Option<u64>) -> Result<(Signal, Cause), WaitError> {
    let signals = signals & !UNBLOCKABLE;
    let _ = with_current_thread(|process, index| process.threads[index].awaited = signals);
    let take = || {
        with_current_thread(|process, index| {
            let thread = &mut process.threads[index];
            take_lowest(&mut thread.pending, &mut process.pending, signals)
        })
        .flatten()
    };
    // The signal itself interrupts the wait when it arrives right after `take` looked for it.
    let result = sched::wait_for(&[], deadline, take).or_else(|err| take().ok_or(err));
    let _ = with_current_thread(|process, index| process.threads[index].awaited = 0);
    result
}

/// Takes one of these signals if it waits and is blocked.
pub fn take_blocked_signal(signals: u64) -> Option<(Signal, Cause)> {
    with_current_thread(|process, index| {
        let thread = &mut process.threads[index];
        let wanted = signals & thread.mask & !UNBLOCKABLE;
        take_lowest(&mut thread.pending, &mut process.pending, wanted)
    })
    .flatten()
}

/// Makes `File::read` get signals, as with `signalfd`. They are always those of the program
/// that reads, also after `fork`.
pub struct SignalFile {
    /// In programs, the first signal has the lowest bit. Here it is 1.
    signals: AtomicU64,
}

impl SignalFile {
    /// Four words, two of 64 bits, and mostly nothing.
    const RECORD: usize = 128;

    pub fn new(signals: u64) -> Self {
        Self {
            signals: AtomicU64::new(signals),
        }
    }

    pub fn set_signals(&self, signals: u64) {
        self.signals.store(signals, Ordering::Relaxed);
        if let Some(pid) = super::current_pid() {
            sched::notify(Event::Continue(pid));
        }
    }

    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        if output.len() < Self::RECORD {
            return Err(VfsError::Invalid);
        }
        let mut done = 0;
        for record in output.chunks_exact_mut(Self::RECORD) {
            let signals = self.signals.load(Ordering::Relaxed);
            let Some((signal, cause)) = take_blocked_signal(signals) else {
                break;
            };
            record.copy_from_slice(&crate::syscall::linux::signal_record(signal, cause));
            done += Self::RECORD;
        }
        if done == 0 {
            return Err(VfsError::WouldBlock);
        }
        Ok(done)
    }

    pub fn poll(&self) -> PollReady {
        PollReady {
            read: pending_signals() & self.signals.load(Ordering::Relaxed) != 0,
            ..PollReady::default()
        }
    }

    /// Every signal to a process announces this.
    pub fn add_events(&self, events: &mut Vec<Event>) {
        events.extend(super::current_pid().map(Event::Continue));
    }
}

pub fn signal_stack() -> Option<SignalStack> {
    with_current_thread(|process, index| process.threads[index].signal_stack).flatten()
}

pub fn set_signal_stack(stack: Option<SignalStack>) {
    let _ = with_current_thread(|process, index| process.threads[index].signal_stack = stack);
}

/// The signal that the process gets when its parent ends.
pub fn parent_death_signal() -> Option<Signal> {
    with_current_thread(|process, _| process.parent_death_signal).flatten()
}

pub fn set_parent_death_signal(signal: Option<Signal>) {
    let _ = with_current_thread(|process, _| process.parent_death_signal = signal);
}

pub fn pending_signals() -> u64 {
    with_current_thread(|process, index| {
        let thread = &process.threads[index];
        (process.pending.signals | thread.pending.signals) & thread.mask
    })
    .unwrap_or(0)
}

pub fn signal_action(signal: Signal) -> Action {
    with_current(|process| process.actions.get(signal)).unwrap_or(DEFAULT)
}

/// Returns the old action.
pub fn set_signal_action(signal: Signal, action: Action) -> Action {
    let mask = action.mask & !UNBLOCKABLE;
    with_current(|process| {
        let slot = &mut process.actions.0[signal.number() as usize];
        let old = core::mem::replace(slot, Action { mask, ..action });
        if process.actions.ignore(signal) {
            process.forget(bit(signal));
        }
        old
    })
    .unwrap_or(DEFAULT)
}
