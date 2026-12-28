//! What the chip reads from the memory of the computer when it starts.

use alloc::vec::Vec;

use crate::Writer;

/// Where things are for the chip.
pub struct Places<'a> {
    /// The version of the chip, as its register says it.
    pub chip: u32,
    pub lower: &'a [u64],
    pub upper: &'a [u64],
    pub in_memory: &'a [u64],
    /// Buffers that the chip can fill, and those that it has filled.
    pub free: u64,
    pub filled: u64,
    /// How many of them were filled so far.
    pub count: u64,
    pub commands: u64,
    /// A page that the chip writes about itself.
    pub about: u64,
}

/// How many buffers and commands there are.
pub const BUFFERS: usize = 512;
pub const COMMANDS: usize = 256;

const SECTIONS: usize = 64;
const PAGE: u64 = 4096;
/// The length of `details`.
const DETAILS: usize = 124 + 3 * SECTIONS * 8;

impl Places<'_> {
    /// The settings, with the addresses of the firmware.
    pub fn details(&self) -> Vec<u8> {
        const BUFFERS_OF_4K: u32 = 1 << 16;
        const ANSWERS: u32 = 1 << 17;
        const LONG_COMMANDS: u32 = 3 << 18;

        let writer = Writer::new().u16(self.chip as u16).u16(0);
        let writer = writer.u16((DETAILS / 4) as u16).u16(0);
        let writer = writer.u32(BUFFERS_OF_4K | ANSWERS | LONG_COMMANDS).u32(0);
        // Data about the computer and for finding errors, which nobody has.
        let writer = writer.zeros(32).u64(self.free).up_to(124);
        let writer = [self.upper, self.lower, self.in_memory]
            .iter()
            .fold(writer, |writer, sections| {
                assert!(sections.len() <= SECTIONS);
                let end = writer.len() + SECTIONS * 8;
                let add = |writer: Writer, section: &u64| writer.u64(*section);
                sections.iter().fold(writer, add).up_to(end)
            });
        writer.finish()
    }

    /// Where everything is, with the address of `details`.
    pub fn overview(&self, details: u64) -> Vec<u8> {
        let writer = Writer::new().zeros(8).u64(self.about).u64(self.count);
        let writer = writer.u64(self.about + PAGE / 2).u64(self.about + PAGE / 4 * 3);
        let writer = writer.zeros(12).u64(self.commands).u64(self.filled);
        // Both sizes are powers of two, of which the first one counts from 8.
        let writer = writer.u16(COMMANDS.ilog2() as u16 - 3).u16(BUFFERS.ilog2() as u16);
        let writer = writer.zeros(16).u64(details).u32(DETAILS as u32).u32(0);
        writer.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_are_those_of_the_chip() {
        let places = Places {
            chip: 0x370,
            lower: &[0x11],
            upper: &[0x22, 0x23],
            in_memory: &[0x33],
            free: 0x44,
            filled: 0x55,
            count: 0x66,
            commands: 0x77,
            about: 0x8000,
        };
        let number = |bytes: &[u8], at: usize| {
            u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
        };
        let details = places.details();
        assert_eq!(details.len(), 1660);
        assert_eq!(details[..8], [0x70, 3, 0, 0, 0x9f, 1, 0, 0]);
        assert_eq!(details[8..12], 0xf_0000u32.to_le_bytes());
        assert_eq!(number(&details, 48), 0x44);
        assert_eq!((number(&details, 124), number(&details, 132)), (0x22, 0x23));
        assert_eq!((number(&details, 636), number(&details, 1148)), (0x11, 0x33));

        let overview = places.overview(0x99);
        assert_eq!(overview.len(), 104);
        let found = [8, 16, 24, 32, 52, 60, 88].map(|at| number(&overview, at));
        assert_eq!(found, [0x8000, 0x66, 0x8800, 0x8c00, 0x77, 0x55, 0x99]);
        assert_eq!(overview[68..72], [5, 0, 9, 0]);
        assert_eq!(overview[96..98], 1660u16.to_le_bytes());
    }
}
