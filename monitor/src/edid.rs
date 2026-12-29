//! The 128 bytes that every monitor has, and those that HDMI adds.

use alloc::{string::String, vec::Vec};

use crate::mode::{Mode, OLD, Times};

pub const BLOCK: usize = 128;
/// What HDMI can do if the monitor does not say more, in thousands of pixels per second.
const HDMI_CLOCK: u32 = 165_000;

#[derive(Clone, Debug, Default)]
pub struct Edid {
    pub name: String,
    /// In millimeters, or 0 if it does not say.
    pub size: [u32; 2],
    /// The best one first, then from large to small.
    pub modes: Vec<Mode>,
    /// It understands messages, and not only a picture as with DVI.
    pub is_hdmi: bool,
    /// It plays at least two channels with 48 kHz.
    pub has_sound: bool,
    /// Whether it can be told that a picture has all colors from 0 to 255. Without that, TVs take
    /// 16 for black.
    pub has_range: bool,
    /// Whether it has registers for HDMI 2, which are necessary above 340 MHz.
    pub has_registers: bool,
    /// The most pixels per second, in thousands.
    pub most: u32,
}

fn is_whole(block: &[u8]) -> bool {
    block.iter().fold(0_u8, |sum, byte| sum.wrapping_add(*byte)) == 0
}

/// A size with all its times, in 18 bytes.
fn detailed(bytes: &[u8]) -> Option<Mode> {
    let at = |index: usize| u16::from(bytes[index]);
    let clock = u32::from(at(0) | at(1) << 8) * 10;
    let flags = bytes[17];
    // Half pictures are not supported.
    if clock == 0 || flags & 0x80 != 0 {
        return None;
    }
    let (width, pause) = (at(2) | (at(4) & 0xf0) << 4, at(3) | (at(4) & 0xf) << 8);
    let (height, rest) = (at(5) | (at(7) & 0xf0) << 4, at(6) | (at(7) & 0xf) << 8);
    let start = at(8) | (at(11) & 0xc0) << 2;
    let len = at(9) | (at(11) & 0x30) << 4;
    let start_down = at(10) >> 4 | (at(11) & 0xc) << 2;
    let len_down = at(10) & 0xf | (at(11) & 3) << 4;
    let times = |shown: u16, start: u16, len: u16, pause: u16| Times {
        shown,
        sync: shown + start,
        sync_end: shown + start + len,
        total: shown + pause,
    };
    let is_digital = flags & 0x18 == 0x18;
    let mode = Mode {
        clock,
        across: times(width, start, len, pause),
        down: times(height, start_down, len_down, rest),
        is_high: [is_digital && flags & 2 != 0, is_digital && flags & 4 != 0],
        code: 0,
    };
    mode.is_possible().then(|| mode.with_code())
}

impl Edid {
    /// Whether it is rather a TV than a monitor on a desk: wider than 70 cm.
    pub fn is_large(&self) -> bool {
        self.size[0] >= 700
    }

    /// How many blocks there are after the first one.
    pub fn more(first: &[u8]) -> usize {
        first.get(126).copied().unwrap_or(0).into()
    }

