//! Time zones: which time clocks show at a place. The files are those of the IANA in the format of
//! RFC 9636, and rules such as `CET-1CEST,M3.5.0,M10.5.0/3` have that of POSIX.

use core::{ffi::CStr, prelude::rust_2021::*, ptr};

use super::{
    alloc::malloc,
    bytes_of,
    dates::{date, days, DAY},
    environment::getenv,
    sync::Lock,
    users::Text,
};
use crate::*;

const LOCAL: &CStr = c"/etc/localtime";
const DIRECTORY: &[u8] = b"/usr/share/zoneinfo/";
const LONGEST: usize = 256;

/// What clocks show during some time.
#[derive(Clone, Copy)]
pub struct Kind {
    /// Seconds that they are ahead of UTC.
    pub offset: i64,
    pub is_summer: bool,
    pub name: *const c_char,
}

impl Kind {
    const UTC: Self = Self {
        offset: 0,
        is_summer: false,
        name: c"UTC".as_ptr(),
    };
}

/// A day of the year on which clocks change.
#[derive(Clone, Copy)]
enum Day {
    /// Counts from 1, and never the 29th of February.
    WithoutLeapDay(i64),
    /// Counts from 0.
    Number(i64),
    /// A month from 1, a week from 1 to 5 for the last, and a day from Sunday.
    Week(i64, i64, i64),
}

