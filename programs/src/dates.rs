//! Writes dates in the way of `strftime`.

use std::{
    ffi::CStr,
    mem,
    time::{SystemTime, UNIX_EPOCH},
};

const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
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

/// The time in seconds after 1970.
pub fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs() as i64)
}

/// The parts of a time, in the local time zone or in UTC.
pub fn parts(time: i64, in_utc: bool) -> libc::tm {
    // SAFETY: All zero is a valid value for this type, which has only numbers and a pointer.
    let mut parts: libc::tm = unsafe { mem::zeroed() };
    let convert = if in_utc {
        libc::gmtime_r
    } else {
        libc::localtime_r
    };
    // SAFETY: Both addresses are valid for the call.
    unsafe { convert(&time, &mut parts) };
    parts
}

/// The time that belongs to the parts, in the local time zone or in UTC.
pub fn time(parts: &mut libc::tm, in_utc: bool) -> i64 {
    let convert = if in_utc { libc::timegm } else { libc::mktime };
    // SAFETY: The address is valid for the call.
    unsafe { convert(parts) }
}

fn zone(parts: &libc::tm) -> String {
    if parts.tm_zone.is_null() {
        return String::from("UTC");
    }
    // SAFETY: The C library gives names that stay, and end with a zero byte.
    unsafe { CStr::from_ptr(parts.tm_zone) }
        .to_string_lossy()
        .into_owned()
}

/// The year and the week in the way of ISO 8601, where weeks begin on Monday.
fn iso_week(parts: &libc::tm) -> (i32, i32) {
    let is_leap = |year: i32| year % 4 == 0 && year % 100 != 0 || year % 400 == 0;
    let day_of_week = (parts.tm_wday + 6) % 7;
    let year = parts.tm_year + 1900;
    let week = (parts.tm_yday - day_of_week + 10) / 7;
    // The day of the week of the last day of a year decides whether it has 53 weeks.
    let days = |year: i32| if is_leap(year) { 366 } else { 365 };
    if week < 1 {
        let last = parts.tm_yday + days(year - 1);
        return (year - 1, (last - day_of_week + 10) / 7);
    }
    let left = days(year) - parts.tm_yday - 1;
    if week == 53 && left < 3 - day_of_week {
        return (year + 1, 1);
    }
    (year, week)
}

/// Writes a time. The bytes of the format that mean nothing stay as they are.
pub fn format(format: &[u8], time: i64, parts: &libc::tm) -> Vec<u8> {
    let mut text = Vec::new();
    let mut bytes = format.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            text.push(byte);
            continue;
        }
        let Some(mut letter) = bytes.next() else {
            text.push(b'%');
            break;
        };
        let mut fill = None;
        while let b'-' | b'_' | b'0' | b'^' | b'E' | b'O' = letter {
            if !matches!(letter, b'E' | b'O') {
                fill = Some(letter);
            }
            match bytes.next() {
                Some(next) => letter = next,
                None => return text,
            }
        }
        let number = |value: i32, width: usize, usual: u8| match fill.unwrap_or(usual) {
            b'-' => value.to_string(),
            b'_' => format!("{value:width$}"),
            _ => format!("{value:0width$}"),
        };
        let day = DAYS[parts.tm_wday.rem_euclid(7) as usize];
        let month = MONTHS[parts.tm_mon.rem_euclid(12) as usize];
        let year = parts.tm_year + 1900;
        let hour = match parts.tm_hour % 12 {
            0 => 12,
            hour => hour,
        };
        let is_late = parts.tm_hour >= 12;
        let again = |more: &str| {
            let text = self::format(more.as_bytes(), time, parts);
            String::from_utf8_lossy(&text).into_owned()
        };
        let part = match letter {
            b'a' => day[..3].to_owned(),
            b'A' => day.to_owned(),
            b'b' | b'h' => month[..3].to_owned(),
            b'B' => month.to_owned(),
            b'c' => again("%a %b %e %H:%M:%S %Y"),
            b'C' => number(year / 100, 2, b'0'),
            b'd' => number(parts.tm_mday, 2, b'0'),
            b'D' | b'x' => again("%m/%d/%y"),
            b'e' => number(parts.tm_mday, 2, b'_'),
            b'F' => again("%Y-%m-%d"),
            b'g' => number(iso_week(parts).0 % 100, 2, b'0'),
            b'G' => iso_week(parts).0.to_string(),
            b'H' => number(parts.tm_hour, 2, b'0'),
            b'I' => number(hour, 2, b'0'),
            b'j' => number(parts.tm_yday + 1, 3, b'0'),
            b'k' => number(parts.tm_hour, 2, b'_'),
            b'l' => number(hour, 2, b'_'),
            b'm' => number(parts.tm_mon + 1, 2, b'0'),
            b'M' => number(parts.tm_min, 2, b'0'),
            b'n' => String::from("\n"),
            b'p' => String::from(if is_late { "PM" } else { "AM" }),
            b'P' => String::from(if is_late { "pm" } else { "am" }),
            b'r' => again("%I:%M:%S %p"),
            b'R' => again("%H:%M"),
            b's' => time.to_string(),
            b'S' => number(parts.tm_sec, 2, b'0'),
            b't' => String::from("\t"),
            b'T' | b'X' => again("%H:%M:%S"),
            b'u' => ((parts.tm_wday + 6) % 7 + 1).to_string(),
            b'U' => number((parts.tm_yday + 7 - parts.tm_wday) / 7, 2, b'0'),
            b'V' => number(iso_week(parts).1, 2, b'0'),
            b'w' => parts.tm_wday.to_string(),
            b'W' => number((parts.tm_yday + 7 - (parts.tm_wday + 6) % 7) / 7, 2, b'0'),
            b'y' => number(year % 100, 2, b'0'),
            b'Y' => year.to_string(),
            b'z' => {
                let minutes = parts.tm_gmtoff / 60;
                let sign = if minutes < 0 { '-' } else { '+' };
                format!("{sign}{:02}{:02}", minutes.abs() / 60, minutes.abs() % 60)
            }
            b'Z' => zone(parts),
            b'%' => String::from("%"),
            _ => format!("%{}", char::from(letter)),
        };
        match fill {
            Some(b'^') => text.extend(part.to_uppercase().bytes()),
            _ => text.extend(part.bytes()),
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        for (time, wanted) in [
            (0, "1970-01-01 00:00:00 Thu Jan 001 4 01 1970 12 AM 00 00"),
            (
                1_767_323_045,
                "2026-01-02 03:04:05 Fri Jan 002 5 01 2026 03 AM 00 00",
            ),
            (
                1_703_980_800,
                "2023-12-31 00:00:00 Sun Dec 365 7 52 2023 12 AM 53 52",
            ),
            (
                1_735_603_200,
                "2024-12-31 00:00:00 Tue Dec 366 2 01 2025 12 AM 52 53",
            ),
        ] {
            let text = format(
                b"%F %T %a %b %j %u %V %G %I %p %U %W",
                time,
                &parts(time, true),
            );
            assert_eq!(String::from_utf8_lossy(&text), wanted);
        }
        assert_eq!(
            format(b"%-d|%e|%q|%%|%^a", 0, &parts(0, true)),
            b"1| 1|%q|%|THU"
        );
    }
}
