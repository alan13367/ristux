//! Sizes of a picture with the times at which its parts are sent.

/// One direction of a picture, in pixels or lines: first what is shown, then a pause with a
/// signal in it that starts the next line or picture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Times {
    pub shown: u16,
    pub sync: u16,
    pub sync_end: u16,
    pub total: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mode {
    /// Thousands of pixels in a second, with those in the pauses.
    pub clock: u32,
    pub across: Times,
    pub down: Times,
    /// Whether the signals are high instead of low, across and down.
    pub is_high: [bool; 2],
    /// The number of CTA-861 for TVs, or 0.
    pub code: u8,
}

const fn times(shown: u16, sync: u16, sync_end: u16, total: u16) -> Times {
    Times {
        shown,
        sync,
        sync_end,
        total,
    }
}

const fn tv(code: u8, clock: u32, across: Times, down: Times, is_high: bool) -> Mode {
    Mode {
        clock,
        across,
        down,
        is_high: [is_high; 2],
        code,
    }
}

const WIDE_50: Times = times(3840, 4896, 4984, 5280);
const WIDE_60: Times = times(3840, 4016, 4104, 4400);
const WIDE_24: Times = times(3840, 5116, 5204, 5500);
const LINES_2160: Times = times(2160, 2168, 2178, 2250);
const FULL_50: Times = times(1920, 2448, 2492, 2640);
const FULL_60: Times = times(1920, 2008, 2052, 2200);
const FULL_24: Times = times(1920, 2558, 2602, 2750);
const LINES_1080: Times = times(1080, 1084, 1089, 1125);
const LINES_720: Times = times(720, 725, 730, 750);

/// The sizes for TVs that computers use, with whole pictures.
const TV: [Mode; 21] = [
    tv(1, 25_175, times(640, 656, 752, 800), times(480, 490, 492, 525), false),
    tv(2, 27_000, times(720, 736, 798, 858), times(480, 489, 495, 525), false),
    tv(3, 27_000, times(720, 736, 798, 858), times(480, 489, 495, 525), false),
    tv(4, 74_250, times(1280, 1390, 1430, 1650), LINES_720, true),
    tv(16, 148_500, FULL_60, LINES_1080, true),
    tv(17, 27_000, times(720, 732, 796, 864), times(576, 581, 586, 625), false),
    tv(18, 27_000, times(720, 732, 796, 864), times(576, 581, 586, 625), false),
    tv(19, 74_250, times(1280, 1720, 1760, 1980), LINES_720, true),
    tv(31, 148_500, FULL_50, LINES_1080, true),
    tv(32, 74_250, FULL_24, LINES_1080, true),
    tv(33, 74_250, FULL_50, LINES_1080, true),
    tv(34, 74_250, FULL_60, LINES_1080, true),
    tv(47, 148_500, times(1280, 1390, 1430, 1650), LINES_720, true),
    tv(63, 297_000, FULL_60, LINES_1080, true),
    tv(64, 297_000, FULL_50, LINES_1080, true),
    tv(93, 297_000, WIDE_24, LINES_2160, true),
    tv(94, 297_000, WIDE_50, LINES_2160, true),
    tv(95, 297_000, WIDE_60, LINES_2160, true),
    tv(96, 594_000, WIDE_50, LINES_2160, true),
    tv(97, 594_000, WIDE_60, LINES_2160, true),
    tv(41, 148_500, times(1280, 1720, 1760, 1980), LINES_720, true),
];

const fn monitor(clock: u32, across: Times, down: Times, is_high: [bool; 2]) -> Mode {
    Mode {
        clock,
        across,
        down,
        is_high,
        code: 0,
    }
}

const BOTH: [bool; 2] = [true; 2];
const FIRST: [bool; 2] = [true, false];

