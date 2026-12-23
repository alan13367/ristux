//! Sessions and their terminals: who may read and write, and what happens at the end.
//!
//! A terminal knows its session and the group in the foreground, and each process of the
//! session knows the terminal. The lock of the terminal comes before that of the
//! process table.

use super::{Pid, ProcessTable, signals::UNBLOCKABLE, with_current, with_table};
use crate::{
    fs::{self, FsResult, Terminal, VfsError},
    signal::Signal,
    tty::Discipline,
};

/// What a process does with its terminal.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum TerminalUse {
    Read,
    /// Writing with `TOSTOP`, or changing the settings.
    Change,
}

/// Why a group cannot come to the foreground.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForegroundError {
    /// The terminal belongs to another session, or to none.
    NotOwnTerminal,
    NoSuchGroup,
    OtherSession,
}

/// Whether the current process may use a terminal now. If it is in the background, this
/// stops its group and returns `Background`; afterwards the call has to start again.
pub fn check_foreground(
    terminal: Terminal,
    foreground: Option<Pid>,
    usage: TerminalUse,
) -> FsResult<()> {
    let (Some(pid), Some(tid)) = (super::current_pid(), super::current_tid()) else {
        return Ok(());
    };
    with_table(|table| {
        let Some(process) = table.get(pid) else {
            return Ok(());
        };
        let group = process.pgrp;
        let is_allowed = foreground.is_none_or(|foreground| foreground == group);
        if process.terminal != Some(terminal) || is_allowed {
            return Ok(());
        }
        let signal = match usage {
            TerminalUse::Read => Signal::Ttin,
            TerminalUse::Change => Signal::Ttou,
        };
        if process.disregards(tid, signal) {
            return match usage {
                TerminalUse::Read => Err(VfsError::Io),
                TerminalUse::Change => Ok(()),
            };
        }
        // Nobody would continue it after a stop.
        if table.is_group_orphaned(group) {
            return Err(VfsError::Io);
        }
        table.post_to_group(group, signal);
        Err(VfsError::Background)
    })
}

/// Whether this is the terminal of the current process.
pub fn is_own_terminal(terminal: Terminal) -> bool {
    with_current(|process| process.terminal == Some(terminal)).unwrap_or(false)
}

/// Gives a terminal to the session that the current process leads. Neither of them may
/// have another one.
pub fn adopt_terminal(terminal: Terminal, discipline: &mut Discipline) -> bool {
    let Some(pid) = super::current_pid() else {
        return false;
    };
    with_table(|table| {
        let Some(leader) = table.get(pid).filter(|process| process.sid == pid) else {
            return false;
        };
        if discipline.session == Some(pid) {
            return true;
        }
        if leader.terminal.is_some() || discipline.session.is_some() {
            return false;
        }
        discipline.session = Some(pid);
        discipline.foreground = Some(leader.pgrp);
        table.set_terminal(pid, Some(terminal));
        true
    })
}

/// Brings a group of the current session to the foreground.
pub fn set_foreground(
    terminal: Terminal,
    discipline: &mut Discipline,
    group: Pid,
) -> Result<(), ForegroundError> {
    let pid = super::current_pid().ok_or(ForegroundError::NotOwnTerminal)?;
    with_table(|table| {
        let session = table
            .get(pid)
            .filter(|process| process.terminal == Some(terminal))
            .map(|process| process.sid)
            .filter(|session| discipline.session == Some(*session))
            .ok_or(ForegroundError::NotOwnTerminal)?;
        let mut members = table
            .processes
            .iter()
            .filter(|process| process.pgrp == group)
            .peekable();
        if members.peek().is_none() {
            return Err(ForegroundError::NoSuchGroup);
        }
        if !members.any(|process| process.sid == session) {
            return Err(ForegroundError::OtherSession);
        }
        discipline.foreground = Some(group);
        Ok(())
    })
}

/// Takes the terminal away from a session, because the terminal is gone. The leader and
/// the programs in the foreground hear of it.
pub fn hang_up(session: Pid, foreground: Option<Pid>) {
    with_table(|table| {
        table.set_terminal(session, None);
        table.post(session, Signal::Hup);
        table.post(session, Signal::Cont);
        table.end_foreground(foreground);
    });
}

/// The current process gives up its terminal, or ends. If it leads the session, the
/// whole session loses the terminal, and the programs in the foreground have to end.
pub fn leave_terminal() {
    let left = with_current(|process| {
        let terminal = process.terminal.take()?;
        (process.sid == process.pid).then_some((terminal, process.sid))
    });
    let Some((terminal, session)) = left.flatten() else {
        return;
    };
    let foreground = fs::disconnect_terminal(terminal, session);
    with_table(|table| {
        table.set_terminal(session, None);
        table.end_foreground(foreground);
    });
}

impl ProcessTable {
    fn set_terminal(&mut self, session: Pid, terminal: Option<Terminal>) {
        for process in &mut self.processes {
            if process.sid == session {
                process.terminal = terminal;
            }
        }
    }

    fn end_foreground(&mut self, foreground: Option<Pid>) {
        if let Some(foreground) = foreground {
            self.post_to_group(foreground, Signal::Hup);
            self.post_to_group(foreground, Signal::Cont);
        }
    }
}

impl super::Process {
    /// Whether a signal would have no effect on a thread, because it is ignored or blocked.
    fn disregards(&self, tid: Pid, signal: Signal) -> bool {
        let bit = 1 << signal.number();
        debug_assert!(bit & UNBLOCKABLE == 0);
        self.actions.ignore(signal)
            || self
                .threads
                .iter()
                .any(|thread| thread.tid == tid && thread.mask & bit != 0)
    }
}
