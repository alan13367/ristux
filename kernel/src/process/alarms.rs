//! Alarms of programs. A thread of the kernel sends their signals, wakes those who wait
//! for a timer, and looks whether programs have used up their time.

use alloc::vec::Vec;

use super::{Cause, Pid, Process, ProcessState, ProcessTable, with_current, with_table};
use crate::{
    sched::{self, Event, Thread, WaitError},
    signal::Signal,
    time::uptime_nanos,
};

/// How many timers a program can have.
const TIMERS: usize = 1024;

/// A signal at a certain time, in nanoseconds since the start of the computer.
#[derive(Clone, Copy)]
pub(super) struct Alarm {
    at: u64,
    /// After how much time it comes again, or 0.
    interval: u64,
}

impl Alarm {
    fn start(times: AlarmTimes) -> Option<Self> {
        Self::start_from(uptime_nanos(), times)
    }

    fn start_from(now: u64, times: AlarmTimes) -> Option<Self> {
        (times.left > 0).then(|| Self {
            at: now.saturating_add(times.left),
            interval: times.interval,
        })
    }

    /// The next time after this one, and how many others have passed until now.
    fn next(self, now: u64) -> (Option<Self>, u64) {
        let missed = now
            .saturating_sub(self.at)
            .checked_div(self.interval)
            .unwrap_or(0);
        let next = (self.interval > 0).then(|| Self {
            at: self
                .at
                .saturating_add((missed + 1).saturating_mul(self.interval)),
            ..self
        });
        (next, missed)
    }
}

/// A timer that a program has made with `timer_create`.
pub(super) struct ProgramTimer {
    number: usize,
    /// What it sends, together with a value for the handler.
    signal: Option<(Signal, u64)>,
    alarm: Option<Alarm>,
    /// Whether its times are those of the wall clock.
    is_realtime: bool,
    /// Whether the alarm is at a time of that clock, and not after a while.
    is_at_wall_time: bool,
    /// How often it ran out before the program noticed the last signal.
    overrun: i32,
}

/// An alarm that counts the time that a program spends on CPUs. The kernel does not tell its own
/// part of this from that of the program, so both kinds count all of it.
#[derive(Clone, Copy)]
pub enum CpuAlarm {
    Virtual,
    Profile,
}

impl CpuAlarm {
    const ALL: [Self; 2] = [Self::Virtual, Self::Profile];

    fn signal(self) -> Signal {
        match self {
            Self::Virtual => Signal::Vtalrm,
            Self::Profile => Signal::Prof,
        }
    }
}

/// How long until the next `SIGALRM`, and after that. 0 stands for never.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AlarmTimes {
    pub left: u64,
    pub interval: u64,
}

fn times_of(alarm: Option<Alarm>) -> AlarmTimes {
    times_from(uptime_nanos(), alarm)
}

fn times_from(now: u64, alarm: Option<Alarm>) -> AlarmTimes {
    alarm.map_or(AlarmTimes::default(), |alarm| AlarmTimes {
        // It is not over before the signal was sent.
        left: alarm.at.saturating_sub(now).max(1),
        interval: alarm.interval,
    })
}

impl Process {
    /// After how much more time on a CPU the next alarm for that comes.
    pub(super) fn time_until_cpu_alarm(&self, used: u64) -> Option<u64> {
        let alarms = self.cpu_alarms.iter().flatten();
        alarms.map(|alarm| alarm.at.saturating_sub(used)).min()
    }

    /// The signals of the alarms that are over after this time on a CPU.
    pub(super) fn take_cpu_alarms(&mut self, used: u64) -> impl Iterator<Item = Signal> + use<> {
        CpuAlarm::ALL
            .map(|kind| {
                let place = &mut self.cpu_alarms[kind as usize];
                let alarm = place.filter(|alarm| alarm.at <= used)?;
                *place = alarm.next(used).0;
                Some(kind.signal())
            })
            .into_iter()
            .flatten()
    }

    fn timer_mut(&mut self, number: usize) -> Option<&mut ProgramTimer> {
        self.timers.iter_mut().find(|timer| timer.number == number)
    }
}

impl ProcessTable {
    fn next_alarm(&self) -> Option<u64> {
        let alarms = self.processes.iter().flat_map(|process| {
            let timers = process.timers.iter().map(|timer| timer.alarm);
            timers.chain([process.alarm]).flatten()
        });
        alarms.map(|alarm| alarm.at).min()
    }

    fn send_alarms(&mut self, now: u64) {
        for index in 0..self.processes.len() {
            let process = &mut self.processes[index];
            let pid: Pid = process.pid;
            if matches!(process.state, ProcessState::Zombie(_)) {
                process.alarm = None;
                process
                    .timers
                    .iter_mut()
                    .for_each(|timer| timer.alarm = None);
                continue;
            }
            if let Some(alarm) = process.alarm.filter(|alarm| alarm.at <= now) {
                // Those that nobody noticed are left out.
                process.alarm = alarm.next(now).0;
                self.post(pid, Signal::Alarm);
            }
            self.send_timers(index, now);
        }
    }

