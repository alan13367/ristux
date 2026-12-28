//! What the panel looks at so that alarms ring and events are not forgotten.

use std::os::fd::{AsFd, BorrowedFd};

use ristux_language::tr;
use ristux_toolkit::settings::Watcher;

use crate::{
    agenda::{Agenda, day_number},
    alarms::{Alarms, now, ring},
    notices::Notice,
    status::Time,
};

/// How many minutes before an event there is a message.
const BEFORE: i64 = 10;
/// When the clock was set, or the computer was off, what was long ago does not matter.
const LONGEST: i64 = 3600;
/// Timers and alarms that begin in less time than this are waited for exactly.
const NEAR: i64 = 10;

pub struct Reminders {
    watcher: Option<Watcher>,
    alarms: Alarms,
    agenda: Agenda,
    /// Everything until here was told.
    last: i64,
}

/// Minutes since the start of 1970 in the time of the user.
fn minutes(time: &Time) -> i64 {
    let day = day_number(time.year, time.month, time.day);
    i64::from(day) * 1440 + i64::from(time.hour * 60 + time.minute)
}

impl Reminders {
    pub fn new() -> Self {
        // Alarms and calendar are in the same directory.
        let watcher = Alarms::path().and_then(|path| Watcher::new(&path).ok());
        Self { watcher, alarms: Alarms::read(), agenda: Agenda::read(), last: now() }
    }

    /// Can be read as soon as somebody has changed something.
    pub fn file(&self) -> Option<BorrowedFd<'_>> {
        self.watcher.as_ref().map(AsFd::as_fd)
    }

    pub fn read(&mut self) {
        self.watcher.iter().for_each(Watcher::clear);
        self.alarms = Alarms::read();
        self.agenda = Agenda::read();
    }

    /// How many seconds it is until the next look, at most `usual`.
    pub fn pause(&self, usual: u64) -> u64 {
        let now = now();
        let timers = self.alarms.timers.iter().map(|timer| timer.end - now);
        let minute = 60 - now.rem_euclid(60);
        let next = timers.chain([minute]).min().unwrap_or(NEAR);
        // The clock and the timer do not begin their seconds together.
        if next <= NEAR { usual.min(next.max(1) as u64) } else { usual.min(NEAR as u64) }
    }

    /// Rings, and returns what to tell.
    pub fn look(&mut self) -> Vec<Notice> {
        let now = now();
        let (notices, rings) = self.due(now);
        if rings {
            ring();
        }
        notices
    }

    fn due(&mut self, now: i64) -> (Vec<Notice>, bool) {
        let after = std::mem::replace(&mut self.last, now).clamp(now - LONGEST, now);
        let is_timer_over = self.alarms.timers.iter().any(|timer| timer.end <= now);
        let has_new_minute = after.div_euclid(60) != now.div_euclid(60);
        if !is_timer_over && !has_new_minute {
            return (Vec::new(), false);
        }
        let before = self.alarms.to_text();
        let due = self.alarms.take_due(after, now);
        if self.alarms.to_text() != before
            && let Err(error) = self.alarms.write()
        {
            // It rings anyway.
            eprintln!("alarms: {error}");
        }
        let rings = !due.is_empty();
        let mut notices: Vec<Notice> = due
            .into_iter()
            .map(|(is_timer, name)| Notice {
                title: match (is_timer, &*name) {
                    (true, "") => tr!("Time is up").into(),
                    (false, "") => tr!("Alarm").into(),
                    (_, name) => name.into(),
                },
                body: Time::at(now).clock(true, false),
                icon: if is_timer { "timer" } else { "bell" }.into(),
                is_critical: true,
                millis: None,
            })
            .collect();
        let (from, until) = (minutes(&Time::at(after)), minutes(&Time::at(now)));
        // Where the time of the user goes back in autumn, nothing is told twice.
        if from < until {
            let events = self.agenda.between(from + BEFORE, until + BEFORE);
            notices.extend(events.into_iter().map(|event| {
                let begin = event.time.map_or(0, |(from, _)| from);
                let time = format!("{}:{:02}", begin / 60, begin % 60);
                Notice {
                    title: event.title.clone(),
                    body: match &*event.place {
                        "" => tr!("Begins at {}", time),
                        place => tr!("Begins at {}, {}", time, place),
                    },
                    icon: "calendar".into(),
                    is_critical: true,
                    millis: None,
                }
            }));
        }
        (notices, rings)
    }
}

impl Default for Reminders {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agenda::Event, alarms::Timer};

    #[test]
    fn events_are_told_once() {
        // Noon at Greenwich on a day in 2026.
        let start = 1_798_459_200;
        let time = Time::at(start);
        let day = day_number(time.year, time.month, time.day);
        let from = time.hour * 60 + time.minute + 15;
        let mut event = Event::new("1".into(), day);
        (event.title, event.time) = ("Dinner".into(), Some((from, 60)));
        let mut reminders = Reminders {
            watcher: None,
            alarms: Alarms::default(),
            agenda: Agenda::default(),
            last: start,
        };
        reminders.agenda.events.push(event);
        let mut told = Vec::new();
        for second in (0..1200).step_by(7) {
            let (notices, rings) = reminders.due(start + second);
            assert!(!rings);
            told.extend(notices.iter().map(|it| (second, it.title.clone())));
        }
        assert_eq!(told, [(301, "Dinner".to_owned())]);
        // The clock was set many years on, and back again.
        assert!(reminders.due(start + 2_000_000_000).0.is_empty());
        assert!(reminders.due(start).0.is_empty());
    }

    #[test]
    fn timers_are_waited_for() {
        let mut reminders = Reminders {
            watcher: None,
            alarms: Alarms::default(),
            agenda: Agenda::default(),
            last: now(),
        };
        let (end, name) = (now() + 3, String::new());
        reminders.alarms.timers.push(Timer { end, name });
        assert!((1..=3).contains(&reminders.pause(10)));
        assert_eq!(reminders.pause(1), 1);
        assert!((1..=10).contains(&reminders.pause(60)));
    }
}