impl Day {
    /// The number of days since 1970.
    fn in_year(self, year: i64) -> i64 {
        let first = days(year, 0, 1);
        match self {
            Self::Number(day) => first + day,
            Self::WithoutLeapDay(day) => {
                let is_leap = days(year, 2, 1) - first == 60;
                first + day - 1 + i64::from(is_leap && day >= 60)
            }
            Self::Week(month, week, weekday) => {
                let first = days(year, month - 1, 1);
                let next = match month {
                    12 => days(year + 1, 0, 1),
                    _ => days(year, month, 1),
                };
                // 1970 began with a Thursday.
                let ahead = (weekday - (first + 4)).rem_euclid(7);
                let day = first + ahead + (week - 1) * 7;
                if day < next {
                    day
                } else {
                    day - 7
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Change {
    day: Day,
    second: i64,
}

/// What happens every year.
#[derive(Clone, Copy)]
struct Rule {
    winter: Kind,
    /// With when it begins and ends.
    summer: Option<(Kind, Change, Change)>,
}

impl Rule {
    fn at(&self, time: i64) -> Kind {
        let Some((summer, begin, end)) = self.summer else {
            return self.winter;
        };
        let (year, _, _) = date(time.saturating_add(self.winter.offset).div_euclid(DAY));
        // Dates have no place for larger years, and the times below no room.
        if c_int::try_from(year).is_err() {
            return self.winter;
        }
        let at = |change: Change, before: Kind| {
            change.day.in_year(year) * DAY + change.second - before.offset
        };
        let (begin, end) = (at(begin, self.winter), at(end, summer));
        let is_summer = if begin < end {
            (begin..end).contains(&time)
        } else {
            // South of the equator.
            !(end..begin).contains(&time)
        };
        if is_summer {
            summer
        } else {
            self.winter
        }
    }
}

/// Reads a rule from its start.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn skip(&mut self, byte: u8) -> bool {
        let is_there = self.0.first() == Some(&byte);
        if is_there {
            self.0 = &self.0[1..];
        }
        is_there
    }

    fn number(&mut self, most: i64) -> Option<i64> {
        let count = self.0.iter().take_while(|it| it.is_ascii_digit()).count();
        let (digits, rest) = self.0.split_at(count);
        self.0 = rest;
        let value = |sum: i64, digit: &u8| sum * 10 + i64::from(digit - b'0');
        let is_fine = (1..=4).contains(&count);
        let number = is_fine.then(|| digits.iter().fold(0, value))?;
        (number <= most).then_some(number)
    }

    /// Hours, and maybe minutes and seconds.
    fn time(&mut self) -> Option<i64> {
        let is_negative = !self.skip(b'+') && self.skip(b'-');
        let mut seconds = self.number(167)? * 3600;
        for unit in [60, 1] {
            if self.skip(b':') {
                seconds += self.number(59)? * unit;
            } else {
                break;
            }
        }
        Some(if is_negative { -seconds } else { seconds })
    }

    /// Letters, or anything in angle brackets. The name stays in memory forever, because the
    /// results of `localtime_r` refer to it.
    unsafe fn name(&mut self) -> Option<*const c_char> {
        let is_quoted = self.skip(b'<');
        let is_part = |it: &&u8| match is_quoted {
            true => **it != b'>',
            false => it.is_ascii_alphabetic(),
        };
        let count = self.0.iter().take_while(is_part).count();
        let (name, rest) = self.0.split_at(count);
        self.0 = rest;
        if count < 3 || count > 30 || is_quoted && !self.skip(b'>') {
            return None;
        }
        let copy = malloc(count + 1).cast::<u8>();
        if copy.is_null() {
            return None;
        }
        ptr::copy_nonoverlapping(name.as_ptr(), copy, count);
        copy.add(count).write(0);
        Some(copy.cast())
    }

    fn change(&mut self) -> Option<Change> {
        let day = if self.skip(b'J') {
            Day::WithoutLeapDay(self.number(365).filter(|day| *day > 0)?)
        } else if self.skip(b'M') {
            let month = self.number(12).filter(|month| *month > 0)?;
            let week = self.skip(b'.').then(|| self.number(5))??;
            let weekday = self.skip(b'.').then(|| self.number(6))??;
            Day::Week(month, (week > 0).then_some(week)?, weekday)
        } else {
            Day::Number(self.number(365)?)
        };
        let second = match self.skip(b'/') {
            true => self.time()?,
            false => 2 * 3600,
        };
        Some(Change { day, second })
    }

    unsafe fn rule(&mut self) -> Option<Rule> {
        let name = self.name()?;
        // The sign is that of POSIX: positive is west.
        let offset = -self.time()?;
        let winter = Kind {
            offset,
            is_summer: false,
            name,
        };
        if self.0.is_empty() {
            return Some(Rule {
                winter,
                summer: None,
            });
        }
        let name = self.name()?;
        let offset = match self.0.first() {
            None | Some(b',') => offset + 3600,
            Some(_) => -self.time()?,
        };
        let summer = Kind {
            offset,
            is_summer: true,
            name,
        };
        // Without dates, those of the United States apply.
        let mut usual = Reader(b",M3.2.0,M11.1.0");
        let from = if self.0.is_empty() { &mut usual } else { self };
        let begin = from.skip(b',').then(|| from.change())??;
        let end = from.skip(b',').then(|| from.change())??;
        from.0.is_empty().then_some(Rule {
            winter,
            summer: Some((summer, begin, end)),
        })
    }
}

/// The parts of a file that matter, which all have the right size.
#[derive(Clone, Copy)]
struct Zone {
    /// When something changed, in eight bytes each.
    times: &'static [u8],
    /// The number of what applies after each of them.
    kinds_after: &'static [u8],
    /// Six bytes each.
    kinds: &'static [u8],
    names: &'static [u8],
    /// For all later times.
    rule: Option<Rule>,
}

impl Zone {
    const UTC: Self = Self {
        times: &[],
        kinds_after: &[],
        kinds: &[],
        names: &[],
        rule: None,
    };

    unsafe fn parse(data: &'static [u8]) -> Option<Self> {
        const HEAD: usize = 44;
        /// How many of the six kinds of entries there are, and their size in all.
        fn counts(head: &[u8], time_size: usize) -> Option<([usize; 6], usize)> {
            if head.get(..4)? != b"TZif" || head.len() < HEAD {
                return None;
            }
            let count = |index: usize| {
                let at = 20 + index * 4;
                let bytes = [head[at], head[at + 1], head[at + 2], head[at + 3]];
                u32::from_be_bytes(bytes) as usize
            };
            let counts = [count(0), count(1), count(2), count(3), count(4), count(5)];
            let sizes = [1, 1, time_size + 4, time_size + 1, 6, 1];
            let total = counts.iter().zip(sizes).try_fold(0usize, |sum, (count, size)| {
                sum.checked_add(count.checked_mul(size)?)
            })?;
            Some((counts, total))
        }
        // The first part is for programs that only know times of 32 bits.
        let (_, first) = counts(data, 4)?;
        if data[4] < b'2' {
            return None;
        }
        let data = data.get(HEAD.checked_add(first)?..)?;
        let ([_, _, _, times, kinds, names], total) = counts(data, 8)?;
        let body = data.get(HEAD..HEAD.checked_add(total)?)?;
        let footer = &data[HEAD + total..];
        let (at_times, rest) = body.split_at(times * 8);
        let (kinds_after, rest) = rest.split_at(times);
        let (at_kinds, rest) = rest.split_at(kinds * 6);
        let names = &rest[..names];
        // So that nothing below can go wrong.
        let is_whole = !at_kinds.is_empty()
            && kinds_after.iter().all(|kind| usize::from(*kind) < kinds)
            && at_kinds.chunks(6).all(|kind| usize::from(kind[5]) < names.len())
            && names.last() == Some(&0);
        let rule = footer.strip_prefix(b"\n")?;
        let rule = rule.split(|byte| *byte == b'\n').next()?;
        is_whole.then_some(Self {
            times: at_times,
            kinds_after,
            kinds: at_kinds,
            names,
            rule: Reader(rule).rule(),
        })
    }

    unsafe fn read(path: &CStr) -> Option<Self> {
        // The results refer to the names in it.
        Self::parse(Text::read(path)?.keep())
    }

    /// For the value of `TZ`, or without one the zone of the computer.
    unsafe fn new(name: Option<&[u8]>) -> Self {
        let Some(name) = name else {
            return Self::read(LOCAL).unwrap_or(Self::UTC);
        };
        let name = name.strip_prefix(b":").unwrap_or(name);
        if name.is_empty() {
            return Self::UTC;
        }
        let mut path = [0; DIRECTORY.len() + LONGEST + 1];
        let directory = if name[0] == b'/' { &[][..] } else { DIRECTORY };
        let len = directory.len() + name.len();
        if len < path.len() {
            path[..directory.len()].copy_from_slice(directory);
            path[directory.len()..len].copy_from_slice(name);
            if let Some(zone) = CStr::from_bytes_until_nul(&path)
                .ok()
                .and_then(|path| Self::read(path))
            {
                return zone;
            }
        }
        Self {
            rule: Reader(name).rule(),
            ..Self::UTC
        }
    }

    fn time(&self, index: usize) -> i64 {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&self.times[index * 8..][..8]);
        i64::from_be_bytes(bytes)
    }

    fn kind(&self, index: usize) -> Kind {
        let Some(kind) = self.kinds.get(index * 6..index * 6 + 6) else {
            return Kind::UTC;
        };
        Kind {
            offset: i32::from_be_bytes([kind[0], kind[1], kind[2], kind[3]]).into(),
            is_summer: kind[4] != 0,
            name: self.names[usize::from(kind[5])..].as_ptr().cast(),
        }
    }

    fn at(&self, time: i64) -> Kind {
        let count = self.kinds_after.len();
        let (mut low, mut high) = (0, count);
        while low < high {
            let middle = (low + high) / 2;
            if self.time(middle) <= time {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        match (low, self.rule) {
            (_, Some(rule)) if low == count => rule.at(time),
            (0, _) => self.kind(0),
            _ => self.kind(self.kinds_after[low - 1].into()),
        }
    }
}

/// The zone in use, and the value of `TZ` that it is for.
struct Current {
    lock: Lock,
    zone: Option<Zone>,
    /// None without a value, or when it is too long to be a zone.
    len: Option<usize>,
    name: [u8; LONGEST],
}

static mut CURRENT: Current = Current {
    lock: Lock::new(),
    zone: None,
    len: None,
    name: [0; LONGEST],
};

/// The zone in use, which changes with `TZ`.
unsafe fn current() -> Zone {
    let name = getenv(c"TZ".as_ptr());
    let name = (!name.is_null()).then(|| bytes_of(name));
    let name = name.filter(|name| name.len() <= LONGEST);
    let current = &mut *ptr::addr_of_mut!(CURRENT);
    current.lock.lock();
    let is_same = current.len.map(|len| &current.name[..len]) == name;
    let zone = match current.zone {
        Some(zone) if is_same => zone,
        _ => {
            let zone = Zone::new(name);
            current.len = name.map(<[u8]>::len);
            if let Some(name) = name {
                current.name[..name.len()].copy_from_slice(name);
            }
            current.zone = Some(zone);
            zone
        }
    };
    current.lock.unlock();
    zone
}

/// What clocks here show at a time.
pub unsafe fn kind_at(time: i64) -> Kind {
    current().at(time)
}

/// The time at which clocks here show `shown`, given as if it was in UTC. When they are set back,
/// they show the same twice: then `is_summer` decides, or without it the first one is meant. What
/// they skip counts from before the change.
pub unsafe fn time_of(shown: i64, is_summer: Option<bool>) -> i64 {
    let zone = current();
    let at = |kind: Kind| shown.saturating_sub(kind.offset);
    let before = zone.at(shown.saturating_sub(DAY));
    let after = zone.at(shown.saturating_add(DAY));
    let is_right = |kind: &Kind| {
        let found = zone.at(at(*kind));
        found.offset == kind.offset && is_summer.map_or(true, |it| found.is_summer == it)
    };
    if let Some(kind) = [before, after].into_iter().find(is_right) {
        return at(kind);
    }
    // The program wants the time of the other half of the year.
    if let Some(is_summer) = is_summer {
        let near = (1..=12).flat_map(|month| [-month, month]);
        let mut near = near.map(|month| zone.at(shown.saturating_add(month * 30 * DAY)));
        let found = zone.at(at(before)).is_summer;
        if let Some(kind) = near.find(|kind| kind.is_summer == is_summer && found != is_summer) {
            return at(kind);
        }
    }
    let is_shown = |kind: &Kind| zone.at(at(*kind)).offset == kind.offset;
    at([before, after].into_iter().find(is_shown).unwrap_or(before))
}

/// All functions already look at `TZ` themselves.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tzset() {
    current();
}
