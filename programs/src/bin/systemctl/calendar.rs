//! Times of the calendar in the way of systemd, such as `Mon..Fri *-*-* 08:30:00`.

use ristux_programs::dates;

const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
/// What does not come until then never comes, such as the 30th of February.
const LAST_YEAR: i32 = 2199;

/// Which numbers a part of a time can have.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Part {
    Any,
    /// First, last, and how far apart. Without a last one, there is no end.
    Some(Vec<(i32, Option<i32>, i32)>),
}

impl Part {
    /// `least` and `most` are what the part can be at all.
    fn read(text: &str, least: i32, most: i32) -> Option<Self> {
        if text == "*" {
            return Some(Self::Any);
        }
        let number = |text: &str| {
            let is_number = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
            let number = text.parse::<i32>().ok().filter(|_| is_number)?;
            (least..=most).contains(&number).then_some(number)
        };
        let range = |text: &str| {
            let (range, step) = match text.split_once('/') {
                Some((range, step)) => (range, Some(step.parse::<i32>().ok()?)),
                None => (text, None),
            };
            let (first, last) = match range.split_once("..") {
                Some((first, last)) => (number(first)?, Some(number(last)?)),
                None if range == "*" => (least, None),
                // `5/10` goes on until the end, and `5` is only this one.
                None => {
                    let first = number(range)?;
                    (first, step.is_none().then_some(first))
                }
            };
            let is_fine = step.is_none_or(|step| step > 0) && last.is_none_or(|last| last >= first);
            is_fine.then_some((first, last, step.unwrap_or(1)))
        };
        text.split(',')
            .map(range)
            .collect::<Option<_>>()
            .map(Self::Some)
    }

