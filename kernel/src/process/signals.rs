//! What happens to a process or thread that gets a signal.
//!
//! A sender only marks the signal and wakes the threads. Each thread looks at its
//! signals itself before it returns to the program: only it can change its registers,
//! and it is not in the middle of anything then.

use super::{
    ExitReason, Pid, Process, ProcessState, ProcessTable, ThreadEntry, with_current,
    with_current_thread, with_table,
};
use crate::{
    sched::{self, Event},
    signal::{DEFAULT_HANDLER, IGNORE_HANDLER, Signal},
};

pub const SIGNAL_FLAG_NOCLDSTOP: u32 = 1;
pub const SIGNAL_FLAG_RESTART: u32 = 2;
const ACTIONS: usize = 32;
const STOP_SIGNALS: u64 =
    bit(Signal::Stop) | bit(Signal::Tstp) | bit(Signal::Ttin) | bit(Signal::Ttou);
const UNBLOCKABLE: u64 = bit(Signal::Kill) | bit(Signal::Stop);

const fn bit(signal: Signal) -> u64 {
    1 << signal.number()
}

/// What a program wants to happen when it gets a signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Action {
    pub handler: usize,
    /// Signals that wait while the handler runs.
    pub mask: u64,
    pub flags: u32,
}

const DEFAULT: Action = Action {
    handler: DEFAULT_HANDLER,
    mask: 0,
    flags: 0,
};

#[derive(Clone)]
pub struct Actions([Action; ACTIONS]);

impl Actions {
    pub const fn new() -> Self {
        Self([DEFAULT; ACTIONS])
    }

    fn get(&self, signal: Signal) -> Action {
        self.0[signal.number() as usize]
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
        self.get(Signal::Child).handler == IGNORE_HANDLER
    }

    fn ignore(&self, signal: Signal) -> bool {
        let handler = self.get(signal).handler;
        bit(signal) & UNBLOCKABLE == 0
            && (handler == IGNORE_HANDLER
                || (handler == DEFAULT_HANDLER && signal.has_ignore_default()))
    }
}

/// What a thread has to do before it returns to its program.
pub enum Delivery {
    Nothing,
    /// Run a function of the program.
    Handler(Signal, Action),
    /// Wait until the process may continue.
    Stop,
    /// End the whole program.
    EndProgram(ExitReason),
    /// Another thread ended or replaced the program.
    EndThread,
}

impl ThreadEntry {
    fn deliverable(&self, process_pending: u64) -> u64 {
        (process_pending | self.pending) & !self.mask
    }

    pub(super) fn interrupt(&self) {
        if let Some(handle) = &self.handle {
            sched::interrupt(handle);
        }
    }
}

impl Process {
    fn interrupt_threads(&self) {
        for thread in &self.threads {
            if thread.deliverable(self.pending) != 0 {
                thread.interrupt();
            }
        }
    }

    fn forget(&mut self, signals: u64) {
        self.pending &= !signals;
        for thread in &mut self.threads {
            thread.pending &= !signals;
        }
    }

    fn must_end(&self) -> bool {
        self.ending.is_some()
            || self.pending & bit(Signal::Kill) != 0
            || self
                .threads
                .iter()
                .any(|thread| thread.pending & bit(Signal::Kill) != 0)
    }
}

impl ProcessTable {
    /// Gives a signal to a process. Returns false if there is no such process.
    pub(super) fn post(&mut self, pid: Pid, signal: Signal) -> bool {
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
        if process.actions.ignore(signal) && !is_blocked {
            return true;
        }
        process.pending |= bit(signal);
        process.interrupt_threads();
        true
    }

    /// Gives a signal to a process group.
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
        let wants_signal = self.get(parent).is_some_and(|parent| {
            let flags = parent.actions.get(Signal::Child).flags;
            !is_job_control || flags & SIGNAL_FLAG_NOCLDSTOP == 0
        });
        if wants_signal {
            self.post(parent, Signal::Child);
        }
        sched::notify(Event::Child(parent));
    }

    /// Takes the next signal of a thread that something has to be done for.
    fn take_signal(&mut self, pid: Pid, tid: Pid) -> Delivery {
        let is_orphaned = self
            .get(pid)
            .is_some_and(|process| self.is_group_orphaned(process.pgrp));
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
        if matches!(process.state, ProcessState::Stopped(_)) {
            return Delivery::Stop;
        }
        let Some(index) = process.threads.iter().position(|thread| thread.tid == tid) else {
            return Delivery::EndThread;
        };
        loop {
            let thread = &mut process.threads[index];
            let deliverable = thread.deliverable(process.pending);
            if deliverable == 0 {
                if let Some(handle) = &thread.handle {
                    handle.set_interrupted(false);
                }
                return Delivery::Nothing;
            }
            let number = deliverable.trailing_zeros();
            if thread.pending & (1 << number) != 0 {
                thread.pending &= !(1 << number);
            } else {
                process.pending &= !(1 << number);
            }
            let Some(signal) = Signal::from_number(number as u8) else {
                continue;
            };
            if process.actions.ignore(signal) {
                continue;
            }
            let action = process.actions.get(signal);
            if action.handler != DEFAULT_HANDLER && bit(signal) & UNBLOCKABLE == 0 {
                return Delivery::Handler(signal, action);
            }
            if !signal.has_stop_default() {
                return Delivery::EndProgram(ExitReason::Signaled(signal.number()));
            }
            // Nobody could continue an orphaned group.
            if signal != Signal::Stop && is_orphaned {
                continue;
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
            return Delivery::Stop;
        }
    }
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
    let Some(pid) = super::current_pid() else {
        return;
    };
    // Without memory for this, `next_delivery` asks for it again.
    let _ = sched::wait_without_signals(&[Event::Continue(pid)], || {
        let goes_on = with_current(|process| {
            !matches!(process.state, ProcessState::Stopped(_)) || process.must_end()
        });
        goes_on.unwrap_or(true).then_some(())
    });
}

pub fn send_signal(pid: Pid, signal: Signal) -> bool {
    with_table(|table| table.post(pid, signal))
}

pub fn send_signal_to_group(group: Pid, signal: Signal) -> bool {
    with_table(|table| table.post_to_group(group, signal))
}

/// Gives the current thread a signal for something that it did itself. It cannot
/// avoid those that come from an error in the program.
pub fn raise(signal: Signal, is_error: bool) {
    let _ = with_current_thread(|process, index| {
        let is_blocked = process.threads[index].mask & bit(signal) != 0;
        if is_error && (is_blocked || process.actions.ignore(signal)) {
            process.actions.0[signal.number() as usize] = DEFAULT;
            process.threads[index].mask &= !bit(signal);
        } else if process.actions.ignore(signal) && !is_blocked {
            return;
        }
        process.threads[index].pending |= bit(signal);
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
        let (Some(caller), Some(target)) = (table.get(caller), table.get(target)) else {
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
        if thread.deliverable(process.pending) != 0 {
            thread.interrupt();
        }
        old
    })
    .unwrap_or(0)
}

pub fn pending_signals() -> u64 {
    with_current_thread(|process, index| {
        let thread = &process.threads[index];
        (process.pending | thread.pending) & thread.mask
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