    fn send_timers(&mut self, index: usize, now: u64) {
        for place in 0..self.processes[index].timers.len() {
            let process = &mut self.processes[index];
            let pid = process.pid;
            let timer = &mut process.timers[place];
            let Some(alarm) = timer.alarm.filter(|alarm| alarm.at <= now) else {
                continue;
            };
            let (next, missed) = alarm.next(now);
            timer.alarm = next;
            let Some((signal, value)) = timer.signal else {
                continue;
            };
            let number = timer.number;
            let missed = i32::try_from(missed).unwrap_or(i32::MAX);
            // A signal that still waits stands for this one, too.
            let is_waiting = process.pending.contains(signal);
            timer.overrun = match is_waiting {
                true => timer.overrun.saturating_add(missed).saturating_add(1),
                false => missed,
            };
            let cause = Cause::Timer {
                number,
                overrun: timer.overrun,
                value,
            };
            self.post_with(pid, signal, cause);
        }
    }
}

/// Makes a timer that is off, and returns its number.
pub fn create_timer(
    signal: Option<Signal>,
    value: Option<u64>,
    is_realtime: bool,
) -> Option<usize> {
    with_current(|process| {
        if process.timers.len() >= TIMERS || process.timers.try_reserve(1).is_err() {
            return None;
        }
        let is_free = |number: &usize| process.timers.iter().all(|timer| timer.number != *number);
        let number = (0..=TIMERS).find(is_free)?;
        process.timers.push(ProgramTimer {
            number,
            signal: signal.map(|signal| (signal, value.unwrap_or(number as u64))),
            alarm: None,
            is_realtime,
            is_at_wall_time: false,
            overrun: 0,
        });
        Some(number)
    })
    .flatten()
}

/// Starts or stops a timer. Returns the old times, or nothing if it does not exist.
pub fn set_timer(number: usize, times: AlarmTimes, is_at_wall_time: bool) -> Option<AlarmTimes> {
    let old = with_current(|process| {
        let timer = process.timer_mut(number)?;
        timer.overrun = 0;
        timer.is_at_wall_time = is_at_wall_time;
        Some(times_of(core::mem::replace(
            &mut timer.alarm,
            Alarm::start(times),
        )))
    })
    .flatten()?;
    sched::notify(Event::Alarm);
    Some(old)
}

/// Moves the timers that wait for a time of the wall clock, which has been set. They are
/// this much earlier now, in nanoseconds.
pub fn move_wall_timers(earlier: i64) {
    with_table(|table| {
        let timers = table
            .processes
            .iter_mut()
            .flat_map(|process| &mut process.timers)
            .filter(|timer| timer.is_at_wall_time);
        for alarm in timers.filter_map(|timer| timer.alarm.as_mut()) {
            alarm.at = alarm.at.saturating_add_signed(earlier.saturating_neg());
        }
    });
    sched::notify(Event::Alarm);
}

pub fn timer(number: usize) -> Option<AlarmTimes> {
    with_current(|process| Some(times_of(process.timer_mut(number)?.alarm))).flatten()
}

pub fn is_timer_realtime(number: usize) -> Option<bool> {
    with_current(|process| Some(process.timer_mut(number)?.is_realtime)).flatten()
}

pub fn timer_overrun(number: usize) -> Option<i32> {
    with_current(|process| Some(process.timer_mut(number)?.overrun)).flatten()
}

/// Returns false if there is no such timer.
pub fn delete_timer(number: usize) -> bool {
    with_current(|process| {
        let place = process
            .timers
            .iter()
            .position(|timer| timer.number == number);
        place.map(|place| process.timers.remove(place)).is_some()
    })
    .unwrap_or(false)
}

/// The new program does not know the timers of the old one.
pub(super) fn forget_timers(process: &mut Process) {
    process.timers = Vec::new();
}

pub fn alarm() -> AlarmTimes {
    with_current(|process| times_of(process.alarm)).unwrap_or_default()
}

/// Returns the old one.
pub fn set_alarm(times: AlarmTimes) -> AlarmTimes {
    let old = with_current(|process| {
        times_of(core::mem::replace(&mut process.alarm, Alarm::start(times)))
    });
    sched::notify(Event::Alarm);
    old.unwrap_or_default()
}

pub fn cpu_alarm(kind: CpuAlarm) -> AlarmTimes {
    let times =
        with_current(|process| times_from(process.runtime(), process.cpu_alarms[kind as usize]));
    times.unwrap_or_default()
}

/// Returns the old one.
pub fn set_cpu_alarm(kind: CpuAlarm, times: AlarmTimes) -> AlarmTimes {
    let old = with_current(|process| {
        let used = process.runtime();
        let new = Alarm::start_from(used, times);
        // The thread that looks at it finds out when it has to do so again.
        process.cpu_check = Some(0);
        times_from(
            used,
            core::mem::replace(&mut process.cpu_alarms[kind as usize], new),
        )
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
