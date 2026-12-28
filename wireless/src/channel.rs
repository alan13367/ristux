//! The channels of a band.

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Band {
    /// 2.4 GHz
    Low,
    /// 5 GHz
    High,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Channel {
    pub band: Band,
    pub number: u8,
}

impl Channel {
    /// Both bands have numbers of their own that do not overlap.
    pub fn new(number: u8) -> Self {
        const LAST_LOW: u8 = 14;
        let band = if number <= LAST_LOW { Band::Low } else { Band::High };
        Self { band, number }
    }

    /// The middle of the channel in MHz.
    pub fn frequency(self) -> u32 {
        match (self.band, u32::from(self.number)) {
            (Band::Low, 14) => 2484,
            (Band::Low, number) => 2407 + 5 * number,
            (Band::High, number) => 5000 + 5 * number,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_have_frequencies() {
        let frequencies = [1, 6, 13, 14, 36, 100, 165].map(|it| Channel::new(it).frequency());
        assert_eq!(frequencies, [2412, 2437, 2472, 2484, 5180, 5500, 5825]);
    }
}
