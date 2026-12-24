//! Dates, and the times of files.

use core::{prelude::rust_2021::*, ptr};

use super::{fail, zones};
use crate::*;

pub const DAY: i64 = 24 * 60 * 60;
/// Days in 400 years, after which the calendar repeats.
const ERA: i64 = 146_097;
/// Days from the first of March in the year 0 to 1970.
const EPOCH: i64 = 719_468;

/// The year, month, and day for a number of days since 1970. This counts years from March,
/// so that a leap day is the last one.
pub fn date(days: i64) -> (i64, i64, i64) {
    let days = days + EPOCH;
    let era = days.div_euclid(ERA);
    let day_of_era = days.rem_euclid(ERA);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let year = era * 400 + year_of_era + i64::from(month >= 10);
    (year, (month + 2) % 12, day)
}

/// The number of days since 1970, for a month from 0 to 11 and a day that need not be in it.
pub fn days(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month < 2);
    let month = (month + 10) % 12;
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_era =
        year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + (153 * month + 2) / 5;
    era * ERA + day_of_era - EPOCH + day - 1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gmtime_r(time: *const time_t, result: *mut tm) -> *mut tm {
    let time = *time;
    let today = time.div_euclid(DAY);
    let second = time.rem_euclid(DAY);
    let (year, month, day) = date(today);
    let Ok(tm_year) = c_int::try_from(year - 1900) else {
        fail(EOVERFLOW);
        return ptr::null_mut();
    };
    result.write(tm {
        tm_sec: (second % 60) as c_int,
        tm_min: (second / 60 % 60) as c_int,
        tm_hour: (second / 3600) as c_int,
        tm_mday: day as c_int,
        tm_mon: month as c_int,
        tm_year,
        // 1970 began with a Thursday.
        tm_wday: (today + 4).rem_euclid(7) as c_int,
        tm_yday: (today - days(year, 0, 1)) as c_int,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: c"UTC".as_ptr(),
    });
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn localtime_r(time: *const time_t, result: *mut tm) -> *mut tm {
    let zone = zones::kind_at(*time);
    let Some(shown) = (*time).checked_add(zone.offset) else {
        fail(EOVERFLOW);
        return ptr::null_mut();
    };
    if gmtime_r(&shown, result).is_null() {
        return ptr::null_mut();
    }
    (*result).tm_isdst = zone.is_summer.into();
    (*result).tm_gmtoff = zone.offset;
    (*result).tm_zone = zone.name;
    result
}

/// What clocks show, in seconds since 1970. The fields may be out of their ranges.
fn shown(given: &tm) -> i64 {
    let month = i64::from(given.tm_mon);
    let year = 1900 + i64::from(given.tm_year) + month.div_euclid(12);
    days(year, month.rem_euclid(12), i64::from(given.tm_mday)) * DAY
        + i64::from(given.tm_hour) * 3600
        + i64::from(given.tm_min) * 60
        + i64::from(given.tm_sec)
}

/// The fields may be out of their ranges, and are right afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn timegm(parts: *mut tm) -> time_t {
    let time = shown(&*parts);
    if gmtime_r(&time, parts).is_null() {
        return -1;
    }
    time
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mktime(parts: *mut tm) -> time_t {
    let is_summer = match (*parts).tm_isdst {
        ..0 => None,
        given => Some(given != 0),
    };
    let time = zones::time_of(shown(&*parts), is_summer);
    if localtime_r(&time, parts).is_null() {
        return -1;
    }
    time
}

/// Sets the times of a file. Without times, this is now.
unsafe fn set_times(dir: c_int, path: *const c_char, times: *const timeval, flags: c_int) -> c_int {
    let mut exact = [timespec {
        tv_sec: 0,
        tv_nsec: 0,
    }; 2];
    let mut given = ptr::null();
    if !times.is_null() {
        for (index, exact) in exact.iter_mut().enumerate() {
            let time = &*times.add(index);
            if !(0..1_000_000).contains(&time.tv_usec) {
                return fail(EINVAL);
            }
            exact.tv_sec = time.tv_sec;
            exact.tv_nsec = time.tv_usec * 1000;
        }
        given = exact.as_ptr();
    }
    super::finish(syscall!(SYS_utimensat, dir, path, given, flags)) as c_int
}

/// As `utimes`, but for a link itself.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lutimes(path: *const c_char, times: *const timeval) -> c_int {
    set_times(AT_FDCWD, path, times, AT_SYMLINK_NOFOLLOW)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn futimes(fd: c_int, times: *const timeval) -> c_int {
    set_times(fd, ptr::null(), times, 0)
}
