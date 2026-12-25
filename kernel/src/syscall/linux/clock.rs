//! Moving the wall clock slowly, for programs that compare it with better ones.

use core::sync::atomic::Ordering;

use super::*;
use crate::time::{self, NANOS};

/// Size of `timex`.
const SIZE: usize = 208;
const OFFSET: usize = 8;
const LARGEST_ERROR: usize = 24;
const USUAL_ERROR: usize = 32;
const STATUS: usize = 40;
const PRECISION: usize = 56;
const TIME: usize = 72;
const TICK: usize = 88;

const SET_LARGEST_ERROR: u32 = 0x4;
const SET_USUAL_ERROR: u32 = 0x8;
const SET_STATUS: u32 = 0x10;
const ADD_TIME: u32 = 0x100;
const IN_NANOS: u32 = 0x2000;
/// `ADJ_OFFSET_SINGLESHOT` and `ADJ_OFFSET_SS_READ`, for `adjtime` of the C library. They come
/// alone.
const SLOWLY: u32 = 0x8001;
const READ_SLOWLY: u32 = 0xa001;

/// In the status: nobody compares the clock.
const NOT_COMPARED: i32 = 0x40;
const TIME_OK: u64 = 0;
const TIME_ERROR: u64 = 5;

pub fn adjust(ptr: usize) -> Result<u64, i64> {
    /// A larger correction would take weeks.
    const LARGEST: i64 = 2000 * NANOS as i64;
    let mut data = uaccess::read_array::<SIZE>(ptr)?;
    let long = |data: &[u8; SIZE], at: usize| {
        i64::from_le_bytes(core::array::from_fn(|index| data[at + index]))
    };
    let modes = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let known = SET_LARGEST_ERROR | SET_USUAL_ERROR | SET_STATUS | ADD_TIME | IN_NANOS;
    let is_slow = matches!(modes, SLOWLY | READ_SLOWLY);
    if !is_slow && modes & !known != 0 {
        return Err(EINVAL);
    }
    if modes != 0 && modes != READ_SLOWLY && !files::user().may_administer() {
        return Err(EPERM);
    }
    let mut left = time::correction_left();
    if modes == SLOWLY {
        let wanted = long(&data, OFFSET).checked_mul(1000);
        let wanted = wanted.filter(|wanted| wanted.abs() <= LARGEST);
        left = time::correct_wall_clock(wanted.ok_or(EINVAL)?);
    } else if !is_slow {
        if modes & ADD_TIME != 0 {
            let limit = if modes & IN_NANOS != 0 {
                NANOS as i64
            } else {
                1_000_000
            };
            let (seconds, rest) = (long(&data, TIME), long(&data, TIME + 8));
            if !(0..limit).contains(&rest) {
                return Err(EINVAL);
            }
            let added = seconds.checked_mul(NANOS as i64);
            let added = added.and_then(|nanos| nanos.checked_add(rest * (NANOS as i64 / limit)));
            let nanos = time::now_nanos().checked_add_signed(added.ok_or(EINVAL)?);
            set_wall_clock(nanos.ok_or(EINVAL)?)?;
        }
        let [largest, usual] = time::errors();
        for (mode, at, error) in [
            (SET_LARGEST_ERROR, LARGEST_ERROR, largest),
            (SET_USUAL_ERROR, USUAL_ERROR, usual),
        ] {
            if modes & mode != 0 {
                error.store(long(&data, at).max(0) as u64, Ordering::Relaxed);
            }
        }
        if modes & SET_STATUS != 0 {
            let status = i32::from_le_bytes(core::array::from_fn(|index| data[STATUS + index]));
            time::set_compared(status & NOT_COMPARED == 0);
        }
    }

    let now = time::now_nanos();
    let is_compared = time::is_compared();
    let status = if is_compared { 0 } else { NOT_COMPARED };
    let [largest, usual] = time::errors();
    data[4..].fill(0);
    for (at, value) in [
        (OFFSET, left / 1000),
        (LARGEST_ERROR, largest.load(Ordering::Relaxed) as i64),
        (USUAL_ERROR, usual.load(Ordering::Relaxed) as i64),
        (STATUS, i64::from(status)),
        (PRECISION, 1),
        (TIME, (now / NANOS) as i64),
        (TIME + 8, (now % NANOS / 1000) as i64),
        // Microseconds between two ticks, as on Linux.
        (TICK, 10_000),
    ] {
        data[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    uaccess::write_bytes(ptr, &data)?;
    Ok(if is_compared { TIME_OK } else { TIME_ERROR })
}

/// `settimeofday` with a time zone says which time the hardware has: that zone, and not UTC. The
/// kernel does not use the zone for anything else.
pub fn set_zone_of_hardware(ptr: usize, has_time: bool) -> Result<(), i64> {
    /// Minutes. No place on Earth is further away.
    const FURTHEST: i32 = 15 * 60;
    let zone = uaccess::read_array::<8>(ptr)?;
    if !files::user().may_administer() {
        return Err(EPERM);
    }
    let west = i32::from_le_bytes([zone[0], zone[1], zone[2], zone[3]]);
    if west.abs() > FURTHEST {
        return Err(EINVAL);
    }
    let ahead = -i64::from(west) * 60;
    match has_time {
        // The time that comes with it is right, so nothing has to be corrected.
        true => time::keep_hardware_ahead(ahead),
        false => time::set_hardware_ahead(ahead),
    }
    Ok(())
}
