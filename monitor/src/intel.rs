//! Numbers for the display engine of Intel's processors from the 12th generation on ("display 13").
//!
//! They come from the driver of Linux, and the tests compare them with what it had set on a real
//! computer.

use crate::mode::{Mode, Times};

/// The most pixels per second for the ports with a "combo PHY", in thousands.
pub const FASTEST: u32 = 594_000;
/// Above this, HDMI mixes the bits (scrambling) and sends the clock with a quarter of the speed.
pub const FAST: u32 = 340_000;

/// The two numbers for the clock of a port, `CFGCR0` and `CFGCR1`. The reference is 38.4 MHz.
/// There are none between 500 and 533 MHz, which the chip cannot make.
pub fn clock(pixels: u32) -> Option<[u32; 2]> {
    const LOWEST: u64 = 7_998_000;
    const HIGHEST: u64 = 10_000_000;
    const MIDDLE: u64 = 8_999_000;
    const REFERENCE: u64 = 19_200;
    let bits = u64::from(pixels) * 5;
    let even = (2..=20).step_by(2).chain((24..=102).step_by(2));
    let divider = even
        .chain([3, 5, 7, 9, 15, 21])
        .filter(|divider| parts(*divider).is_some())
        .filter(|divider| (LOWEST..=HIGHEST).contains(&(bits * divider)))
        .min_by_key(|divider| (bits * divider).abs_diff(MIDDLE))?;
    let (p, q, k) = parts(divider)?;
    let speed = (bits * divider << 15) / REFERENCE;
    // The chip counts the part after the point twice with this reference.
    let fraction = ((speed & 0x7fff) as u32).div_ceil(2);
    let p = match p {
        2 => 1,
        3 => 2,
        5 => 4,
        _ => 8,
    };
    let k = match k {
        1 => 1,
        2 => 2,
        _ => 4,
    };
    let has_q = u32::from(q != 1);
    Some([
        fraction << 10 | (speed >> 15) as u32,
        q << 10 | has_q << 9 | k << 6 | p << 2,
    ])
}

/// How the monitor gets the clock of sound with 48 kHz back from that of the picture: a number for the clock,
/// and the "N" of HDMI if the chip should not choose it.
pub fn sound(pixels: u32) -> (u32, Option<u32>) {
    const KNOWN: [u32; 14] = [
        25_175, 25_200, 27_000, 27_027, 54_000, 54_054, 74_176, 74_250, 148_352, 148_500, 296_703, 297_000, 593_407,
        594_000,
    ];
    // What is read from the chip is not exact.
    let is_it = |clock: &u32| clock.abs_diff(pixels) <= 3;
    let index = KNOWN.iter().position(is_it).unwrap_or(1);
    let number = match index {
        10 | 12 => Some(5824),
        11 => Some(5120),
        13 => Some(6144),
        _ => None,
    };
    (index as u32, number)
}

/// The thousands of pixels per second that two such numbers mean.
pub fn pixels([first, second]: [u32; 2]) -> Option<u32> {
    let p = match second >> 2 & 0xf {
        1 => 2,
        2 => 3,
        4 => 5,
        8 => 7,
        _ => return None,
    };
    let k = match second >> 6 & 7 {
        1 => 1,
        2 => 2,
        4 => 3,
        _ => return None,
    };
    let q = if second & 1 << 9 != 0 { second >> 10 & 0xff } else { 1 };
    let speed = u64::from(first & 0x3ff) << 15 | u64::from(first >> 10 & 0x7fff) * 2;
    let divider = u64::from(p * q.max(1) * k) * 5;
    let half = divider << 14;
    Some(((speed * 19_200 + half) / (divider << 15)) as u32)
}

/// The three dividers whose product this is.
fn parts(divider: u64) -> Option<(u32, u32, u32)> {
    let small = divider as u32;
    Some(match small {
        2 => (2, 1, 1),
        3 | 5 | 7 => (small, 1, 1),
        9 | 15 | 21 => (small / 3, 1, 3),
        _ if small % 4 == 0 => (2, small / 4, 2),
        _ if small % 6 == 0 => (3, small / 6, 2),
        _ if small % 10 == 0 => (5, small / 10, 2),
        _ if small % 14 == 0 => (7, small / 14, 2),
        _ => return None,
    })
}

