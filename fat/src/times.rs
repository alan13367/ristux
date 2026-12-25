//! Times as these volumes have them: in local time, from 1980 on, and mostly in steps of two
//! seconds. Here they are nanoseconds since 1970, in UTC.

const SECOND: u64 = 1_000_000_000;
const DAY: i64 = 86_400;
/// 1980-01-01 and 2107-12-31, 23:59:58.
const FIRST: i64 = 315_532_800;
const LAST: i64 = 4_354_819_198;

/// Days since 1970, after the algorithm of Howard Hinnant.
fn days(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let of_era = year % 400;
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

fn date(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let (era, of_era) = (days / 146_097, days % 146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let part = (5 * of_year + 2) / 153;
    let month = if part < 10 { part + 3 } else { part - 9 };
    let year = year + era * 400 + i64::from(month <= 2);
    (year, month, of_year - (153 * part + 2) / 5 + 1)
}

/// `ahead` is what the local time is ahead of UTC, in seconds, and `hundredths` what the time does
/// not say. The upper half of `value` is the date.
pub fn decode(value: u32, hundredths: u8, ahead: i64) -> u64 {
    let part = |shift: u32, bits: u32| i64::from(value >> shift & ((1 << bits) - 1));
    let (year, month, day) = (1980 + part(25, 7), part(21, 4), part(16, 5));
    if !(1..=12).contains(&month) || day == 0 {
        return 0;
    }
    let time = (part(11, 5) * 60 + part(5, 6)) * 60 + part(0, 5) * 2;
    let seconds = days(year, month, day) * DAY + time - ahead;
    let rest = u64::from(hundredths.min(199)) * (SECOND / 100);
    u64::try_from(seconds).map_or(0, |seconds| seconds * SECOND + rest)
}

pub fn encode(nanos: u64, ahead: i64) -> (u32, u8) {
    let local = (nanos / SECOND) as i64 + ahead;
    let seconds = local.clamp(FIRST, LAST);
    let (year, month, day) = date(seconds / DAY);
    let time = seconds % DAY;
    let value = (year - 1980) << 25
        | month << 21
        | day << 16
        | time / 3600 << 11
        | time / 60 % 60 << 5
        | time % 60 / 2;
    let rest = match local == seconds {
        true => nanos % SECOND / (SECOND / 100),
        false => 0,
    };
    (value as u32, (time % 2) as u8 * 100 + rest as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_stay_the_same() {
        // 2026-12-25 20:45:23.45 UTC
        let time = 1_798_231_523_450_000_000;
        let (value, rest) = encode(time, 3600);
        assert_eq!(value >> 25, 46);
        assert_eq!((value >> 21 & 15, value >> 16 & 31), (12, 25));
        assert_eq!((value >> 11 & 31, value >> 5 & 63), (21, 45));
        assert_eq!(rest, 145);
        assert_eq!(decode(value, rest, 3600), time);
        for day in (3652..50_000).step_by(17) {
            let time = day * 86_400 * SECOND;
            let (value, rest) = encode(time, 0);
            assert_eq!(decode(value, rest, 0), time);
        }
    }

    #[test]
    fn times_that_do_not_fit() {
        assert_eq!(decode(encode(0, 0).0, 0, 0), FIRST as u64 * SECOND);
        assert_eq!(decode(encode(u64::MAX, 0).0, 0, 0), LAST as u64 * SECOND);
        assert_eq!(decode(0, 0, 0), 0);
        assert_eq!(decode(u32::MAX, 0, 0), 0);
    }
}
