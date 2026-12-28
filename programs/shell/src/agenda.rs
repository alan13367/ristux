//! What is in the calendar: a file in the format of all calendars, iCalendar (RFC 5545).

use std::{fs, io, path::PathBuf};

use crate::{
    alarms::{data, save},
    status::Time,
};

/// A day, as the number of days after the first one of 1970.
pub fn day_number(year: i32, month: i32, day: i32) -> i32 {
    // With March as the first month of a year.
    let year = if month < 2 { year - 1 } else { year };
    let shifted = (month + 10) % 12;
    let before = 365 * year + year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400);
    before + (shifted * 153 + 2) / 5 + day - 1 - 719_468
}

/// The year, the month from 0, and the day.
pub fn date(number: i32) -> (i32, i32, i32) {
    let days = number + 719_468;
    let era = days.div_euclid(146_097);
    let rest = days.rem_euclid(146_097);
    let year = (rest - rest / 1460 + rest / 36_524 - rest / 146_096) / 365;
    let day = rest - (365 * year + year / 4 - year / 100);
    let shifted = (5 * day + 2) / 153;
    let month = (shifted + 2) % 12;
    let year = year + era * 400 + i32::from(month < 2);
    (year, month, day - (153 * shifted + 2) / 5 + 1)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Every {
    Day,
    Week,
    Month,
    Year,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Repeat {
    pub every: Every,
    pub interval: i32,
    /// The last day on which it can be, and how often it is at most.
    pub until: Option<i32>,
    pub count: Option<i32>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Event {
    pub id: String,
    pub title: String,
    pub place: String,
    /// The number of the day on which it begins.
    pub day: i32,
    /// How many days it has.
    pub days: i32,
    /// When it begins and how long it is, in minutes. Without this, it is all of the day.
    pub time: Option<(i32, i32)>,
    pub repeat: Option<Repeat>,
    /// Days on which it is not, although it repeats.
    except: Vec<i32>,
    /// Lines that others have written, and that stay.
    rest: Vec<String>,
}

/// A date with or without a time. With a `Z` at the end, it is that of Greenwich.
fn moment(text: &str) -> Option<(i32, Option<i32>)> {
    let number = |from: usize, to: usize| text.get(from..to)?.parse::<i32>().ok();
    let (year, month, day) = (number(0, 4)?, number(4, 6)?, number(6, 8)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = day_number(year, month - 1, day);
    if text.len() < 15 {
        return Some((days, None));
    }
    let minutes = number(9, 11)? * 60 + number(11, 13)?;
    if !text.ends_with('Z') {
        return Some((days, Some(minutes)));
    }
    let time = Time::at((i64::from(days) * 1440 + i64::from(minutes)) * 60);
    let days = day_number(time.year, time.month, time.day);
    Some((days, Some(time.hour * 60 + time.minute)))
}

fn moment_text(day: i32, minutes: Option<i32>) -> String {
    let (year, month, day) = date(day);
    let text = format!("{year:04}{:02}{day:02}", month + 1);
    match minutes {
        Some(minutes) => format!("{text}T{:02}{:02}00", minutes / 60, minutes % 60),
        None => text,
    }
}

fn escaped(text: &str) -> String {
    let text = text.replace('\\', "\\\\").replace(';', "\\;").replace(',', "\\,");
    text.replace('\n', "\\n").replace('\r', "")
}

fn unescaped(text: &str) -> String {
    let mut result = String::new();
    let mut letters = text.chars();
    while let Some(letter) = letters.next() {
        match letter {
            '\\' => match letters.next() {
                Some('n' | 'N') => result.push('\n'),
                other => result.extend(other),
            },
            letter => result.push(letter),
        }
    }
    result
}

impl Repeat {
    /// Nothing for rules that are more than this.
    fn parse(text: &str) -> Option<Self> {
        let mut repeat = Self { every: Every::Day, interval: 1, until: None, count: None };
        let mut has_kind = false;
        for part in text.split(';') {
            let (name, value) = part.split_once('=')?;
            match name {
                "FREQ" => {
                    has_kind = true;
                    repeat.every = match value {
                        "DAILY" => Every::Day,
                        "WEEKLY" => Every::Week,
                        "MONTHLY" => Every::Month,
                        "YEARLY" => Every::Year,
                        _ => return None,
                    };
                }
                "INTERVAL" => repeat.interval = value.parse().ok().filter(|it| *it > 0)?,
                "UNTIL" => repeat.until = Some(moment(value)?.0),
                "COUNT" => repeat.count = Some(value.parse().ok()?),
                "WKST" => {}
                _ => return None,
            }
        }
        has_kind.then_some(repeat)
    }

    fn to_text(self) -> String {
        let kind = match self.every {
            Every::Day => "DAILY",
            Every::Week => "WEEKLY",
            Every::Month => "MONTHLY",
            Every::Year => "YEARLY",
        };
        let mut text = format!("FREQ={kind}");
        if self.interval != 1 {
            text += &format!(";INTERVAL={}", self.interval);
        }
        if let Some(until) = self.until {
            text += &format!(";UNTIL={}", moment_text(until, None));
        }
        if let Some(count) = self.count {
            text += &format!(";COUNT={count}");
        }
        text
    }

    /// Whether an event that began on one day begins on another one, too.
    fn has(&self, first: i32, day: i32) -> bool {
        if day < first || self.until.is_some_and(|until| day > until) {
            return false;
        }
        let (from, to) = (date(first), date(day));
        let months = (to.0 - from.0) * 12 + to.1 - from.1;
        let (steps, fits) = match self.every {
            Every::Day => (day - first, true),
            Every::Week => ((day - first) / 7, (day - first) % 7 == 0),
            Every::Month => (months, from.2 == to.2),
            Every::Year => (months / 12, (from.1, from.2) == (to.1, to.2)),
        };
        // Months without this day count as well, which only matters for those after the 28th.
        let is_counted = self.count.is_none_or(|count| steps / self.interval < count);
        fits && steps % self.interval == 0 && is_counted
    }
}

impl Event {
    /// All of a day.
    pub fn new(id: String, day: i32) -> Self {
        Self { id, day, days: 1, ..Self::default() }
    }

    fn parse(lines: &[String]) -> Option<Self> {
        let mut event = Self { days: 1, ..Self::default() };
        let (mut start, mut end) = (None, None);
        // Parts inside, such as reminders of others.
        let mut depth = 0;
        for line in lines {
            let (name, value) = line.split_once(':')?;
            let key = name.split(';').next().unwrap_or(name);
            depth += i32::from(key == "BEGIN");
            if depth > 0 {
                depth -= i32::from(key == "END");
                event.rest.push(line.clone());
                continue;
            }
            match key {
                "UID" => event.id = value.into(),
                "SUMMARY" => event.title = unescaped(value),
                "LOCATION" => event.place = unescaped(value),
                "DTSTART" => start = moment(value),
                "DTEND" => end = moment(value),
                "RRULE" if Repeat::parse(value).is_some() => event.repeat = Repeat::parse(value),
                "EXDATE" => {
                    let days = value.split(',').filter_map(moment);
                    event.except.extend(days.map(|(day, _)| day));
                }
                _ => event.rest.push(line.clone()),
            }
        }
        let (day, minutes) = start?;
        event.day = day;
        let (last, until) = end.unwrap_or((day + i32::from(minutes.is_none()), minutes));
        event.days = match minutes {
            // The end is the day after the last one.
            None => (last - day).max(1),
            Some(_) => 1,
        };
        event.time = minutes.map(|from| {
            let until = until.unwrap_or(from);
            (from, ((last - day) * 1440 + until - from).max(0))
        });
        Some(event)
    }

    fn write(&self, text: &mut String) {
        let mut add = |line: String| {
            // Lines have up to 75 bytes, and go on after a space.
            let mut rest = &*line;
            let mut most = 75;
            while rest.len() > most {
                let end = (0..=most).rev().find(|at| rest.is_char_boundary(*at)).unwrap_or(most);
                *text += &rest[..end];
                *text += "\r\n ";
                (rest, most) = (&rest[end..], 74);
            }
            *text += rest;
            *text += "\r\n";
        };
        add("BEGIN:VEVENT".into());
        add(format!("UID:{}", self.id));
        add(format!("SUMMARY:{}", escaped(&self.title)));
        if !self.place.is_empty() {
            add(format!("LOCATION:{}", escaped(&self.place)));
        }
        match self.time {
            None => {
                add(format!("DTSTART;VALUE=DATE:{}", moment_text(self.day, None)));
                add(format!("DTEND;VALUE=DATE:{}", moment_text(self.day + self.days, None)));
            }
            Some((from, length)) => {
                let end = from + length;
                add(format!("DTSTART:{}", moment_text(self.day, Some(from))));
                add(format!("DTEND:{}", moment_text(self.day + end / 1440, Some(end % 1440))));
            }
        }
        if let Some(repeat) = self.repeat {
            add(format!("RRULE:{}", repeat.to_text()));
        }
        for day in &self.except {
            let minutes = self.time.map(|(from, _)| from);
            let kind = if minutes.is_none() { ";VALUE=DATE" } else { "" };
            add(format!("EXDATE{kind}:{}", moment_text(*day, minutes)));
        }
        self.rest.iter().cloned().for_each(&mut add);
        add("END:VEVENT".into());
    }

    fn begins(&self, day: i32) -> bool {
        let is_it = match &self.repeat {
            Some(repeat) => repeat.has(self.day, day),
            None => day == self.day,
        };
        is_it && !self.except.contains(&day)
    }

    /// Whether it is on this day, also if it began before.
    pub fn is_on(&self, day: i32) -> bool {
        (0..self.days.clamp(1, 366)).any(|before| self.begins(day - before))
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Agenda {
    pub events: Vec<Event>,
    /// Parts that are no events, such as tasks and time zones, which stay.
    rest: Vec<String>,
}

impl Agenda {
    pub fn path() -> Option<PathBuf> {
        data("calendar.ics")
    }

    pub fn read() -> Self {
        let text = Self::path().and_then(|path| fs::read_to_string(path).ok());
        Self::parse(&text.unwrap_or_default())
    }

    pub fn write(&self) -> io::Result<()> {
        save(&Self::path().ok_or(io::ErrorKind::NotFound)?, &self.to_text())
    }

    pub fn parse(text: &str) -> Self {
        let mut lines: Vec<String> = Vec::new();
        for line in text.lines().map(|line| line.trim_end_matches('\r')) {
            match (line.strip_prefix([' ', '\t']), lines.last_mut()) {
                (Some(rest), Some(last)) => last.push_str(rest),
                _ => lines.push(line.into()),
            }
        }
        let mut agenda = Self::default();
        let mut at = 0;
        while at < lines.len() {
            let Some(kind) = lines[at].strip_prefix("BEGIN:").filter(|it| *it != "VCALENDAR") else {
                at += 1;
                continue;
            };
            let end = format!("END:{kind}");
            let length = lines[at..].iter().position(|line| *line == end);
            let length = length.unwrap_or(lines.len() - at - 1);
            let part = &lines[at..=at + length];
            let event = match kind {
                "VEVENT" if length > 0 => Event::parse(&part[1..length]),
                _ => None,
            };
            match event {
                Some(event) => agenda.events.push(event),
                None => agenda.rest.extend_from_slice(part),
            }
            at += length + 1;
        }
        agenda
    }

    pub fn to_text(&self) -> String {
        let start = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Ristux//Calendar//EN\r\n";
        let mut text = String::from(start);
        for line in &self.rest {
            text += line;
            text += "\r\n";
        }
        self.events.iter().for_each(|event| event.write(&mut text));
        text + "END:VCALENDAR\r\n"
    }

    /// The places of the events of a day, in the order of their times.
    pub fn on(&self, day: i32) -> Vec<usize> {
        let events = self.events.iter().enumerate();
        let mut found: Vec<usize> =
            events.filter(|(_, event)| event.is_on(day)).map(|(at, _)| at).collect();
        found.sort_by_key(|at| self.events[*at].time.map_or(-1, |(from, _)| from));
        found
    }

    /// What begins in the minutes after one and up to another, counted from the start of 1970 in
    /// the time of the user.
    pub fn between(&self, after: i64, until: i64) -> Vec<&Event> {
        let days = after.div_euclid(1440)..=until.div_euclid(1440);
        let found = days.flat_map(|day| {
            self.events.iter().filter(move |event| {
                let begin = event.time.map(|(from, _)| day * 1440 + i64::from(from));
                begin.is_some_and(|it| it > after && it <= until) && event.begins(day as i32)
            })
        });
        found.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_are_counted() {
        assert_eq!(day_number(1970, 0, 1), 0);
        assert_eq!(day_number(2026, 11, 28), 20_815);
        for number in [-800_000, -1, 0, 59, 60, 11_016, 11_017, 20_815, 1_000_000] {
            let (year, month, day) = date(number);
            assert_eq!(day_number(year, month, day), number);
        }
        assert_eq!(date(day_number(2028, 1, 29)), (2028, 1, 29));
    }

    const TEXT: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nSUMMARY:Later\r\nEND:VTODO\r\n\
        BEGIN:VEVENT\r\nUID:1\r\nSUMMARY:Dinner\\, with a very long title that has to go on in the ne\r\n xt line ñ\r\n\
        DTSTART:20261230T200000\r\nDTEND:20261230T213000\r\nBEGIN:VALARM\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\nEND:VEVENT\r\n\
        BEGIN:VEVENT\r\nUID:2\r\nSUMMARY:Holidays\r\nDTSTART;VALUE=DATE:20261231\r\nDTEND;VALUE=DATE:20270103\r\nEND:VEVENT\r\n\
        BEGIN:VEVENT\r\nUID:3\r\nSUMMARY:Sport\r\nDTSTART:20261201T180000\r\nRRULE:FREQ=WEEKLY;INTERVAL=2;COUNT=3\r\n\
        EXDATE:20261215T180000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn files_of_others_stay_whole() {
        let agenda = Agenda::parse(TEXT);
        assert_eq!(agenda.events.len(), 3);
        let dinner = &agenda.events[0];
        assert_eq!(dinner.time, Some((1200, 90)));
        assert!(dinner.title.starts_with("Dinner, with") && dinner.title.ends_with("the next line ñ"));
        let text = agenda.to_text();
        assert_eq!(Agenda::parse(&text), agenda);
        assert!(text.contains("SUMMARY:Later") && text.contains("TRIGGER:-PT5M"));
        assert!(text.lines().all(|line| line.len() <= 75), "{text}");
        // Garbage gives nothing, and does not stop anything.
        for text in ["", "BEGIN:VEVENT", "END:X\nBEGIN:VEVENT\nx\nEND:VEVENT", "BEGIN:VEVENT\nDTSTART:9\nEND:VEVENT"] {
            assert_eq!(Agenda::parse(text).events, []);
        }
    }

    #[test]
    fn events_are_on_their_days() {
        let agenda = Agenda::parse(TEXT);
        let on = |month, day| agenda.on(day_number(2026, month, day));
        assert_eq!(on(11, 30), [0]);
        assert_eq!(on(11, 31), [1]);
        assert_eq!(agenda.on(day_number(2027, 0, 2)), [1]);
        assert_eq!(agenda.on(day_number(2027, 0, 3)), [0; 0]);
        // Every second week three times, without the second time.
        assert_eq!((on(11, 1), on(11, 8), on(11, 15), on(11, 29)), (vec![2], vec![], vec![], vec![2]));
        assert_eq!(agenda.on(day_number(2027, 0, 12)), [0; 0]);

        let evening = i64::from(day_number(2026, 11, 30)) * 1440 + 1200;
        assert_eq!(agenda.between(evening - 10, evening - 1).len(), 0);
        assert_eq!(agenda.between(evening - 1, evening).len(), 1);
        assert_eq!(agenda.between(evening, evening + 100).len(), 0);
    }

    #[test]
    fn months_and_years_repeat() {
        let repeat = |every| Repeat { every, interval: 1, until: Some(day_number(2030, 0, 1)), count: None };
        let first = day_number(2026, 0, 31);
        let has = |every, year, month, day| repeat(every).has(first, day_number(year, month, day));
        assert!(has(Every::Month, 2026, 2, 31) && !has(Every::Month, 2026, 2, 30));
        assert!(has(Every::Year, 2029, 0, 31) && !has(Every::Year, 2030, 0, 31));
        assert!(!has(Every::Day, 2026, 0, 30) && has(Every::Day, 2026, 1, 1));
        // What this does not know stays as it is, and the event is there once.
        let text = "BEGIN:VEVENT\nDTSTART:20261201\nRRULE:FREQ=WEEKLY;BYDAY=MO,TU\nEND:VEVENT\n";
        let agenda = Agenda::parse(text);
        assert_eq!(agenda.events[0].repeat, None);
        assert!(agenda.to_text().contains("BYDAY=MO,TU"));
    }
}