/// The registers of transcoder A for the times of a picture, with their values.
pub fn times(mode: &Mode) -> [(usize, u32); 7] {
    let pair = |low: u16, high: u16| u32::from(low - 1) | u32::from(high - 1) << 16;
    let whole = |times: &Times| pair(times.shown, times.total);
    let sync = |times: &Times| pair(times.sync, times.sync_end);
    [
        (0x60000, whole(&mode.across)),
        (0x60004, whole(&mode.across)),
        (0x60008, sync(&mode.across)),
        (0x6000c, whole(&mode.down)),
        // The start of the pause is not asked for here any more.
        (0x60010, pair(1, mode.down.total)),
        (0x60014, sync(&mode.down)),
        (0x6001c, pair(mode.down.shown, mode.across.shown)),
    ]
}

/// The time for a line, in eighths of a microsecond.
pub fn line_time(mode: &Mode) -> u32 {
    (u32::from(mode.across.total) * 8000).div_ceil(mode.clock.max(1))
}

/// How much of a picture must wait in the chip to be safe for some microseconds without memory, as
/// the chip wants it: lines, and blocks of 512 bytes.
pub fn reserve(mode: &Mode, row: usize, micros: u32) -> [u32; 2] {
    const BLOCK: usize = 512;
    let line = row.div_ceil(BLOCK) as u32;
    let bytes = u64::from(mode.clock) * 4 * u64::from(micros) / 1000;
    let lines = u64::from(micros) * u64::from(mode.clock);
    let lines = lines.div_ceil(u64::from(mode.across.total) * 1000);
    [lines as u32, line.max(bytes.div_ceil(BLOCK as u64) as u32) + 1]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn as_linux_has_set_it() {
        let mode = Mode::of_tv(97).unwrap();
        assert_eq!(clock(mode.clock), Some([0x1001d0, 0x448]));
        assert_eq!(
            times(&mode),
            [
                (0x60000, 0x112f0eff),
                (0x60004, 0x112f0eff),
                (0x60008, 0x10070faf),
                (0x6000c, 0x08c9086f),
                (0x60010, 0x08c90000),
                (0x60014, 0x08810877),
                (0x6001c, 0x0eff086f),
            ]
        );
        assert_eq!(line_time(&mode), 0x3c);
        assert_eq!(reserve(&mode, 3840 * 4, 3), [1, 0x1f]);
        assert_eq!(reserve(&mode, 3840 * 4, 40), [6, 0xbb]);
    }

    #[test]
    fn sound_of_a_monitor() {
        // Linux had set 0x101d8000 for the first one.
        assert_eq!(sound(594_000), (0xd, Some(0x1800)));
        assert_eq!(sound(296_999), (0xb, Some(5120)));
        assert_eq!(sound(148_500), (9, None));
        assert_eq!(sound(241_500), (1, None));
    }

    #[test]
    fn a_clock_can_be_read() {
        for pixels in [25_175, 27_000, 74_250, 148_500, 241_500, 297_000, 594_000] {
            assert!(super::pixels(clock(pixels).unwrap()).unwrap().abs_diff(pixels) <= 2);
        }
        assert_eq!(super::pixels([0x1001d0, 0x48]), Some(594_000));
        assert_eq!(super::pixels([0, 0]), None);
    }

    /// Calculates back what the chip makes of the numbers.
    #[test]
    fn clocks_are_right() {
        for pixels in (25_000..=FASTEST).step_by(10) {
            let Some([first, second]) = clock(pixels) else {
                assert!((500_001..533_200).contains(&pixels), "no clock for {pixels}");
                continue;
            };
            let whole = f64::from(first & 0x3ff);
            let fraction = f64::from(first >> 10) * 2.0 / 32768.0;
            let p = [(1, 2.0), (2, 3.0), (4, 5.0), (8, 7.0)];
            let p = p.iter().find(|(bits, _)| *bits == second >> 2 & 0xf).unwrap().1;
            let k = [(1, 1.0), (2, 2.0), (4, 3.0)];
            let k = k.iter().find(|(bits, _)| *bits == second >> 6 & 7).unwrap().1;
            let q = if second & 1 << 9 != 0 { f64::from(second >> 10) } else { 1.0 };
            let real = 19_200.0 * (whole + fraction) / (p * q * k) / 5.0;
            let error = (real / f64::from(pixels) - 1.0).abs();
            assert!(error < 0.0001, "{pixels}: {real}");
        }
    }
}
