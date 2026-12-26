//! Tables with times and commands.

use std::ops::RangeInclusive;

use ristux_programs::dates;

/// When something runs. Each field has a bit for each number that fits.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Times {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// With two fields for the day, one of them has to fit. With one, only this one counts.
    any_day: bool,
    any_weekday: bool,
    /// Whether it names an hour and a minute. Such a command runs once a day, also when the clocks
    /// change.
    pub is_fixed: bool,
    /// Only when the computer starts.
    pub at_start: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub times: Times,
    /// Only in the tables of the system.
    pub user: Option<String>,
    pub command: String,
    pub input: Option<String>,
    pub environment: Vec<(String, String)>,
}

/// What is wrong, and in which line.
pub type Wrong = (usize, &'static str);

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// Short names for usual times.
const NAMES: [(&str, &str); 7] = [
    ("@yearly", "0 0 1 1 *"),
    ("@annually", "0 0 1 1 *"),
    ("@monthly", "0 0 1 * *"),
    ("@weekly", "0 0 * * 0"),
    ("@daily", "0 0 * * *"),
    ("@midnight", "0 0 * * *"),
    ("@hourly", "0 * * * *"),
];

/// Reads a list such as `1-10/2,30`.
fn field(text: &str, range: RangeInclusive<u32>, names: &[&str]) -> Option<u64> {
    let number = |text: &str| {
        let name = names
            .iter()
            .position(|name| text.eq_ignore_ascii_case(name));
        let found = match name {
            Some(index) => index as u32 + range.start(),
            None if text.bytes().all(|byte| byte.is_ascii_digit()) => text.parse().ok()?,
            None => return None,
        };
        range.contains(&found).then_some(found)
    };
    // Sunday has two numbers, so a range of days can go beyond the end of the week.
    let is_week = names.len() == WEEKDAYS.len();
    let mut bits = 0;
    for part in text.split(',') {
        let (part, step) = match part.split_once('/') {
            Some((part, step)) => (part, step.parse::<u32>().ok().filter(|step| *step > 0)?),
            None => (part, 1),
        };
        let (first, last) = match part.split_once('-') {
            _ if part == "*" => (*range.start(), *range.end()),
            Some((first, last)) => (number(first)?, number(last)?),
            // `5/10` begins at 5.
            None if step > 1 => (number(part)?, *range.end()),
            None => (number(part)?, number(part)?),
        };
        let last = if is_week && last < first {
            last + 7
        } else {
            last
        };
        if last < first {
            return None;
        }
        for number in (first..=last).step_by(step as usize) {
            bits |= 1 << if is_week { number % 7 } else { number };
        }
    }
    Some(bits)
}

impl Times {
    fn parse(fields: [&str; 5]) -> Result<Self, &'static str> {
        let [minute, hour, day, month, weekday] = fields;
        let is_any = |text: &str| text.starts_with('*');
        Ok(Self {
            minutes: field(minute, 0..=59, &[]).ok_or("bad minute")?,
            hours: field(hour, 0..=23, &[]).ok_or("bad hour")?,
            days: field(day, 1..=31, &[]).ok_or("bad day-of-month")?,
            months: field(month, 1..=12, &MONTHS).ok_or("bad month")?,
            weekdays: field(weekday, 0..=7, &WEEKDAYS).ok_or("bad day-of-week")?,
            any_day: is_any(day),
            any_weekday: is_any(weekday),
            is_fixed: !is_any(minute) && !is_any(hour),
            at_start: false,
        })
    }

    /// Whether this is a time for it. `wall` is what a clock shows, as if it were UTC.
    fn fits(&self, wall: i64) -> bool {
        let parts = dates::parts(wall, true);
        let has = |bits: u64, number: i32| bits >> number & 1 != 0;
        let (day, weekday) = (
            has(self.days, parts.tm_mday),
            has(self.weekdays, parts.tm_wday),
        );
        let is_day = match self.any_day || self.any_weekday {
            true => day && weekday,
            false => day || weekday,
        };
        !self.at_start
            && is_day
            && has(self.minutes, parts.tm_min)
            && has(self.hours, parts.tm_hour)
            && has(self.months, parts.tm_mon + 1)
    }

    /// Whether it runs in the minute that begins at `time`. `offset` says how far the clocks are
    /// from UTC at a time.
    pub fn is_due(&self, time: i64, offset: impl Fn(i64) -> i64) -> bool {
        const MOST_CHANGE: i64 = 3 * 3600;
        let own = offset(time);
        if !self.is_fixed {
            return self.fits(time + own);
        }
        // Clocks that went forward have left out some minutes, whose turn it is now.
        let gap = own - offset(time - 60);
        if gap > 0 && gap <= MOST_CHANGE {
            let mut missed = (time + own - gap..=time + own).step_by(60);
            return missed.any(|wall| self.fits(wall));
        }
        // Clocks that went back show some minutes for the second time.
        let before = offset(time - MOST_CHANGE);
        let first = time + own - before;
        if own < before && offset(first) == before {
            return false;
        }
        self.fits(time + own)
    }
}

