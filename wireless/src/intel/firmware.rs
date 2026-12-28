//! The file with the firmware: a header, and then parts that each have a kind and a length.

use alloc::vec::Vec;

use crate::{Reader, Writer};

const MAGIC: u32 = u32::from_le_bytes(*b"IWL\n");
/// The name of the version, as text.
const NAME: usize = 64;

const SECTION: u32 = 19;
const RADIO: u32 = 23;
const FEATURES: u32 = 30;
const VERSIONS: u32 = 48;
const LOADER: u32 = 52;

/// Not addresses: they separate the sections of the two processors and those that stay in the memory
/// of the computer.
const NEXT_PROCESSOR: u32 = 0xffff_cccc;
const IN_MEMORY: u32 = 0xaaaa_bbbb;

/// The most sections of each kind that the chip can take.
const MOST_SECTIONS: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FirmwareError {
    /// It is something else, or damaged.
    Broken,
    /// A part is missing that these chips need.
    Incomplete,
}

#[derive(Debug, Default)]
pub struct Firmware<'a> {
    /// The part of the version that says which commands it takes.
    pub version: u32,
    /// What runs first and loads the rest.
    pub loader: &'a [u8],
    /// For the processors of the radio and of everything else.
    pub lower: Vec<&'a [u8]>,
    pub upper: Vec<&'a [u8]>,
    /// What the chip reads while it runs.
    pub in_memory: Vec<&'a [u8]>,
    radio: u32,
    features: [u32; 4],
    versions: &'a [u8],
}

impl<'a> Firmware<'a> {
    pub fn parse(file: &'a [u8]) -> Result<Self, FirmwareError> {
        let mut reader = Reader::new(file);
        let mut firmware = Self::default();
        firmware
            .read_header(&mut reader)
            .ok_or(FirmwareError::Broken)?;
        let mut separators = 0;
        while !reader.is_empty() {
            firmware
                .read_part(&mut reader, &mut separators)
                .ok_or(FirmwareError::Broken)?;
        }

        let sections = [&firmware.lower, &firmware.upper, &firmware.in_memory];
        let fits = |sections: &&Vec<&[u8]>| (1..=MOST_SECTIONS).contains(&sections.len());
        if !sections.iter().all(fits) || firmware.loader.is_empty() || firmware.radio == 0 {
            return Err(FirmwareError::Incomplete);
        }
        Ok(firmware)
    }

    fn read_header(&mut self, reader: &mut Reader<'a>) -> Option<()> {
        if (reader.u32()?, reader.u32()?) != (0, MAGIC) {
            return None;
        }
        reader.bytes(NAME)?;
        self.version = reader.u32()?;
        let _build = reader.u32()?;
        let _ignored = reader.u64()?;
        Some(())
    }

    fn read_part(&mut self, reader: &mut Reader<'a>, separators: &mut usize) -> Option<()> {
        let (kind, len) = (reader.u32()?, reader.u32()? as usize);
        let contents = reader.bytes(len)?;
        // The last one can end without the bytes that fill it up.
        let padding = len.wrapping_neg() % 4;
        reader.bytes(padding.min(reader.rest().len()))?;

        let mut part = Reader::new(contents);
        match kind {
            SECTION => {
                match (part.u32()?, *separators) {
                    (NEXT_PROCESSOR | IN_MEMORY, _) => *separators += 1,
                    (_, 0) => self.lower.push(part.rest()),
                    (_, 1) => self.upper.push(part.rest()),
                    _ => self.in_memory.push(part.rest()),
                };
            }
            RADIO => self.radio = part.u32()?,
            FEATURES => {
                let index = part.u32()? as usize;
                if let Some(features) = self.features.get_mut(index) {
                    *features = part.u32()?;
                }
            }
            VERSIONS => self.versions = contents,
            LOADER => self.loader = contents,
            _ => {}
        }
        Some(())
    }

