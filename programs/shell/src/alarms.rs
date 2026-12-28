//! Alarms and timers. The window with the clocks changes the file that they are in, and the panel,
//! which always runs, reads it and rings.
//!
//! The file has a line for each: `alarm 07:30 on mon,fri Name`, `timer 1798451051 Name` with the
//! second when it ends, and `city Europe/Madrid`.

use std::{
    env, fs, io,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
};

use crate::status::Time;

const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Alarm {
    /// Minutes after midnight.
    pub minutes: i32,
    pub is_on: bool,
    /// The days of the week, from Sunday. Without one, it rings once, and is off then.
    pub days: [bool; 7],
    pub name: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Timer {
    /// Seconds after the start of 1970.
    pub end: i64,
    pub name: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Alarms {
    pub alarms: Vec<Alarm>,
    pub timers: Vec<Timer>,
    pub cities: Vec<String>,
}

pub fn now() -> i64 {
    // SAFETY: without a place for the time, it is only returned.
    unsafe { libc::time(std::ptr::null_mut()) }
}

/// Where programs of the desktop keep what belongs to the user.
pub fn data(name: &str) -> Option<PathBuf> {
    let set = |name| env::var_os(name).filter(|value| !value.is_empty());
    let data = set("XDG_DATA_HOME").map(PathBuf::from);
    let data = data.or_else(|| Some(PathBuf::from(set("HOME")?).join(".local/share")))?;
    Some(data.join("ristux").join(name))
}

/// Writes a file so that it is always whole, also after a power cut.
pub fn save(path: &std::path::Path, text: &str) -> io::Result<()> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    let mut new = path.as_os_str().to_owned();
    new.push(".new");
    let mut file = fs::File::create(&new)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(new, path)
}

/// Reads `7:30`, `7.30`, `730`, or `7`, also with `am` or `pm`, as minutes after midnight.
pub fn time_of_day(typed: &str) -> Option<i32> {
    let typed = typed.trim().to_lowercase();
    let half = ["am", "pm"].into_iter().find(|half| typed.ends_with(half));
    let digits = typed.trim_end_matches(['a', 'p', 'm', ' ']);
    let (hour, minute) = match digits.split_once([':', '.']) {
        Some((hour, minute)) => (hour, minute),
        None if digits.len() > 2 => digits.split_at_checked(digits.len() - 2)?,
        None => (digits, "0"),
    };
    let (hour, minute): (i32, i32) = (hour.trim().parse().ok()?, minute.trim().parse().ok()?);
    let hour = match half {
        Some(_) if !(1..=12).contains(&hour) => return None,
        Some("am") => hour % 12,
        Some(_) => hour % 12 + 12,
        None => hour,
    };
    ((0..24).contains(&hour) && (0..60).contains(&minute)).then(|| hour * 60 + minute)
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Alarm {
    fn parse(line: &str) -> Option<Self> {
        let mut words = line.splitn(4, ' ');
        let (hour, minute) = words.next()?.split_once(':')?;
        let (hour, minute): (i32, i32) = (hour.parse().ok()?, minute.parse().ok()?);
        let is_time = (0..24).contains(&hour) && (0..60).contains(&minute);
        let is_on = words.next()? == "on";
        let days = words.next().unwrap_or("once");
        let days = DAYS.map(|day| days.split(',').any(|it| it == day));
        is_time.then(|| Self {
            minutes: hour * 60 + minute,
            is_on,
            days,
            name: words.next().unwrap_or_default().trim().into(),
        })
    }

    fn line(&self) -> String {
        let days = DAYS.iter().zip(self.days).filter(|(_, is_on)| *is_on);
        let days: Vec<&str> = days.map(|(day, _)| *day).collect();
        let days = if days.is_empty() { "once".into() } else { days.join(",") };
        let state = if self.is_on { "on" } else { "off" };
        let (hour, minute) = (self.minutes / 60, self.minutes % 60);
        let line = format!("alarm {hour:02}:{minute:02} {state} {days} {}", one_line(&self.name));
        line.trim_end().into()
    }

    pub fn rings_once(&self) -> bool {
        self.days == [false; 7]
    }

    /// Whether it rings in the minute in which this is the time.
    fn is_due(&self, time: &Time) -> bool {
        self.is_on
            && self.minutes == time.hour * 60 + time.minute
            && (self.rings_once() || self.days[time.weekday.rem_euclid(7) as usize])
    }
}

impl Alarms {
    pub fn path() -> Option<PathBuf> {
        data("alarms")
    }

    pub fn parse(text: &str) -> Self {
        let mut found = Self::default();
        for line in text.lines() {
            match line.split_once(' ').unwrap_or_default() {
                ("alarm", rest) => found.alarms.extend(Alarm::parse(rest)),
                ("timer", rest) => {
                    let (end, name) = rest.split_once(' ').unwrap_or((rest, ""));
                    let timer = end.parse().map(|end| Timer { end, name: name.trim().into() });
                    found.timers.extend(timer);
                }
                ("city", name) => found.cities.push(name.trim().into()),
                _ => {}
            }
        }
        found.alarms.sort_by_key(|alarm| alarm.minutes);
        found.timers.sort_by_key(|timer| timer.end);
        found
    }

    pub fn to_text(&self) -> String {
        let alarms = self.alarms.iter().map(Alarm::line);
        let timers = self.timers.iter();
        let timers = timers.map(|it| format!("timer {} {}", it.end, one_line(&it.name)));
        let cities = self.cities.iter().map(|it| format!("city {}", one_line(it)));
        let lines = alarms.chain(timers).chain(cities);
        lines.map(|line| line.trim_end().to_owned() + "\n").collect()
    }

    pub fn read() -> Self {
        let text = Self::path().and_then(|path| fs::read_to_string(path).ok());
        Self::parse(&text.unwrap_or_default())
    }

    pub fn write(&self) -> io::Result<()> {
        let path = Self::path().ok_or(io::ErrorKind::NotFound)?;
        save(&path, &self.to_text())
    }

    /// Takes what rings after one second and up to another one. Returns the names, and whether it
    /// was a timer. What rings only once does not do it again.
    pub fn take_due(&mut self, after: i64, until: i64) -> Vec<(bool, String)> {
        let mut due = Vec::new();
        let (over, rest) = self.timers.drain(..).partition(|timer| timer.end <= until);
        self.timers = rest;
        let over: Vec<Timer> = over;
        due.extend(over.into_iter().map(|timer| (true, timer.name)));
        // The start of each minute between the two.
        let first = after.div_euclid(60) + 1;
        for minute in first..=until.div_euclid(60) {
            let time = Time::at(minute * 60);
            for alarm in self.alarms.iter_mut().filter(|alarm| alarm.is_due(&time)) {
                due.push((false, alarm.name.clone()));
                if alarm.rings_once() {
                    alarm.is_on = false;
                }
            }
        }
        due
    }
}

/// Plays a bell, in a thread. Without a sound card, there is only the message.
pub fn ring() {
    const RATE: usize = 44_100;
    /// The notes of a chord, one after the other, and how often.
    const NOTES: [f32; 4] = [659.25, 830.61, 987.77, 1318.5];
    const TIMES: usize = 4;
    const NOTE: usize = RATE / 5;
    const PAUSE: usize = RATE / 2;
    thread::spawn(|| {
        let round = NOTES.len() * NOTE + PAUSE;
        let sample = |at: usize| {
            let at = at % round;
            // Every note fades while the next ones begin.
            let notes = NOTES.iter().enumerate().filter_map(|(index, note)| {
                let time = at.checked_sub(index * NOTE)? as f32 / RATE as f32;
                let wave = (time * note * std::f32::consts::TAU).sin();
                let start = (time * 200.0).min(1.0);
                Some(wave * start * (-time * 6.0).exp())
            });
            (notes.sum::<f32>() * 9000.0).clamp(-32000.0, 32000.0) as i16
        };
        let bytes: Vec<u8> = (0..TIMES * round).flat_map(|at| sample(at).to_le_bytes()).collect();
        let mut command = Command::new("/bin/aplay");
        let command = command.args(["-q", "-t", "raw", "-f", "S16_LE", "-c", "1", "-r", "44100"]);
        let command = command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        if let Ok(mut child) = command.spawn() {
            if let Some(mut input) = child.stdin.take() {
                let _ = input.write_all(&bytes);
            }
            let _ = child.wait();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_understood() {
        for (typed, minutes) in [
            ("7:30", 450),
            (" 07.05 ", 425),
            ("730", 450),
            ("1915", 1155),
            ("7", 420),
            ("12 am", 0),
            ("12:30pm", 750),
            ("7:30 pm", 1170),
        ] {
            assert_eq!(time_of_day(typed), Some(minutes), "{typed}");
        }
        for wrong in ["", "x", "24:00", "7:60", "13 pm", "-1:00", "ñ30", "99999999999"] {
            assert_eq!(time_of_day(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn the_file_stays_the_same() {
        let text = "alarm 06:05 off once\nalarm 07:30 on mon,fri Get up\ntimer 100 Tea for two\n\
                    city Europe/Madrid\n";
        let alarms = Alarms::parse(text);
        assert_eq!(alarms.to_text(), text);
        assert_eq!(alarms.alarms[1].days, [false, true, false, false, false, true, false]);
        let wrong = "alarm 24:00 on once\nalarm 7 on\ntimer x\nsomething\n\nalarm 07:60 on once\n";
        assert_eq!(Alarms::parse(wrong), Alarms::default());
    }

    #[test]
    fn everything_rings_at_its_time() {
        // Any day at noon, in whatever zone the test runs.
        let time = Time::at(1_798_451_051);
        let noon = 1_798_451_051 - i64::from((time.hour - 12) * 3600 + time.minute * 60 + time.second);
        let mut days = [false; 7];
        days[time.weekday as usize] = true;
        let alarm = |minutes, days, name: &str| Alarm { minutes, is_on: true, days, name: name.into() };
        let mut other_days = days;
        other_days.iter_mut().for_each(|it| *it ^= true);
        let mut alarms = Alarms {
            alarms: vec![
                alarm(720, [false; 7], "once"),
                alarm(720, days, "today"),
                alarm(720, other_days, "tomorrow"),
                alarm(721, days, "later"),
            ],
            timers: vec![Timer { end: noon - 5, name: "tea".into() }],
            cities: Vec::new(),
        };
        assert_eq!(alarms.take_due(noon - 100, noon - 10), []);
        assert_eq!(alarms.take_due(noon - 10, noon - 1), [(true, "tea".into())]);
        let due = alarms.take_due(noon - 1, noon + 3);
        assert_eq!(due, [(false, "once".into()), (false, "today".into())]);
        assert!(!alarms.alarms[0].is_on && alarms.alarms[1].is_on);
        assert_eq!(alarms.take_due(noon + 3, noon + 59), []);
        assert_eq!(alarms.take_due(noon + 59, noon + 60), [(false, "later".into())]);
    }
}