/// Takes a word, and gives what comes after it.
fn word(text: &str) -> (&str, &str) {
    let text = text.trim_start_matches([' ', '\t']);
    text.split_at(text.find([' ', '\t']).unwrap_or(text.len()))
}

/// `NAME=value`, where both can have quotes.
fn variable(line: &str) -> Option<(String, String)> {
    let (name, value) = line.split_once('=')?;
    let clean = |text: &str| {
        let text = text.trim();
        let is_quoted =
            |mark: char| text.len() > 1 && text.starts_with(mark) && text.ends_with(mark);
        match ['"', '\''].into_iter().any(is_quoted) {
            true => text[1..text.len() - 1].to_owned(),
            false => text.to_owned(),
        }
    };
    let name = clean(name);
    let is_name = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let is_right = !name.is_empty() && name.bytes().all(is_name);
    (is_right && !name.as_bytes()[0].is_ascii_digit()).then(|| (name, clean(value)))
}

/// The command, and what it gets as its input: everything after the first `%`.
fn split_input(text: &str) -> (String, Option<String>) {
    let (mut command, mut input) = (String::new(), None::<String>);
    let mut letters = text.chars().peekable();
    while let Some(letter) = letters.next() {
        let is_escaped = letter == '\\' && letters.peek() == Some(&'%');
        let letter = if is_escaped {
            letters.next().unwrap_or('%')
        } else {
            letter
        };
        match &mut input {
            None if letter == '%' && !is_escaped => input = Some(String::new()),
            None => command.push(letter),
            Some(input) if letter == '%' && !is_escaped => input.push('\n'),
            Some(input) => input.push(letter),
        }
    }
    (command, input.map(|input| input + "\n"))
}

