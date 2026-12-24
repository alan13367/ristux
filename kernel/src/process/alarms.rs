//! Alarms of programs. A thread of the kernel sends their signals, wakes those who wait
//! for a timer, and looks whether programs have used up their time.

use super::{Pid, Process, ProcessState, ProcessTable, with_current, with_table};
use crate::{
    sched::{self, Event, Thread, WaitError},
    signal::Signal,
    time::uptime_nanos,
};

/// `SIGALRM` at a certain time, in nanoseconds since the start of the computer.
#[derive(Clone, Copy)]
pub(super) struct Alarm {
    at: u64,
    /// After how much time it comes again, or 0.
    interval: u64,
}

/// How long until the next `SIGALRM`, and after that. 0 stands for never.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AlarmTimes {
    pub left: u64,
    pub interval: u64,
}

impl Process {
    fn alarm_times(&self) -> AlarmTimes {
        self.alarm
            .map_or(AlarmTimes::default(), |alarm| AlarmTimes {
                // It is not over before the signal was sent.
                left: alarm.at.saturating_sub(uptime_nanos()).max(1),
                interval: alarm.interval,
            })
    }
}

impl ProcessTable {
    fn next_alarm(&self) -> Option<u64> {
        let alarms = self.processes.iter().filter_map(|process| process.alarm);
        alarms.map(|alarm| alarm.at).min()
    }

    fn send_alarms(&mut self, now: u64) {
        for index in 0..self.processes.len() {
            let process = &mut self.processes[index];
            let Some(alarm) = process.alarm.filter(|alarm| alarm.at <= now) else {
                continue;
            };
            process.alarm = (alarm.interval > 0).then(|| {
                // Those that nobody noticed are left out.
                let missed = (now - alarm.at) / alarm.interval;
                Alarm {
                    at: alarm
                        .at
                        .saturating_add((missed + 1).saturating_mul(alarm.interval)),
                    ..alarm
                }
            });
            if matches!(process.state, ProcessState::Zombie(_)) {
                process.alarm = None;
                continue;
            }
            let pid: Pid = process.pid;
            self.post(pid, Signal::Alarm);
        }
    }
}

pub fn alarm() -> AlarmTimes {
    with_current(|process| process.alarm_times()).unwrap_or_default()
}

/// Returns the old one.
pub fn set_alarm(times: AlarmTimes) -> AlarmTimes {
    let old = with_current(|process| {
        let old = process.alarm_times();
        process.alarm = (times.left > 0).then(|| Alarm {
            at: uptime_nanos().saturating_add(times.left),
            interval: times.interval,
        });
        old
    });
    sched::notify(Event::Alarm);
    old.unwrap_or_default()
}

/// Starts the thread that sends the signals.
pub fn start_alarms() {
    match Thread::for_kernel(watch, 0) {
        Some(thread) => sched::start(thread),
        None => crate::println!("No memory for the alarms of programs."),
    }
}

extern "C" fn watch(_: usize) {
    loop {
        let changes = sched::changes(Event::Alarm);
        let now = uptime_nanos();
        let alarm = with_table(|table| {
            table.send_alarms(now);
            table.check_cpu_times(now);
            [table.next_alarm(), table.next_cpu_check()]
        });
        let next = alarm
            .into_iter()
            .flatten()
            .chain(crate::fs::timer::announce(now))
            .min();
        let result = sched::wait_for(&[Event::Alarm], next, || {
            (sched::changes(Event::Alarm) != changes).then_some(())
        });
        if result == Err(WaitError::OutOfMemory) {
            sched::yield_now();
        }
    }
}