    fn has(&self, number: i32) -> bool {
        match self {
            Self::Any => true,
            Self::Some(ranges) => ranges.iter().any(|(first, last, step)| {
                number >= *first
                    && last.is_none_or(|last| number <= last)
                    && (number - first) % step == 0
            }),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Calendar {
    /// As bits, from Sunday on.
    weekdays: u8,
    year: Part,
    month: Part,
    day: Part,
    hour: Part,
    minute: Part,
    second: Part,
    is_utc: bool,
}

fn weekdays(text: &str) -> Option<u8> {
    let day = |text: &str| {
        let text = text.to_ascii_lowercase();
        let long = [
            "sunday",
            "monday",
            "tuesday",
            "wednesday",
            "thursday",
            "friday",
            "saturday",
        ];
        let mut names = DAYS.iter().zip(long);
        names.position(|(short, long)| text == *short || text == long)
    };
    let mut found = 0;
    for part in text.split(',').filter(|part| !part.is_empty()) {
        let (first, last) = match part.split_once("..") {
            Some((first, last)) => (day(first)?, day(last)?),
            None => (day(part)?, day(part)?),
        };
        // `Sat..Mon` goes over the end of the week.
        let mut at = first;
        loop {
            found |= 1 << at;
            if at == last {
                break;
            }
            at = (at + 1) % 7;
        }
    }
    (found != 0).then_some(found)
}

impl Calendar {
    pub fn read(text: &str) -> Option<Self> {
        let text = match text.trim().to_ascii_lowercase().as_str() {
            "minutely" => "*-*-* *:*:00",
            "hourly" => "*-*-* *:00:00",
            "daily" | "midnight" => "*-*-* 00:00:00",
            "weekly" => "Mon *-*-* 00:00:00",
            "monthly" => "*-*-01 00:00:00",
            "quarterly" => "*-01,04,07,10-01 00:00:00",
            "semiannually" => "*-01,07-01 00:00:00",
            "yearly" | "annually" => "*-01-01 00:00:00",
            _ => text.trim(),
        };
        let mut words: Vec<_> = text.split_whitespace().collect();
        let is_utc = words.last() == Some(&"UTC");
        if is_utc {
            words.pop();
        }
        let mut words = words.into_iter().peekable();
        let has_days = |word: &&str| word.starts_with(|letter: char| letter.is_ascii_alphabetic());
        let weekdays = match words.next_if(has_days) {
            Some(word) => weekdays(word)?,
            None => 0x7f,
        };
        let (year, month, day) = match words.next_if(|word| word.contains('-')) {
            None => ("*", "*", "*"),
            Some(word) => {
                let parts: Vec<_> = word.split('-').collect();
                match parts[..] {
                    [year, month, day] => (year, month, day),
                    [month, day] => ("*", month, day),
                    _ => return None,
                }
            }
        };
        let (hour, minute, second) = match words.next() {
            None => ("0", "0", "0"),
            Some(word) => {
                let parts: Vec<_> = word.split(':').collect();
                match parts[..] {
                    [hour, minute, second] => (hour, minute, second),
                    [hour, minute] => (hour, minute, "0"),
                    _ => return None,
                }
            }
        };
        if words.next().is_some() {
            return None;
        }
        Some(Self {
            weekdays,
            year: Part::read(year, 1970, 9999)?,
            month: Part::read(month, 1, 12)?,
            day: Part::read(day, 1, 31)?,
            hour: Part::read(hour, 0, 23)?,
            minute: Part::read(minute, 0, 59)?,
            second: Part::read(second, 0, 59)?,
            is_utc,
        })
    }

    /// The next day that can be one of these, if this one is not: the first one of another year or
    /// month when all others of this one are wrong, too.
    fn other_day(&self, day: &libc::tm) -> Option<libc::tm> {
        let mut next = *day;
        if !self.year.has(day.tm_year + 1900) {
            (next.tm_year, next.tm_mon, next.tm_mday) = (day.tm_year + 1, 0, 1);
        } else if !self.month.has(day.tm_mon + 1) {
            (next.tm_mon, next.tm_mday) = (day.tm_mon + 1, 1);
        } else if self.weekdays & 1 << day.tm_wday == 0 || !self.day.has(day.tm_mday) {
            next.tm_mday += 1;
        } else {
            return None;
        }
        (next.tm_hour, next.tm_min, next.tm_sec) = (0, 0, 0);
        next.tm_isdst = -1;
        Some(next)
    }

    /// The first of these times after another one.
    ///
    /// It goes on in real time and looks at the clock on the wall, so that days with 23 or 25
    /// hours need no other rules than these: what was left out comes right after the gap, and
    /// what comes twice counts once, unless it is meant for each hour.
    pub fn after(&self, time: i64) -> Option<i64> {
        let at = |time: i64| dates::parts(time, self.is_utc);
        let mut time = time + 1;
        loop {
            let parts = at(time);
            if parts.tm_year + 1900 > LAST_YEAR {
                return None;
            }
            if let Some(mut next) = self.other_day(&parts) {
                time = dates::time(&mut next, self.is_utc).max(time + 1);
                continue;
            }
            let is_again = || {
                let before = at(time - 3600);
                self.hour != Part::Any
                    && (before.tm_mday, before.tm_hour) == (parts.tm_mday, parts.tm_hour)
            };
            if !self.hour.has(parts.tm_hour) || is_again() {
                let next = time + 3600 - i64::from(parts.tm_min * 60 + parts.tm_sec);
                let after = at(next);
                let mut gap = parts.tm_hour + 1..after.tm_hour;
                if after.tm_mday == parts.tm_mday && gap.any(|hour| self.hour.has(hour)) {
                    return Some(next);
                }
                time = next;
            } else if !self.minute.has(parts.tm_min) {
                time += i64::from(60 - parts.tm_sec);
            } else if !self.second.has(parts.tm_sec) {
                time += 1;
            } else {
                return Some(time);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-28 15:20:31, a Monday.
    const NOW: i64 = 1_798_471_231;

    fn next(text: &str) -> String {
        let calendar = Calendar::read(&format!("{text} UTC")).expect(text);
        let time = calendar.after(NOW).expect(text);
        let shown = dates::format(b"%a %Y-%m-%d %H:%M:%S", time, &dates::parts(time, true));
        String::from_utf8(shown).unwrap()
    }

    #[test]
    fn the_next_time() {
        for (text, expected) in [
            ("*-*-* *:*:00", "Mon 2026-12-28 15:21:00"),
            ("*:0/15", "Mon 2026-12-28 15:30:00"),
            ("15:20:31", "Tue 2026-12-29 15:20:31"),
            ("15:20:32", "Mon 2026-12-28 15:20:32"),
            ("Sat,Sun 10:00", "Sat 2027-01-02 10:00:00"),
            ("Fri..Mon 08:30", "Fri 2027-01-01 08:30:00"),
            ("*-02-29 12:00", "Tue 2028-02-29 12:00:00"),
            ("2098-02-03 04:05", "Mon 2098-02-03 04:05:00"),
            ("01-15", "Fri 2027-01-15 00:00:00"),
            ("2027-*-01..07/3 6,18:05", "Fri 2027-01-01 06:05:00"),
        ] {
            assert_eq!(next(text), expected, "{text}");
        }
    }

    #[test]
    fn words_stand_for_times() {
        for (word, expected) in [
            ("hourly", 1_798_473_600),
            ("daily", 1_798_502_400),
            ("yearly", 1_798_761_600),
        ] {
            let mut calendar = Calendar::read(word).unwrap();
            calendar.is_utc = true;
            assert_eq!(calendar.after(NOW), Some(expected), "{word}");
        }
    }

    #[test]
    fn some_make_no_sense() {
        for text in [
            "",
            "x",
            "25:00",
            "12:60",
            "Mon Tue 1:00",
            "*-13-01",
            "1:2:3:4",
            "5..3:00",
            "*/0:00",
            "+1:00",
            "2026",
            "Foo 1:00",
        ] {
            let found = Calendar::read(text);
            // Nothing at all is midnight of each day, which no unit writes like this.
            assert!(found.is_none() || text.is_empty(), "{text}: {found:?}");
        }
        assert_eq!(Calendar::read("*-02-30 UTC").unwrap().after(NOW), None);
        assert_eq!(Calendar::read("2020-01-01 UTC").unwrap().after(NOW), None);
    }
}
