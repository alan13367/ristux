//! Units that start others at certain times.

use std::{
    fs::{self, File},
    hash::{BuildHasher, Hasher, RandomState},
    io::{self, Read},
    os::fd::{AsFd, BorrowedFd},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant, UNIX_EPOCH},
};

use ristux_programs::dates;

use crate::unit::Unit;

/// A file for each timer that also counts the time when the computer was off. When it was changed
/// is when the timer ran out.
const STAMPS: &str = "/var/lib/systemd/timers";

/// When a unit was started and ended the last time.
#[derive(Clone, Copy, Default)]
pub struct Uses {
    pub started: Option<Instant>,
    pub ended: Option<Instant>,
}

pub struct Timer {
    pub unit: Rc<Unit>,
    /// What it starts.
    pub target: String,
    pub since: i64,
    began: Instant,
    /// When it has run out.
    last: Option<Instant>,
    pub last_date: Option<i64>,
    /// Dates of the calendar up to this one are done.
    seen: i64,
    /// The first one after that, because finding it takes some work.
    date: Option<i64>,
    delay: Duration,
}

/// When a timer runs out: the first of both.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Next {
    pub at: Option<Instant>,
    pub date: Option<i64>,
}

impl Next {
    pub fn is_over(&self, now: Instant, date: i64) -> bool {
        self.at.is_some_and(|at| at <= now) || self.date.is_some_and(|own| own <= date)
    }

    /// As a date, for people.
    pub fn shown(&self, now: Instant, date: i64) -> Option<i64> {
        let left = |at: Instant| at.saturating_duration_since(now).as_secs() as i64;
        let first = self.at.map(|at| date + left(at));
        first.into_iter().chain(self.date).min()
    }
}

impl Timer {
    pub fn new(unit: Rc<Unit>, now: Instant, date: i64) -> Self {
        let settings = &unit.timer;
        let stem = unit.name.trim_end_matches(".timer");
        let target = settings.target.clone();
        let mut timer = Self {
            target: target.unwrap_or_else(|| format!("{stem}.service")),
            since: date,
            began: now,
            last: None,
            last_date: None,
            seen: date,
            date: None,
            delay: Duration::ZERO,
            unit,
        };
        if timer.unit.timer.is_persistent {
            timer.last_date = timer.read_stamp().map(|stamp| stamp.min(date));
            match timer.last_date {
                Some(stamp) => timer.seen = stamp,
                // From now on, it knows what it misses.
                None => timer.write_stamp(),
            }
        }
        timer.choose_delay();
        timer.find_date();
        timer
    }

    fn stamp(&self) -> PathBuf {
        Path::new(STAMPS).join(format!("stamp-{}", self.unit.name))
    }

    fn read_stamp(&self) -> Option<i64> {
        let changed = fs::metadata(self.stamp()).ok()?.modified().ok()?;
        let since = changed.duration_since(UNIX_EPOCH).ok()?;
        Some(since.as_secs() as i64)
    }

    fn write_stamp(&self) {
        let _ = fs::create_dir_all(STAMPS);
        let _ = fs::write(self.stamp(), "");
    }

    fn find_date(&mut self) {
        let dates = self.unit.timer.dates.iter();
        self.date = dates.filter_map(|date| date.after(self.seen)).min();
    }

    fn choose_delay(&mut self) {
        let most = self.unit.timer.delay;
        self.delay = Duration::ZERO;
        if !most.is_zero() {
            let number = RandomState::new().build_hasher().finish();
            self.delay = most.mul_f64(number as f64 / u64::MAX as f64);
        }
    }

    /// When it runs out next, if nothing changes. `boot` is when the computer started.
    pub fn next(&self, boot: Instant, uses: Uses) -> Next {
        let settings = &self.unit.timer;
        // Those that begin only once count until it has run out after them.
        let once = |base: Instant, spans: &[Duration]| {
            let times: Vec<_> = spans
                .iter()
                .filter_map(|span| base.checked_add(*span))
                .collect();
            let times = times.into_iter();
            times
                .filter(|at| self.last.is_none_or(|last| last < *at))
                .min()
        };
        // The others begin anew each time. If the unit did not run although it should have, for
        // example because of a condition, the time counts from then on.
        let again = |base: Option<Instant>, spans: &[Duration]| {
            let base = base?;
            let time = |span: &Duration| {
                let at = base.checked_add(*span)?;
                match self.last {
                    Some(last) if last >= at => last.checked_add(*span),
                    _ => Some(at),
                }
            };
            spans.iter().filter_map(time).min()
        };
        let at = [
            once(boot, &settings.after_boot),
            once(self.began, &settings.after_begin),
            again(uses.started, &settings.after_start),
            again(uses.ended, &settings.after_end),
        ];
        Next {
            at: at.into_iter().flatten().min().map(|at| at + self.delay),
            date: self.date.map(|date| date + self.delay.as_secs() as i64),
        }
    }

    /// It has run out.
    pub fn note(&mut self, now: Instant, date: i64) {
        (self.last, self.last_date, self.seen) = (Some(now), Some(date), date);
        if self.unit.timer.is_persistent {
            self.write_stamp();
        }
        self.choose_delay();
        self.find_date();
    }

