//! `uuidgen`, `cal`, and `hostnamectl`.

use std::fmt::Write;
use std::fs;
use std::io::{self, IsTerminal, Read};

use ristux_programs::{args::Known, dates, describe};

use crate::{Outcome, options, shown};

const UUIDGEN_HELP: &str = "\
Usage: uuidgen [OPTION]...
Make a new number that nobody else has.

  -r, --random   from random numbers (default)
  -7, --time-v7  one that begins with the time, so that newer ones come later
  -C, --count N  make N of them
";

const UUIDGEN: Known = Known {
    short: "r7tC:hV",
    long: &[
        ("random", 'r'),
        ("time-v7", '7'),
        ("time", 't'),
        ("count=", 'C'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn uuidgen() -> Outcome {
    let Some(found) = options(&UUIDGEN, "uuidgen", UUIDGEN_HELP)? else {
        return Ok(0);
    };
    if found.has('t') {
        let text = "numbers with the address of the network card are not made here: use --time-v7";
        return Err((1, text.into()));
    }
    let count = match found.value('C').map(shown) {
        Some(text) => text
            .parse()
            .map_err(|_| (1, format!("invalid count argument: '{text}'")))?,
        None => 1,
    };
    let random = fs::File::open("/dev/urandom");
    let mut random = random.map_err(|err| (1, format!("/dev/urandom: {}", describe(&err))))?;
    for _ in 0..count {
        let mut bytes = [0; 16];
        let read = random.read_exact(&mut bytes);
        read.map_err(|err| (1, describe(&err)))?;
        let mut version = 4;
        if found.has('7') {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
            let millis = now.unwrap_or_default().as_millis() as u64;
            bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
            version = 7;
        }
        bytes[6] = bytes[6] & 0xf | version << 4;
        bytes[8] = bytes[8] & 0x3f | 0x80;
        let mut text = String::new();
        for (index, byte) in bytes.iter().enumerate() {
            if [4, 6, 8, 10].contains(&index) {
                text.push('-');
            }
            let _ = write!(text, "{byte:02x}");
        }
        println!("{text}");
    }
    Ok(0)
}

const CAL_HELP: &str = "\
Usage: cal [OPTION]... [[[DAY] MONTH] YEAR]
Show a calendar. MONTH can be a name.

  -1, --one        only one month (default)
  -3, --three      also the one before and the one after
  -n, --months N   that many months
  -A N, -B N       also N months after or before it
  -s, --sunday     weeks begin on Sunday (default)
  -m, --monday     weeks begin on Monday
  -j, --julian     number the days from the first of January
  -w, --week       show the numbers of the weeks
  -y, --year       the whole year
  -Y, --twelve     the next twelve months
";

const CAL: Known = Known {
    short: "13n:A:B:smjwyYShV",
    long: &[
        ("one", '1'),
        ("three", '3'),
        ("months=", 'n'),
        ("sunday", 's'),
        ("monday", 'm'),
        ("julian", 'j'),
        ("week", 'w'),
        ("year", 'y'),
        ("twelve", 'Y'),
        ("span", 'S'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The number of a day, counted from the first one of the year 1. The calendar changed in
/// September 1752, as `cal` has always shown it.
fn day_number(year: i64, month: i64, day: i64) -> i64 {
    let is_new = (year, month, day) >= (1752, 9, 14);
    let before = year - 1;
    let leap_days = match is_new {
        true => before / 4 - before / 100 + before / 400,
        false => before / 4 - 2,
    };
    let days: i64 = (1..month).map(|month| days_in(year, month)).sum();
    let gap = if is_new && (year, month) > (1752, 9) && year == 1752 {
        11
    } else {
        0
    };
    // `days_in` counts only 19 days for that month.
    before * 365 + leap_days + days + gap + day
}

fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0 || year < 1753)
}

fn days_in(year: i64, month: i64) -> i64 {
    match month {
        2 => 28 + i64::from(is_leap(year)),
        4 | 6 | 11 => 30,
        9 if year == 1752 => 19,
        9 => 30,
        _ => 31,
    }
}

struct Style {
    from_monday: bool,
    in_year: bool,
    weeks: bool,
    /// The day that is marked.
    today: (i64, i64, i64),
    is_colored: bool,
}

impl Style {
    fn width(&self) -> usize {
        let day = if self.in_year { 3 } else { 2 };
        7 * day + 6 + if self.weeks { 3 } else { 0 }
    }

    /// The number of a week: as ISO says, or the first one with a day of the year.
    fn week(&self, year: i64, month: i64, day: i64) -> i64 {
        let number = day_number(year, month, day);
        let first = day_number(year, 1, 1);
        if !self.from_monday {
            return (number - first + first.rem_euclid(7)) / 7 + 1;
        }
        // The week belongs to the year of its Thursday.
        let thursday = number - (number - 1).rem_euclid(7) + 3;
        let start = |year: i64| {
            let fourth = day_number(year, 1, 4);
            fourth - (fourth - 1).rem_euclid(7)
        };
        match thursday {
            day if day < first => (number - start(year - 1)) / 7 + 1,
            day if day >= day_number(year + 1, 1, 1) => 1,
            _ => (number - start(year)) / 7 + 1,
        }
    }

    /// A title, the names of the days, and six weeks.
    fn month(&self, year: i64, month: i64, has_year: bool) -> Vec<String> {
        let size = if self.in_year { 3 } else { 2 };
        let width = self.width();
        let name = MONTHS[month as usize - 1];
        let title = if has_year {
            format!("{name} {year}")
        } else {
            name.to_owned()
        };
        let left = (width - title.len().min(width)) / 2;
        let mut lines = vec![format!("{:<width$}", format!("{:left$}{title}", ""))];
        let mut names = ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"];
        if self.from_monday {
            names.rotate_left(1);
        }
        let names: Vec<String> = names.iter().map(|it| format!("{it:>size$}")).collect();
        let margin = if self.weeks { "   " } else { "" };
        lines.push(format!("{margin}{}", names.join(" ")));
        // Day 1 of year 1 was a Saturday in this count.
        let mut days: Vec<i64> = (1..=if month == 9 && year == 1752 {
            30
        } else {
            days_in(year, month)
        })
            .collect();
        if (year, month) == (1752, 9) {
            days.retain(|day| !(3..14).contains(day));
        }
        let weekday = |day: i64| {
            let number = day_number(year, month, day);
            (number - i64::from(self.from_monday)).rem_euclid(7) as usize
        };
        let mut rows: Vec<[Option<i64>; 7]> = vec![[None; 7]];
        for day in days {
            let column = weekday(day);
            if column == 0
                && rows
                    .last()
                    .is_some_and(|row| row.iter().any(Option::is_some))
            {
                rows.push([None; 7]);
            }
            if let Some(row) = rows.last_mut() {
                row[column] = Some(day);
            }
        }
        rows.resize(6, [None; 7]);
        for row in rows {
            let mut line = String::new();
            if self.weeks {
                let first = row.iter().flatten().next();
                match first {
                    Some(day) => {
                        let _ = write!(line, "{:>2} ", self.week(year, month, *day));
                    }
                    None => line.push_str("   "),
                }
            }
            for (column, day) in row.iter().enumerate() {
                if column > 0 {
                    line.push(' ');
                }
                let text = match day {
                    Some(day) if self.in_year => {
                        let number = day_number(year, month, *day) - day_number(year, 1, 1) + 1;
                        format!("{number:>size$}")
                    }
                    Some(day) => format!("{day:>size$}"),
                    None => " ".repeat(size),
                };
                let is_today = day.is_some_and(|day| (year, month, day) == self.today);
                match is_today && self.is_colored {
                    true => {
                        let _ = write!(line, "\x1b[7m{text}\x1b[27m");
                    }
                    false => line.push_str(&text),
                }
            }
            lines.push(line);
        }
        lines
    }
}

pub fn cal() -> Outcome {
    let Some(found) = options(&CAL, "cal", CAL_HELP)? else {
        return Ok(0);
    };
    let now = dates::parts(dates::now(), false);
    let today = (
        i64::from(now.tm_year) + 1900,
        i64::from(now.tm_mon) + 1,
        i64::from(now.tm_mday),
    );
    let words: Vec<String> = found.rest.iter().map(|it| shown(it)).collect();
    let month_of = |text: &str| {
        let lower = text.to_lowercase();
        let named = MONTHS
            .iter()
            .position(|name| lower.len() >= 3 && name.to_lowercase().starts_with(&lower));
        let number = text.parse().ok().or(named.map(|index| index as i64 + 1));
        number
            .filter(|month| (1..=12).contains(month))
            .ok_or((1, "illegal month value: use 1-12".into()))
    };
    let year_of = |text: &str| {
        let year = text.parse().ok().filter(|year| (1..=9999).contains(year));
        year.ok_or((1, "illegal year value: use positive integer".to_owned()))
    };
    let mut is_year = found.has('y');
    let (mut year, mut month, mut day) = today;
    match &words[..] {
        [] => {}
        [one] => match one.parse::<i64>() {
            Err(_) => month = month_of(one)?,
            Ok(_) => {
                year = year_of(one)?;
                is_year = true;
            }
        },
        [first, second] => (month, year) = (month_of(first)?, year_of(second)?),
        [first, second, third] => {
            (month, year) = (month_of(second)?, year_of(third)?);
            day = first.parse().unwrap_or(0);
            if !(1..=days_in(year, month)).contains(&day) {
                return Err((
                    1,
                    format!("illegal day value: use 1-{}", days_in(year, month)),
                ));
            }
        }
        _ => {
            return Err((
                1,
                "bad usage\nTry 'cal --help' for more information.".into(),
            ));
        }
    }
    let style = Style {
        from_monday: found.has('m'),
        in_year: found.has('j'),
        weeks: found.has('w'),
        today: if words.len() == 3 {
            (year, month, day)
        } else {
            today
        },
        is_colored: io::stdout().is_terminal(),
    };
    let mut count = match found.value('n').map(shown) {
        Some(text) => text
            .parse()
            .map_err(|_| (1, format!("invalid month argument: '{text}'")))?,
        None => 1,
    };
    // Months are counted from the first one of the year 0.
    let mut first = year * 12 + month - 1;
    if found.has('3') {
        (first, count) = (first - 1, 3);
    } else if is_year {
        (first, count) = (year * 12, 12);
    } else if found.has('Y') {
        count = 12;
    }
    let columns = if style.in_year { 2 } else { 3 };
    if is_year {
        let title = year.to_string();
        println!(
            "{}{title}",
            " ".repeat((style.width() * columns - title.len()) / 2)
        );
    }
    let months = |first: i64, count: i64| (first..first + count).collect::<Vec<_>>();
    for (letter, is_after) in [('A', true), ('B', false)] {
        if let Some(text) = found.value(letter).map(shown) {
            let more: i64 = text
                .parse()
                .map_err(|_| (1, format!("invalid month argument: '{text}'")))?;
            count += more;
            first -= if is_after { 0 } else { more };
        }
    }
    for (index, group) in months(first, count).chunks(columns).enumerate() {
        if index > 0 && is_year {
            println!();
        }
        let blocks: Vec<Vec<String>> = group
            .iter()
            .map(|it| style.month(it.div_euclid(12), it.rem_euclid(12) + 1, !is_year))
            .collect();
        for line in 0..8 {
            let parts: Vec<&str> = blocks.iter().map(|block| block[line].as_str()).collect();
            println!("{}  ", parts.join("  "));
        }
    }
    Ok(0)
}

const HOSTNAMECTL_HELP: &str = "\
Usage: hostnamectl [status | hostname [NAME]]
Show what this computer is, or show or set its name.

  --static     only the name in /etc/hostname
  --transient  only the name that is used now
";

const HOSTNAMECTL: Known = Known {
    short: "h",
    long: &[
        ("static", 's'),
        ("transient", 't'),
        ("no-ask-password", 'n'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn hostnamectl() -> Outcome {
    let Some(found) = options(&HOSTNAMECTL, "hostnamectl", HOSTNAMECTL_HELP)? else {
        return Ok(0);
    };
    let read = |path: &str| {
        fs::read_to_string(path)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let now = "/proc/sys/kernel/hostname";
    let words: Vec<String> = found.rest.iter().map(|it| shown(it)).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let name = match words[..] {
        [] | ["status"] => None,
        ["hostname"] => {
            println!(
                "{}",
                read(if found.has('s') { "/etc/hostname" } else { now })
            );
            return Ok(0);
        }
        ["hostname" | "set-hostname", name] => Some(name),
        [other, ..] => return Err((1, format!("Unknown command verb '{other}'."))),
    };
    if let Some(name) = name {
        let fits = |it: char| it.is_ascii_alphanumeric() || "-.".contains(it);
        if name.is_empty()
            || name.len() > 64
            || !name.chars().all(fits)
            || name.starts_with(['-', '.'])
        {
            return Err((1, format!("Invalid hostname '{name}'")));
        }
        let is_every = !found.has('s') && !found.has('t');
        let write = |path: &str, text: String| {
            let result = fs::write(path, text);
            result.map_err(|err| (1, format!("Could not set the name: {}", describe(&err))))
        };
        if is_every || found.has('s') {
            write("/etc/hostname", format!("{name}\n"))?;
        }
        if is_every || found.has('t') {
            let hosts = fs::read_to_string("/etc/hosts").unwrap_or_default();
            write("/etc/hosts", ristux_programs::hosts_with_own_name(&hosts, name))?;
        }
        if is_every || found.has('t') {
            write(now, name.into())?;
        }
        return Ok(0);
    }
    let release = read("/etc/os-release");
    let system = release
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="));
    let system = system.unwrap_or_default().trim_matches('"').to_owned();
    let fixed = read("/etc/hostname");
    println!(
        "   Static hostname: {}",
        if fixed.is_empty() { "(unset)" } else { &fixed }
    );
    if read(now) != fixed {
        println!("Transient hostname: {}", read(now));
    }
    println!("  Operating System: {system}");
    println!(
        "            Kernel: Linux {}",
        read("/proc/sys/kernel/osrelease")
    );
    println!(
        "      Architecture: {}",
        std::env::consts::ARCH.replace('_', "-")
    );
    Ok(0)
}
