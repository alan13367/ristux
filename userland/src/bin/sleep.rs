#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use ristux_userland::sys::{self, Timespec};

const NANOSECONDS: u64 = 1_000_000_000;

/// Parses a time such as `5`, `0.25` or `2m` into nanoseconds.
fn parse_duration(text: &[u8]) -> Option<u64> {
    let (number, unit) = match text.split_last()? {
        (b's', number) => (number, 1),
        (b'm', number) => (number, 60),
        (b'h', number) => (number, 60 * 60),
        (b'd', number) => (number, 24 * 60 * 60),
        _ => (text, 1),
    };
    let mut parts = number.splitn(2, |byte| *byte == b'.');
    let whole = parts.next()?;
    let fraction = parts.next().unwrap_or(b"");
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    let mut total = 0u64;
    for digit in whole {
        let digit = digit.is_ascii_digit().then(|| u64::from(digit - b'0'))?;
        total = total.checked_mul(10)?.checked_add(digit)?;
    }
    total = total.checked_mul(NANOSECONDS)?;
    let mut place = NANOSECONDS;
    for digit in fraction {
        let digit = digit.is_ascii_digit().then(|| u64::from(digit - b'0'))?;
        place /= 10;
        total = total.checked_add(digit * place)?;
    }
    total.checked_mul(unit)
}

fn main(args: &[&[u8]]) -> i32 {
    let times = args.get(1..).unwrap_or(&[]);
    let total = times
        .iter()
        .try_fold(0u64, |sum, time| sum.checked_add(parse_duration(time)?));
    let Some(total) = total.filter(|_| !times.is_empty()) else {
        let _ = sys::write(2, b"usage: sleep NUMBER[smhd]...\n");
        return 1;
    };
    let request = Timespec {
        tv_sec: (total / NANOSECONDS) as i64,
        tv_nsec: (total % NANOSECONDS) as i64,
    };
    i32::from(sys::nanosleep(&request) < 0)
}

ristux_userland::program_main!(main);
