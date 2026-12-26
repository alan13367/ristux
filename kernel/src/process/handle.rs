//! Open files that stand for a process, as `pidfd_open` makes them.

use super::{Pid, ProcessState, with_table};
use crate::{fs::PollReady, sched::Event};

/// Unlike its number, this never stands for another process later.
pub struct ProcessHandle {
    pid: Pid,
    /// Two processes with the same number did not start at the same time.
    started: u64,
}

impl ProcessHandle {
    pub fn new(pid: Pid) -> Option<Self> {
        with_table(|table| {
            let started = table.get_visible(pid)?.started;
            Some(Self { pid, started })
        })
    }

    /// The number of the process, unless somebody has already asked how it ended.
    pub fn pid(&self) -> Option<Pid> {
        with_table(|table| table.get(self.pid).map(|process| process.started))
            .filter(|started| *started == self.started)
            .map(|_| self.pid)
    }

    /// It can be "read" when the process has ended.
    pub fn poll(&self) -> PollReady {
        let runs = with_table(|table| {
            table.get(self.pid).is_some_and(|process| {
                process.started == self.started && !matches!(process.state, ProcessState::Zombie(_))
            })
        });
        PollReady {
            read: !runs,
            ..PollReady::default()
        }
    }

    pub fn event(&self) -> Event {
        Event::Ended(self.pid)
    }
}