/// Reads a table. Those of the system also say who runs a command.
pub fn parse(text: &str, has_users: bool) -> Result<Vec<Entry>, Wrong> {
    let mut entries = Vec::new();
    let mut environment: Vec<(String, String)> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let wrong = |what| (index + 1, what);
        let line = line.trim_start_matches([' ', '\t']);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.contains('\0') {
            return Err(wrong("bad command"));
        }
        if !line.starts_with(|first: char| first.is_ascii_digit() || "*@".contains(first)) {
            let (name, value) = variable(line).ok_or(wrong("bad minute"))?;
            environment.retain(|(own, _)| *own != name);
            environment.push((name, value));
            continue;
        }
        let mut rest = line;
        let mut next = || {
            let (own, after) = word(rest);
            rest = after;
            own
        };
        let first = next();
        let name = NAMES
            .iter()
            .find(|(name, _)| first.eq_ignore_ascii_case(name));
        let times = if first.eq_ignore_ascii_case("@reboot") {
            Times {
                at_start: true,
                ..Times::default()
            }
        } else if let Some((_, usual)) = name {
            let mut parts = usual.split(' ');
            Times::parse([(); 5].map(|()| parts.next().unwrap_or("*"))).map_err(wrong)?
        } else if first.starts_with('@') {
            return Err(wrong("bad time specifier"));
        } else {
            Times::parse([first, next(), next(), next(), next()]).map_err(wrong)?
        };
        let user = has_users.then(|| next().to_owned());
        if user.as_ref().is_some_and(String::is_empty) {
            return Err(wrong("bad username"));
        }
        let (command, input) = split_input(rest.trim_start_matches([' ', '\t']));
        if command.trim().is_empty() {
            return Err(wrong("bad command"));
        }
        entries.push(Entry {
            times,
            user,
            command,
            input,
            environment: environment.clone(),
        });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn times(text: &str) -> Times {
        parse(&format!("{text} x\n"), false)
            .unwrap()
            .remove(0)
            .times
    }

    /// A time of the clock.
    fn at(day: i64, hour: i64, minute: i64) -> i64 {
        // Monday, 2026-03-23
        const START: i64 = 1_774_224_000;
        START + day * 86_400 + hour * 3600 + minute * 60
    }

    #[test]
    fn fields_have_lists_ranges_and_names() {
        let bits = |numbers: &[u32]| Some(numbers.iter().fold(0, |all, it| all | 1 << it));
        assert_eq!(field("1-10/3,30", 0..=59, &[]), bits(&[1, 4, 7, 10, 30]));
        assert_eq!(field("*/20", 0..=59, &[]), bits(&[0, 20, 40]));
        assert_eq!(field("5/20", 0..=59, &[]), bits(&[5, 25, 45]));
        assert_eq!(field("jan,FEB-apr", 1..=12, &MONTHS), bits(&[1, 2, 3, 4]));
        for (text, days) in [
            ("sat-sun", &[6, 0][..]),
            ("5-7", &[5, 6, 0]),
            ("7", &[0]),
            ("mon", &[1]),
        ] {
            assert_eq!(field(text, 0..=7, &WEEKDAYS), bits(days), "{text}");
        }
        for text in [
            "",
            "60",
            "5-1",
            "*/0",
            "1,,2",
            "-5",
            "+5",
            "a",
            "1-",
            "1/x",
            "99999999999",
        ] {
            assert_eq!(field(text, 0..=59, &[]), None, "{text}");
        }
    }

    #[test]
    fn times_fit() {
        for (text, time, wanted) in [
            ("30 4 * * *", at(0, 4, 30), true),
            ("30 4 * * *", at(0, 4, 31), false),
            ("30 4 * * 1", at(0, 4, 30), true),
            ("30 4 * * 1", at(1, 4, 30), false),
            // One of the days is enough
            ("0 0 24 * 1", at(0, 0, 0), true),
            ("0 0 24 * 1", at(1, 0, 0), true),
            ("0 0 24 * 1", at(2, 0, 0), false),
            ("0 0 24 * *", at(0, 0, 0), false),
            ("0 0 * apr *", at(0, 0, 0), false),
            ("0 0 * apr *", at(10, 0, 0), true),
            ("@hourly", at(3, 7, 0), true),
            ("@reboot", at(0, 0, 0), false),
        ] {
            assert_eq!(times(text).is_due(time, |_| 0), wanted, "{text} {time}");
        }
    }

    /// Counts how often something runs in a day whose clocks change.
    fn count(text: &str, change: i64, before: i64, after: i64) -> usize {
        let times = times(text);
        let offset = |time| if time < change { before } else { after };
        let hours = change - 12 * 3600..change + 12 * 3600;
        hours
            .step_by(60)
            .filter(|time| times.is_due(*time, offset))
            .count()
    }

    #[test]
    fn clocks_that_change() {
        // At 2:00 it becomes 3:00.
        let change = at(6, 1, 0);
        assert_eq!(count("30 2 * * *", change, 3600, 7200), 1);
        assert_eq!(count("0 3 * * *", change, 3600, 7200), 1);
        assert_eq!(count("0 2,3 * * *", change, 3600, 7200), 1);
        assert_eq!(count("30 * * * *", change, 3600, 7200), 24);
        // At 3:00 it becomes 2:00.
        assert_eq!(count("30 2 * * *", change, 7200, 3600), 1);
        assert_eq!(count("0 3 * * *", change, 7200, 3600), 1);
        assert_eq!(count("0 2 * * *", change, 7200, 3600), 1);
        assert_eq!(count("30 * * * *", change, 7200, 3600), 24);
    }

    #[test]
    fn tables() {
        let text = "# x\nA=1\n B = \"two \"\n* * * * * echo a%b\\%%c\nA=\n\t@daily  run it \n";
        let found = parse(text, false).unwrap();
        assert_eq!(
            (&*found[0].command, found[0].input.as_deref()),
            ("echo a", Some("b%\nc\n"))
        );
        let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        assert_eq!(found[0].environment, [pair("A", "1"), pair("B", "two ")]);
        assert_eq!(found[1].environment, [pair("B", "two "), pair("A", "")]);
        assert_eq!(found[1].command, "run it ");
        let found = parse("1 2 3 4 5 root cd / && x\n", true).unwrap();
        assert_eq!(
            (found[0].user.as_deref(), &*found[0].command),
            (Some("root"), "cd / && x")
        );
        for (text, line, why) in [
            ("\n60 * * * * x", 2, "bad minute"),
            ("* 24 * * * x", 1, "bad hour"),
            ("* * 0 * * x", 1, "bad day-of-month"),
            ("* * * 13 * x", 1, "bad month"),
            ("* * * * 8 x", 1, "bad day-of-week"),
            ("* * * * *", 1, "bad command"),
            ("* * * * * %in", 1, "bad command"),
            ("@never x", 1, "bad time specifier"),
            ("what", 1, "bad minute"),
            ("1x=2", 1, "bad minute"),
        ] {
            assert_eq!(parse(text, false), Err((line, why)), "{text}");
        }
        assert_eq!(parse("* * * * *\n", true), Err((1, "bad username")));
    }
}