    /// A file with all parts, but without any program, for the stand-in of the chip in tests.
    pub fn sample() -> Vec<u8> {
        let versions = super::Command::USED.iter();
        let versions: Vec<u8> = versions
            .flat_map(|&(group, code, version)| [code, group, version, 0])
            .collect();
        file(&[
            part(VERSIONS, &versions),
            part(RADIO, &0x0033_0018u32.to_le_bytes()),
            section(0x40_0000, b"radio"),
            section(NEXT_PROCESSOR, &[]),
            section(0x80_0000, b"rest"),
            section(IN_MEMORY, &[]),
            section(0x100_0000, b"kept"),
            part(LOADER, b"loader"),
        ])
    }

    /// The antennas for sending and receiving, a bit for each.
    pub fn antennas(&self) -> (u32, u32) {
        (self.radio >> 16 & 0xf, self.radio >> 20 & 0xf)
    }

    pub fn has_feature(&self, number: usize) -> bool {
        self.features
            .get(number / 32)
            .is_some_and(|features| features >> (number % 32) & 1 != 0)
    }

    /// The version of a command that it takes, and of what comes back.
    pub fn version_of(&self, group: u8, code: u8) -> Option<(u8, u8)> {
        self.versions
            .as_chunks()
            .0
            .iter()
            .find_map(|&[its_code, its_group, command, answer]| {
                ((its_group, its_code) == (group, code)).then_some((command, answer))
            })
    }
}

fn part(kind: u32, contents: &[u8]) -> Vec<u8> {
    let writer = Writer::new().u32(kind).u32(contents.len() as u32);
    let padding = contents.len().wrapping_neg() % 4;
    writer.bytes(contents).zeros(padding).finish()
}

fn section(address: u32, contents: &[u8]) -> Vec<u8> {
    part(SECTION, &Writer::new().u32(address).bytes(contents).finish())
}

fn file(parts: &[Vec<u8>]) -> Vec<u8> {
    let writer = Writer::new().u32(0).u32(MAGIC).zeros(NAME);
    let writer = writer.u32(77).u32(1).u64(0);
    writer.bytes(&parts.concat()).finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts() -> Vec<Vec<u8>> {
        Vec::from([
            part(VERSIONS, &[0x0d, 1, 15, 0, 0xc1, 0, 99, 5]),
            part(FEATURES, &Writer::new().u32(1).u32(1 << 22).finish()),
            part(RADIO, &0x0033_0018u32.to_le_bytes()),
            section(0x40_0000, b"radio"),
            section(NEXT_PROCESSOR, &[]),
            section(0x80_0000, b"first"),
            section(0x81_0000, b"second"),
            section(IN_MEMORY, &[]),
            section(0x100_0000, b"kept"),
            part(LOADER, b"loader"),
        ])
    }

    #[test]
    fn all_parts_are_found() {
        let file = file(&parts());
        let firmware = Firmware::parse(&file).unwrap();
        assert_eq!(firmware.version, 77);
        assert_eq!(firmware.loader, b"loader");
        assert_eq!(firmware.lower, [b"radio"]);
        assert_eq!(firmware.upper, [&b"first"[..], b"second"]);
        assert_eq!(firmware.in_memory, [b"kept"]);
        assert_eq!(firmware.antennas(), (3, 3));
        assert_eq!(firmware.version_of(1, 0x0d), Some((15, 0)));
        assert_eq!(firmware.version_of(2, 0x0d), None);
        assert!(firmware.has_feature(54) && !firmware.has_feature(53));
        assert!(!firmware.has_feature(4000));
    }

    #[test]
    fn the_sample_has_everything() {
        let file = Firmware::sample();
        let firmware = Firmware::parse(&file).unwrap();
        assert_eq!(super::super::Command::differs(&firmware), None);
    }

    #[test]
    fn broken_files_are_refused() {
        let whole = file(&parts());
        // Without the two bytes that fill up the last part, nothing is missing.
        let end = whole.len() - 2;
        assert!(Firmware::parse(&whole[..end]).is_ok());
        for len in 0..end {
            assert!(Firmware::parse(&whole[..len]).is_err());
        }
        assert!(matches!(Firmware::parse(b"\x7fELF"), Err(FirmwareError::Broken)));
        let mut without_loader = parts();
        without_loader.pop();
        let result = Firmware::parse(&file(&without_loader)).map(|_| ());
        assert_eq!(result, Err(FirmwareError::Incomplete));
    }
}
