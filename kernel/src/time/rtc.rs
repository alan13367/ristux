//! The clock that goes on while the computer is off. It is taken to have UTC.

use crate::{arch::x86_64::port, sync::spinlock::SpinLock};

const SECOND: u8 = 0x00;
const MINUTE: u8 = 0x02;
const HOUR: u8 = 0x04;
const DAY: u8 = 0x07;
const MONTH: u8 = 0x08;
const YEAR: u8 = 0x09;
const STATUS_A: u8 = 0x0a;
const STATUS_B: u8 = 0x0b;

/// In status A: the clock is about to change its registers.
const UPDATING: u8 = 1 << 7;
/// In status B: it stands still while it is set, has 24 hours, and has binary numbers
/// instead of two decimal digits in a byte.
const STOPPED: u8 = 1 << 7;
const HAS_24_HOURS: u8 = 1 << 1;
const IS_BINARY: u8 = 1 << 2;
/// In the hour, if there are only 12.
const AFTERNOON: u8 = 1 << 7;

const SECONDS_PER_DAY: u64 = 86_400;
/// How often to look for an answer that makes sense. One look takes some microseconds.
const TRIES: usize = 100_000;

/// The two ports belong together.
static PORTS: SpinLock<()> = SpinLock::new(());

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtcTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

const fn is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

const fn days_of_year(year: u16) -> u64 {
    if is_leap_year(year) { 366 } else { 365 }
}

fn days_of_month(year: u16, month: u8) -> u8 {
    match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

impl RtcTime {
    pub const fn zero() -> Self {
        Self {
            year: 1970,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
        }
    }

    pub fn from_unix_seconds(seconds: u64) -> Self {
        let mut days = seconds / SECONDS_PER_DAY;
        let rest = seconds % SECONDS_PER_DAY;
        let mut year = 1970;
        while days >= days_of_year(year) && year < u16::MAX {
            days -= days_of_year(year);
            year += 1;
        }
        let mut month = 1;
        while month < 12 && days >= days_of_month(year, month).into() {
            days -= u64::from(days_of_month(year, month));
            month += 1;
        }
        Self {
            year,
            month,
            day: days as u8 + 1,
            hour: (rest / 3600) as u8,
            minute: (rest / 60 % 60) as u8,
            second: (rest % 60) as u8,
        }
    }

    pub fn unix_seconds(self) -> u64 {
        let years: u64 = (1970..self.year).map(days_of_year).sum();
        let months = 1..self.month;
        let months: u64 = months
            .map(|month| u64::from(days_of_month(self.year, month)))
            .sum();
        let days = years + months + u64::from(self.day.saturating_sub(1));
        days * SECONDS_PER_DAY
            + u64::from(self.hour) * 3600
            + u64::from(self.minute) * 60
            + u64::from(self.second)
    }
}

fn get(register: u8) -> u8 {
    // SAFETY: these ports only lead to the clock, and the caller has the lock.
    unsafe {
        port::outb(0x70, register);
        port::inb(0x71)
    }
}

fn put(register: u8, value: u8) {
    // SAFETY: as in `get`.
    unsafe {
        port::outb(0x70, register);
        port::outb(0x71, value);
    }
}

fn from_register(value: u8, status: u8) -> u8 {
    if status & IS_BINARY != 0 {
        value
    } else {
        (value >> 4) * 10 + (value & 0xf)
    }
}

fn for_register(value: u8, status: u8) -> u8 {
    if status & IS_BINARY != 0 {
        value
    } else {
        (value / 10) << 4 | value % 10
    }
}

fn read_once() -> RtcTime {
    let status = get(STATUS_B);
    let number = |register| from_register(get(register), status);
    let hour = get(HOUR);
    let mut hours = from_register(hour & !AFTERNOON, status);
    if status & HAS_24_HOURS == 0 {
        hours %= 12;
        if hour & AFTERNOON != 0 {
            hours += 12;
        }
    }
    RtcTime {
        year: 2000 + u16::from(number(YEAR)),
        month: number(MONTH),
        day: number(DAY),
        hour: hours,
        minute: number(MINUTE),
        second: number(SECOND),
    }
}

/// Reads the clock until it says the same twice, and not while it changes.
pub fn read() -> RtcTime {
    let _guard = PORTS.lock();
    let mut last = read_once();
    for _ in 0..TRIES {
        if get(STATUS_A) & UPDATING != 0 {
            continue;
        }
        let time = read_once();
        if time == last {
            break;
        }
        last = time;
    }
    last
}

/// Sets the clock. It only knows the years of this century.
pub fn write(unix_seconds: u64) {
    let time = RtcTime::from_unix_seconds(unix_seconds);
    let Some(year) = time.year.checked_sub(2000).filter(|year| *year < 100) else {
        return;
    };
    let _guard = PORTS.lock();
    let status = get(STATUS_B);
    let mut hour = for_register(time.hour, status);
    if status & HAS_24_HOURS == 0 {
        hour = for_register((time.hour + 11) % 12 + 1, status);
        if time.hour >= 12 {
            hour |= AFTERNOON;
        }
    }
    put(STATUS_B, status | STOPPED);
    for (register, value) in [
        (SECOND, time.second),
        (MINUTE, time.minute),
        (DAY, time.day),
        (MONTH, time.month),
        (YEAR, year as u8),
    ] {
        put(register, for_register(value, status));
    }
    put(HOUR, hour);
    put(STATUS_B, status & !STOPPED);
}