    /// The clock was set. Without this, everything would wait until the old time comes again.
    pub fn clock_changed(&mut self, date: i64) {
        self.seen = self.seen.min(date);
        self.find_date();
    }
}

/// Tells when a certain date has come, and when somebody has set the clock. So nobody has to look
/// at it again and again.
#[derive(Default)]
pub struct Clock {
    file: Option<File>,
    set: Option<i64>,
}

impl Clock {
    pub fn file(&self) -> Option<BorrowedFd<'_>> {
        self.set?;
        self.file.as_ref().map(AsFd::as_fd)
    }

    pub fn set(&mut self, date: Option<i64>) -> io::Result<()> {
        if self.set == date {
            return Ok(());
        }
        if self.file.is_none() {
            self.file = Some(system::make()?);
        }
        if let Some(file) = &self.file {
            system::set(file, date.unwrap_or(0))?;
        }
        self.set = date;
        Ok(())
    }

    /// Returns whether the clock was changed.
    pub fn read(&mut self) -> bool {
        self.set = None;
        let file = self.file.as_mut();
        let result = file.map(|file| file.read(&mut [0; 8]));
        matches!(result, Some(Err(err)) if err.raw_os_error() == Some(libc::ECANCELED))
    }
}

#[cfg(target_os = "ristux")]
mod system {
    use std::{
        fs::File,
        io, mem,
        os::fd::{AsRawFd, FromRawFd},
        ptr,
    };

    pub fn make() -> io::Result<File> {
        let flags = libc::TFD_CLOEXEC | libc::TFD_NONBLOCK;
        // SAFETY: This takes no pointers.
        let file = unsafe { libc::timerfd_create(libc::CLOCK_REALTIME, flags) };
        if file < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The kernel has just made it for us.
        Ok(unsafe { File::from_raw_fd(file) })
    }

    /// With 0, it is off.
    pub fn set(file: &File, date: i64) -> io::Result<()> {
        const CANCEL_ON_SET: libc::c_int = 2;
        let flags = libc::TFD_TIMER_ABSTIME | CANCEL_ON_SET;
        // SAFETY: All zero is a valid value for this type.
        let mut time: libc::itimerspec = unsafe { mem::zeroed() };
        time.it_value.tv_sec = date as _;
        // SAFETY: The address is valid for the call.
        let result =
            unsafe { libc::timerfd_settime(file.as_raw_fd(), flags, &time, ptr::null_mut()) };
        match result {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// Only for the tests, which also run elsewhere.
#[cfg(not(target_os = "ristux"))]
mod system {
    use std::{fs::File, io};

    pub fn make() -> io::Result<File> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn set(_: &File, _: i64) -> io::Result<()> {
        Ok(())
    }
}

/// How long the computer has been on, as the moment when it started.
pub fn boot() -> Instant {
    let now = Instant::now();
    let uptime = Duration::from_secs_f64(ristux_programs::processes::uptime().max(0.0));
    now.checked_sub(uptime).unwrap_or(now)
}

/// Now as a date.
pub fn today() -> i64 {
    dates::now()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{calendar::Calendar, unit::Timing};

    const MINUTE: Duration = Duration::from_secs(60);

    fn timer(timing: Timing, now: Instant, date: i64) -> Timer {
        let unit = Unit {
            name: "check.timer".into(),
            timer: timing,
            ..Unit::default()
        };
        Timer::new(Rc::new(unit), now, date)
    }

    #[test]
    fn it_begins_with_the_computer_and_goes_on() {
        let boot = Instant::now();
        let now = boot + 10 * MINUTE;
        let timing = Timing {
            after_boot: vec![2 * MINUTE],
            after_start: vec![60 * MINUTE],
            ..Timing::default()
        };
        let mut timer = timer(timing, now, 0);
        assert_eq!(timer.target, "check.service");
        // That time is over, so it runs out at once, but only once.
        let next = timer.next(boot, Uses::default());
        assert!(next.is_over(now, 0) && next.date.is_none());
        timer.note(now, 0);
        let uses = Uses {
            started: Some(now + MINUTE),
            ended: None,
        };
        assert_eq!(timer.next(boot, uses).at, Some(now + 61 * MINUTE));
        // It could not start then, and is not tried again at once.
        timer.note(now + 61 * MINUTE, 0);
        assert_eq!(timer.next(boot, uses).at, Some(now + 121 * MINUTE));
        assert_eq!(timer.next(boot, Uses::default()), Next::default());
    }

    #[test]
    fn dates_come_once() {
        let now = Instant::now();
        let timing = Timing {
            dates: vec![Calendar::read("*-*-* *:00:00 UTC").unwrap()],
            ..Timing::default()
        };
        let mut timer = timer(timing, now, 7000);
        let next = timer.next(now, Uses::default());
        assert_eq!((next.at, next.date), (None, Some(7200)));
        assert!(!next.is_over(now, 7199) && next.is_over(now, 7200));
        assert_eq!(next.shown(now, 7000), Some(7200));
        // The clock jumps over several of them, and back.
        timer.note(now, 20_000);
        assert_eq!(timer.next(now, Uses::default()).date, Some(21_600));
        timer.clock_changed(100);
        assert_eq!(timer.next(now, Uses::default()).date, Some(3600));
    }
}