/// Those that an EDID only names with a width, a shape, and a rate (VESA DMT). Where there are two
/// ways, this is the one with short pauses, which all flat screens can do.
const NAMED: [Mode; 11] = [
    monitor(108_000, times(1280, 1376, 1488, 1800), times(960, 961, 964, 1000), BOTH),
    monitor(108_000, times(1280, 1328, 1440, 1688), times(1024, 1025, 1028, 1066), BOTH),
    monitor(71_000, times(1280, 1328, 1360, 1440), times(800, 803, 809, 823), FIRST),
    monitor(74_250, times(1280, 1390, 1430, 1650), LINES_720, BOTH),
    monitor(101_000, times(1400, 1448, 1480, 1560), times(1050, 1053, 1057, 1080), FIRST),
    monitor(88_750, times(1440, 1488, 1520, 1600), times(900, 903, 909, 926), FIRST),
    monitor(108_000, times(1600, 1624, 1704, 1800), times(900, 901, 904, 1000), BOTH),
    monitor(162_000, times(1600, 1664, 1856, 2160), times(1200, 1201, 1204, 1250), BOTH),
    monitor(119_000, times(1680, 1728, 1760, 1840), times(1050, 1053, 1059, 1080), FIRST),
    monitor(148_500, FULL_60, LINES_1080, BOTH),
    monitor(154_000, times(1920, 1968, 2000, 2080), times(1200, 1203, 1209, 1235), FIRST),
];

/// Those of monitors that are only named with a bit in an EDID (VESA DMT).
pub(crate) const OLD: [Mode; 3] = [
    tv(0, 25_175, times(640, 656, 752, 800), times(480, 490, 492, 525), false),
    tv(0, 40_000, times(800, 840, 968, 1056), times(600, 601, 605, 628), true),
    tv(0, 65_000, times(1024, 1048, 1184, 1344), times(768, 771, 777, 806), false),
];

impl Mode {
    /// The one of a TV with this number.
    pub fn of_tv(code: u8) -> Option<Self> {
        TV.iter().find(|mode| mode.code == code).copied()
    }

    /// The one that an EDID names with this size and 60 pictures in a second.
    pub(crate) fn named(width: usize, height: usize) -> Option<Self> {
        let is_it = |mode: &&Mode| (mode.width(), mode.height()) == (width, height);
        let mode = NAMED.iter().chain(&OLD).find(is_it).copied();
        mode.map(Self::with_code)
    }

    /// Only a size with 60 pictures in a second, for a screen that does not tell its times.
    pub fn plain(width: usize, height: usize) -> Self {
        let [across, down] = [width, height].map(|shown| {
            let shown = u16::try_from(shown).unwrap_or(u16::MAX);
            times(shown, shown, shown, shown)
        });
        Self {
            clock: (width * height * 60 / 1000) as u32,
            across,
            down,
            is_high: [false; 2],
            code: 0,
        }
    }

    /// The same, with the number that TVs have for it, if there is one.
    pub fn with_code(self) -> Self {
        let known = TV.iter().find(|other| {
            let is_same = (other.across, other.down) == (self.across, self.down);
            is_same && other.clock.abs_diff(self.clock) < other.clock / 200
        });
        Self {
            code: known.map_or(0, |known| known.code),
            ..self
        }
    }

    /// Whether both are sent in the same way, with clocks that differ only by rounding.
    pub fn has_times_of(&self, other: &Self) -> bool {
        (self.across, self.down, self.is_high) == (other.across, other.down, other.is_high)
            && self.clock.abs_diff(other.clock) < self.clock / 5000
    }

    pub fn width(&self) -> usize {
        self.across.shown.into()
    }

    pub fn height(&self) -> usize {
        self.down.shown.into()
    }

    /// Pictures in a thousand seconds.
    pub fn exact_rate(&self) -> u32 {
        let pixels = u64::from(self.across.total) * u64::from(self.down.total);
        ((u64::from(self.clock) * 1_000_000 + pixels / 2) / pixels.max(1)) as u32
    }

    /// Pictures in a second.
    pub fn rate(&self) -> u32 {
        (self.exact_rate() + 500) / 1000
    }

    /// Whether the times are in an order that a chip can use.
    pub(crate) fn is_possible(&self) -> bool {
        let is_ordered = |times: &Times| {
            times.shown < times.sync && times.sync < times.sync_end && times.sync_end < times.total
        };
        is_ordered(&self.across)
            && is_ordered(&self.down)
            && self.width() >= 640
            && self.height() >= 480
            && (20..=240).contains(&self.rate())
    }
}