    /// Understands all blocks that are given and whole. The first one has to be.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        const START: [u8; 8] = [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0];
        let (first, rest) = bytes.split_at_checked(BLOCK)?;
        if !first.starts_with(&START) || !is_whole(first) {
            return None;
        }
        let mut edid = Self {
            size: [first[21], first[22]].map(|size| u32::from(size) * 10),
            most: HDMI_CLOCK,
            ..Self::default()
        };
        for part in first[54..126].chunks_exact(18) {
            if part[..4] == [0, 0, 0, 0xfc] {
                let name = part[5..].iter().take_while(|byte| **byte != b'\n');
                let name: String = name.map(|byte| char::from(*byte)).collect();
                edid.name = name.trim().into();
            } else {
                edid.modes.extend(detailed(part));
            }
        }
        let first_mode = edid.modes.first().copied();
        let [old, newer] = [first[35], first[36]];
        for (mode, is_there) in OLD.iter().zip([old & 0x20, old & 1, newer & 8]) {
            edid.modes.extend((is_there != 0).then_some(*mode));
        }
        for name in first[38..54].as_chunks::<2>().0 {
            let width = (usize::from(name[0]) + 31) * 8;
            let height = match name[1] >> 6 {
                0 => width * 10 / 16,
                1 => width * 3 / 4,
                2 => width * 4 / 5,
                _ => width * 9 / 16,
            };
            // Without a name, both are 1. The rest is the rate, and 60 is the usual one.
            if *name != [1, 1] && name[1] & 0x3f == 0 {
                edid.modes.extend(Mode::named(width, height));
            }
        }
        for block in rest.chunks_exact(BLOCK).filter(|block| is_whole(block)) {
            if block[0] == 2 {
                edid.read_tv(block);
            }
        }
        // DVI without a second cable for the same picture ends there, too.
        let most = edid.most;
        edid.modes
            .retain(|mode| mode.clock <= most);
        let best = first_mode.filter(|mode| mode.clock <= most);
        edid.modes.sort_by_key(|mode| {
            let size = mode.width() * mode.height();
            core::cmp::Reverse((Some(*mode) == best, size, mode.exact_rate(), mode.code))
        });
        edid.modes.dedup_by_key(|mode| (mode.width(), mode.height(), mode.rate()));
        // The best one can be in there twice, because it came first.
        if let Some(best) = edid.modes.first().copied() {
            let key = |mode: &Mode| (mode.width(), mode.height(), mode.rate());
            let mut index = 0;
            edid.modes.retain(|mode| {
                index += 1;
                index == 1 || key(mode) != key(&best)
            });
        }
        Some(edid)
    }

    /// The block that TVs and all others with HDMI have (CTA-861).
    fn read_tv(&mut self, block: &[u8]) {
        const BASIC_SOUND: u8 = 1 << 6;
        self.has_sound |= block[1] >= 2 && block[3] & BASIC_SOUND != 0;
        let end = usize::from(block[2]).min(BLOCK - 1);
        let mut rest = block.get(4..end).unwrap_or_default();
        while let [head, tail @ ..] = rest {
            let len = usize::from(head & 0x1f).min(tail.len());
            let (data, next) = tail.split_at(len);
            rest = next;
            match (head >> 5, data) {
                // The numbers of sizes. The highest bit marks the best ones, but only below 65.
                (2, codes) => {
                    let codes = codes.iter().map(|code| match code {
                        129..=192 => code & 0x7f,
                        code => *code,
                    });
                    self.modes.extend(codes.filter_map(Mode::of_tv));
                }
                (3, [0x03, 0x0c, 0x00, more @ ..]) => {
                    self.is_hdmi = true;
                    if let Some(clock) = more.get(3) {
                        self.most = self.most.max(u32::from(*clock) * 5000);
                    }
                }
                (3, [0xd8, 0x5d, 0xc4, _, clock, more @ ..]) => {
                    self.is_hdmi = true;
                    self.has_registers = more.first().is_some_and(|flags| flags & 0x80 != 0);
                    if self.has_registers {
                        self.most = self.most.max(u32::from(*clock) * 5000);
                    }
                }
                (7, [0, flags, ..]) => self.has_range = flags & 0x40 != 0,
                _ => {}
            }
        }
        let detailed_ones = block.get(end.max(4)..BLOCK - 1).unwrap_or_default();
        for part in detailed_ones.chunks_exact(18) {
            self.modes.extend(detailed(part));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: &[u8] = include_bytes!("../testdata/tv.edid");

    #[test]
    fn a_real_tv() {
        let tv = Edid::parse(REAL).unwrap();
        assert_eq!(tv.name, "LG TV SSCR2");
        assert_eq!(tv.size, [1600, 900]);
        assert!(tv.is_hdmi && tv.has_registers && tv.has_sound && tv.is_large());
        assert_eq!(tv.most, 600_000);
        let first = tv.modes[0];
        assert_eq!((first.width(), first.height(), first.rate()), (3840, 2160, 60));
        assert_eq!((first.clock, first.code), (594_000, 97));
        assert_eq!(first.is_high, [true, true]);
        let all: Vec<_> = tv.modes.iter().map(|it| (it.width(), it.height(), it.rate())).collect();
        for wanted in [(3840, 2160, 30), (2560, 1440, 60), (1920, 1080, 60), (1920, 1080, 120)] {
            assert_eq!(all.iter().filter(|mode| **mode == wanted).count(), 1, "{wanted:?} {all:?}");
        }
        // Only named in the first block
        assert!(all.contains(&(1280, 1024, 60)));
        assert!(all[1..].is_sorted_by_key(|(width, height, _)| core::cmp::Reverse(width * height)));
    }

    #[test]
    fn damaged_ones() {
        assert!(Edid::parse(&[]).is_none());
        assert!(Edid::parse(&REAL[..127]).is_none());
        let only_first = Edid::parse(&REAL[..200]).unwrap();
        assert!(!only_first.is_hdmi && !only_first.has_sound);
        assert!(only_first.modes.iter().all(|mode| mode.clock <= HDMI_CLOCK));
        // Whatever is in there, it neither stops nor gives sizes that a chip cannot send.
        let mut seed = 1_u32;
        let mut random = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as u8
        };
        for _ in 0..50_000 {
            let mut bytes = REAL.to_vec();
            for _ in 0..1 + random() % 8 {
                let at = usize::from(random()) % 246 + 8;
                bytes[at] = random();
            }
            for block in bytes.chunks_exact_mut(BLOCK) {
                let sum = block[..127].iter().fold(0_u8, |sum, byte| sum.wrapping_add(*byte));
                block[127] = sum.wrapping_neg();
            }
            let edid = Edid::parse(&bytes).unwrap();
            assert!(edid.modes.iter().all(Mode::is_possible));
        }
    }
}
