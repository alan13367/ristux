//! Changing the table of partitions of a disk. `disks::table` only reads it.

use std::{
    fs::File,
    io::{self, Read},
    ops::Range,
    os::unix::fs::FileExt,
};

const SECTOR: u64 = 512;
const SIGNATURE: &[u8; 8] = b"EFI PART";
const HEADER_BYTES: usize = 92;
const ENTRY_COUNT: usize = 128;
const ENTRY_BYTES: usize = 128;
const ENTRY_SECTORS: u64 = (ENTRY_COUNT * ENTRY_BYTES) as u64 / SECTOR;
/// Where partitions begin and end, which suits all disks.
pub const ALIGNMENT: u64 = 2048;
/// The letters of a name in a GPT.
const MOST_LETTERS: usize = 36;
/// An old table has no room for more, and cannot count further.
const OLD_COUNT: usize = 4;
const PROTECTIVE: u8 = 0xee;
const ACTIVE: u8 = 0x80;

type Guid = [u8; 16];

pub const EFI_SYSTEM: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
pub const BIOS_BOOT: &str = "21686148-6449-6e6f-744e-656564454649";
pub const LINUX: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";
pub const LINUX_SWAP: &str = "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f";
pub const LINUX_LVM: &str = "e6d6d379-f507-44c2-a23c-238f2a3df928";
pub const BASIC_DATA: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Gpt,
    /// The table of old PCs, in the first sector.
    Dos,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Partition {
    pub number: u32,
    pub start: u64,
    pub sectors: u64,
    /// An identifier, or a number in an old table, such as `0x83`.
    pub kind: String,
    pub name: String,
    /// An old computer starts from it.
    pub is_active: bool,
    uuid: Guid,
    attributes: u64,
}

impl Partition {
    pub fn end(&self) -> u64 {
        self.start.saturating_add(self.sectors)
    }
}

#[derive(Clone, Debug)]
pub struct Layout {
    pub kind: Kind,
    /// Of the disk.
    pub sectors: u64,
    /// In the order of their numbers.
    pub partitions: Vec<Partition>,
    id: Guid,
    /// The first sector, which can have a boot loader.
    boot: [u8; SECTOR as usize],
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn random_guid() -> io::Result<Guid> {
    let mut id = random::<16>()?;
    // Version 4 (random), in the usual variant.
    id[7] = id[7] & 0x0f | 0x40;
    id[8] = id[8] & 0x3f | 0x80;
    Ok(id)
}

/// The first three parts have the lowest byte first on the disk.
fn swapped(mut id: Guid) -> Guid {
    id[..4].reverse();
    id[4..6].reverse();
    id[6..8].reverse();
    id
}

fn guid(text: &str) -> Option<Guid> {
    let digits = text.replace('-', "");
    let number = u128::from_str_radix(&digits, 16).ok()?;
    (digits.len() == 32).then(|| swapped(number.to_be_bytes()))
}

fn guid_text(id: &Guid) -> String {
    let digits = format!("{:032x}", u128::from_be_bytes(swapped(*id)));
    let parts = [0..8, 8..12, 12..16, 16..20, 20..32];
    parts.map(|part| digits[part].to_owned()).join("-")
}

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            crc >> 1 ^ 0xedb8_8320 * (crc & 1)
        })
    })
}

fn number<const N: usize>(bytes: &[u8], at: usize) -> u64 {
    let bytes = &bytes[at..at + N];
    let next = |value, byte: &u8| value << 8 | u64::from(*byte);
    bytes.iter().rev().fold(0, next)
}

fn put<const N: usize>(bytes: &mut [u8], at: usize, value: [u8; N]) {
    bytes[at..at + N].copy_from_slice(&value);
}

fn mistake(text: impl Into<String>) -> io::Error {
    io::Error::other(text.into())
}

impl Layout {
    /// An empty table. What the first sector has to start old computers stays.
    pub fn new(kind: Kind, sectors: u64, disk: &File) -> io::Result<Self> {
        let least = match kind {
            Kind::Gpt => 2 * (ENTRY_SECTORS + 2) + ALIGNMENT,
            Kind::Dos => 2 * ALIGNMENT,
        };
        if sectors < least {
            return Err(mistake("the disk is too small"));
        }
        let mut boot = [0; SECTOR as usize];
        disk.read_exact_at(&mut boot, 0)?;
        // A volume without partitions begins there, too, and would be found again.
        if boot[..446].windows(3).any(|part| part == b"FAT") || &boot[3..8] == b"NTFS " {
            boot.fill(0);
        }
        let id = match kind {
            Kind::Gpt => random_guid()?,
            Kind::Dos => {
                let mut id = [0; 16];
                put(&mut id, 0, random::<4>()?);
                id
            }
        };
        Ok(Self {
            kind,
            sectors,
            partitions: Vec::new(),
            id,
            boot,
        })
    }

    /// Reads a table, if there is one that this can change.
    pub fn read(disk: &File, sectors: u64) -> io::Result<Self> {
        let mut boot = [0; SECTOR as usize];
        disk.read_exact_at(&mut boot, 0)?;
        if boot[510..] != [0x55, 0xaa] {
            return Err(mistake("unrecognised disk label"));
        }
        let old: Vec<&[u8]> = boot[446..510].chunks(16).collect();
        if old.iter().any(|entry| entry[4] == PROTECTIVE) {
            return Self::read_gpt(disk, sectors, boot);
        }
        let is_sane = |entry: &&[u8]| matches!(entry[0], 0 | ACTIVE);
        let is_used = |entry: &&[u8]| entry[4] != 0;
        // The first sector of a volume without partitions has the same mark, and other bytes here.
        if !old.iter().all(is_sane) || !old.iter().any(is_used) && boot[440..444] == [0; 4] {
            return Err(mistake("unrecognised disk label"));
        }
        let partitions = old.iter().zip(1..).filter(|(entry, _)| is_used(entry));
        let partitions = partitions.map(|(entry, index)| Partition {
            number: index,
            start: number::<4>(entry, 8),
            sectors: number::<4>(entry, 12),
            kind: format!("{:#x}", entry[4]),
            is_active: entry[0] == ACTIVE,
            ..Partition::default()
        });
        let mut id = [0; 16];
        id[..4].copy_from_slice(&boot[440..444]);
        Ok(Self {
            kind: Kind::Dos,
            sectors,
            partitions: partitions.collect(),
            id,
            boot,
        })
    }

    fn read_gpt(disk: &File, sectors: u64, boot: [u8; SECTOR as usize]) -> io::Result<Self> {
        let unusual = || mistake("the partition table is damaged or unusual");
        // The other one is at the end, for when something has written over the start.
        let places = [1, sectors.saturating_sub(1)];
        let found = places.into_iter().find_map(|place| {
            let mut header = [0; SECTOR as usize];
            disk.read_exact_at(&mut header, place * SECTOR).ok()?;
            let mut blank = header[..HEADER_BYTES].to_vec();
            blank[16..20].fill(0);
            let is_sane = header.starts_with(SIGNATURE)
                && number::<4>(&header, 12) == HEADER_BYTES as u64
                && number::<4>(&header, 16) == u64::from(crc32(&blank))
                && number::<8>(&header, 24) == place
                && number::<4>(&header, 80) == ENTRY_COUNT as u64
                && number::<4>(&header, 84) == ENTRY_BYTES as u64;
            let mut entries = vec![0; ENTRY_COUNT * ENTRY_BYTES];
            let at = number::<8>(&header, 72).checked_mul(SECTOR);
            disk.read_exact_at(&mut entries, at.filter(|_| is_sane)?).ok()?;
            let is_whole = number::<4>(&header, 88) == u64::from(crc32(&entries));
            is_whole.then_some((header, entries))
        });
        let (header, entries) = found.ok_or_else(unusual)?;
        let sixteen = |bytes: &[u8], at: usize| {
            let mut id = [0; 16];
            id.copy_from_slice(&bytes[at..at + 16]);
            id
        };
        let entries = entries.chunks(ENTRY_BYTES).zip(1..);
        let partitions = entries.filter(|(entry, _)| entry[..16] != [0; 16]);
        let partitions = partitions.map(|(entry, index)| {
            let units = entry[56..].chunks(2).map(|it| u16::from_le_bytes([it[0], it[1]]));
            let units: Vec<u16> = units.take_while(|unit| *unit != 0).collect();
            let start = number::<8>(entry, 32);
            Partition {
                number: index,
                start,
                sectors: number::<8>(entry, 40).saturating_add(1).saturating_sub(start),
                kind: guid_text(&sixteen(entry, 0)),
                name: String::from_utf16_lossy(&units),
                is_active: false,
                uuid: sixteen(entry, 16),
                attributes: number::<8>(entry, 48),
            }
        });
        Ok(Self {
            kind: Kind::Gpt,
            sectors,
            partitions: partitions.collect(),
            id: sixteen(&header, 56),
            boot,
        })
    }

    /// The sectors that partitions can have.
    pub fn usable(&self) -> Range<u64> {
        match self.kind {
            Kind::Gpt => ENTRY_SECTORS + 2..self.sectors.saturating_sub(ENTRY_SECTORS + 1),
            Kind::Dos => 1..self.sectors.min(u64::from(u32::MAX) + 1),
        }
    }

    /// The parts that no partition has, in the order in which they are on the disk.
    pub fn free(&self) -> Vec<Range<u64>> {
        let usable = self.usable();
        let mut used: Vec<_> = self.partitions.iter().map(|it| it.start..it.end()).collect();
        used.push(usable.end..u64::MAX);
        used.sort_unstable_by_key(|part| part.start);
        let mut from = usable.start.next_multiple_of(ALIGNMENT);
        let mut free = Vec::new();
        for part in used {
            let gap = from.next_multiple_of(ALIGNMENT)..part.start.min(usable.end);
            if gap.start < gap.end {
                free.push(gap);
            }
            from = from.max(part.end.min(usable.end));
        }
        free
    }

    fn check_place(&self, place: &Range<u64>, except: Option<u32>) -> io::Result<()> {
        let usable = self.usable();
        if place.start >= place.end || place.start < usable.start || place.end > usable.end {
            return Err(mistake("the location is outside of the device"));
        }
        let others = self.partitions.iter().filter(|it| Some(it.number) != except);
        match others.clone().find(|it| place.start < it.end() && it.start < place.end) {
            Some(it) => Err(mistake(format!("the partition would overlap number {}", it.number))),
            None => Ok(()),
        }
    }

    /// Adds a partition, and returns its number.
    pub fn add(&mut self, place: Range<u64>, kind: &str, name: &str) -> io::Result<u32> {
        let (most, is_kind) = match self.kind {
            Kind::Gpt => (ENTRY_COUNT, guid(kind).is_some()),
            Kind::Dos => (OLD_COUNT, old_kind(kind).is_some()),
        };
        if !is_kind || name.encode_utf16().count() > MOST_LETTERS {
            return Err(mistake("this name or kind does not fit into the partition table"));
        }
        self.check_place(&place, None)?;
        let is_free = |number: &u32| self.partitions.iter().all(|it| it.number != *number);
        let number = (1..=most as u32).find(is_free);
        let number = number.ok_or_else(|| mistake("the partition table is full"))?;
        self.partitions.push(Partition {
            number,
            start: place.start,
            sectors: place.end - place.start,
            kind: kind.to_owned(),
            name: name.to_owned(),
            is_active: false,
            uuid: random_guid()?,
            attributes: 0,
        });
        self.partitions.sort_by_key(|it| it.number);
        Ok(number)
    }

    pub fn get(&mut self, number: u32) -> io::Result<&mut Partition> {
        let mut all = self.partitions.iter_mut();
        let found = all.find(|it| it.number == number);
        found.ok_or_else(|| mistake("the partition doesn't exist"))
    }

    pub fn remove(&mut self, number: u32) -> io::Result<()> {
        self.get(number)?;
        self.partitions.retain(|it| it.number != number);
        Ok(())
    }

    pub fn resize(&mut self, number: u32, end: u64) -> io::Result<()> {
        let start = self.get(number)?.start;
        self.check_place(&(start..end), Some(number))?;
        self.get(number)?.sectors = end - start;
        Ok(())
    }

    pub fn rename(&mut self, number: u32, name: &str) -> io::Result<()> {
        if self.kind == Kind::Dos {
            return Err(mistake("msdos disk labels do not support partition names"));
        }
        if name.encode_utf16().count() > MOST_LETTERS {
            return Err(mistake("a name has at most 36 letters"));
        }
        self.get(number)?.name = name.to_owned();
        Ok(())
    }

    /// Writes all of the table. With a GPT, one of the two is always whole.
    pub fn write(&self, disk: &File) -> io::Result<()> {
        let mut boot = self.boot;
        boot[446..510].fill(0);
        put(&mut boot, 510, [0x55, 0xaa]);
        if self.kind == Kind::Dos {
            boot[440..444].copy_from_slice(&self.id[..4]);
            for it in &self.partitions {
                let entry = &mut boot[446 + (it.number as usize - 1) * 16..][..16];
                let short = |value: u64| {
                    let value = u32::try_from(value).map_err(|_| mistake("the disk is too large"));
                    value.map(u32::to_le_bytes)
                };
                entry[0] = if it.is_active { ACTIVE } else { 0 };
                // Nobody uses these any more: they say that the sectors after them count.
                put(entry, 1, [0xfe, 0xff, 0xff]);
                entry[4] = old_kind(&it.kind).unwrap_or(0x83);
                put(entry, 5, [0xfe, 0xff, 0xff]);
                put(entry, 8, short(it.start)?);
                put(entry, 12, short(it.sectors)?);
            }
            // The parts of a GPT must not be found again.
            for place in [1, self.sectors - 1] {
                let mut start = [0; 8];
                disk.read_exact_at(&mut start, place * SECTOR)?;
                if start == *SIGNATURE {
                    disk.write_all_at(&[0; SECTOR as usize], place * SECTOR)?;
                }
            }
            disk.write_all_at(&boot, 0)?;
            return disk.sync_all();
        }

        let mut entries = vec![0; ENTRY_COUNT * ENTRY_BYTES];
        for it in &self.partitions {
            let entry = &mut entries[(it.number as usize - 1) * ENTRY_BYTES..][..ENTRY_BYTES];
            let kind = guid(&it.kind).ok_or_else(|| mistake("unknown kind of partition"))?;
            put(entry, 0, kind);
            put(entry, 16, it.uuid);
            put(entry, 32, it.start.to_le_bytes());
            put(entry, 40, (it.end() - 1).to_le_bytes());
            put(entry, 48, it.attributes.to_le_bytes());
            for (unit, letter) in entry[56..].chunks_mut(2).zip(it.name.encode_utf16()) {
                unit.copy_from_slice(&letter.to_le_bytes());
            }
        }
        let last = self.sectors - 1;
        let header = |own: u64, other: u64, place: u64| {
            let mut header = [0; SECTOR as usize];
            put(&mut header, 0, *SIGNATURE);
            put(&mut header, 8, 0x0001_0000u32.to_le_bytes());
            put(&mut header, 12, (HEADER_BYTES as u32).to_le_bytes());
            put(&mut header, 24, own.to_le_bytes());
            put(&mut header, 32, other.to_le_bytes());
            put(&mut header, 40, self.usable().start.to_le_bytes());
            put(&mut header, 48, (self.usable().end - 1).to_le_bytes());
            put(&mut header, 56, self.id);
            put(&mut header, 72, place.to_le_bytes());
            put(&mut header, 80, (ENTRY_COUNT as u32).to_le_bytes());
            put(&mut header, 84, (ENTRY_BYTES as u32).to_le_bytes());
            put(&mut header, 88, crc32(&entries).to_le_bytes());
            let checksum = crc32(&header[..HEADER_BYTES]);
            put(&mut header, 16, checksum.to_le_bytes());
            header
        };
        // One entry that makes old programs see a full disk.
        let covered = u32::try_from(last).unwrap_or(u32::MAX).to_le_bytes();
        put(&mut boot, 446, [0, 0, 2, 0, PROTECTIVE, 0xff, 0xff, 0xff]);
        put(&mut boot, 454, 1u32.to_le_bytes());
        put(&mut boot, 458, covered);
        let copy = last - ENTRY_SECTORS;
        disk.write_all_at(&entries, copy * SECTOR)?;
        disk.write_all_at(&header(last, 1, copy), last * SECTOR)?;
        disk.sync_all()?;
        disk.write_all_at(&entries, 2 * SECTOR)?;
        disk.write_all_at(&header(1, last, 2), SECTOR)?;
        disk.write_all_at(&boot, 0)?;
        disk.sync_all()
    }
}

fn old_kind(kind: &str) -> Option<u8> {
    u8::from_str_radix(kind.strip_prefix("0x")?, 16).ok().filter(|kind| *kind != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disks;

    const SECTORS: u64 = 40_960;

    struct Disk(std::path::PathBuf, File);

    impl Disk {
        fn new(name: &str) -> Self {
            let name = format!("ristux-partitions-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            let file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            file.set_len(SECTORS * SECTOR).unwrap();
            Self(path, file)
        }
    }

    impl Drop for Disk {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn a_gpt_is_written_and_read() {
        let disk = Disk::new("gpt");
        assert!(Layout::read(&disk.1, SECTORS).is_err());
        let mut layout = Layout::new(Kind::Gpt, SECTORS, &disk.1).unwrap();
        assert_eq!(layout.free(), [2048..40_927]);
        assert_eq!(layout.add(2048..4096, BIOS_BOOT, "").unwrap(), 1);
        assert_eq!(layout.add(8192..20_480, LINUX, "Ménage à 2").unwrap(), 2);
        assert_eq!(layout.free(), [4096..8192, 20_480..40_927]);
        layout.write(&disk.1).unwrap();

        let table = disks::table(&disk.1).unwrap();
        assert_eq!((table.kind, table.entries.len()), ("gpt", 2));
        assert_eq!(table.entries[0].kind, BIOS_BOOT);
        let second = &table.entries[1];
        assert_eq!((second.start, second.sectors), (8192, 12_288));
        assert_eq!((&*second.kind, &*second.label), (LINUX, "Ménage à 2"));

        let mut again = Layout::read(&disk.1, SECTORS).unwrap();
        assert_eq!(again.partitions, layout.partitions);
        again.remove(1).unwrap();
        assert!(again.remove(1).is_err());
        // The first number that is free is used again.
        assert_eq!(again.add(4096..8192, BASIC_DATA, "x").unwrap(), 1);
        again.resize(2, 30_720).unwrap();
        again.rename(2, "home").unwrap();
        again.write(&disk.1).unwrap();
        let table = disks::table(&disk.1).unwrap();
        assert_eq!(table.entries[1].sectors, 22_528);
        assert_eq!(table.entries[1].uuid, second.uuid, "it is still the same one");
    }

    #[test]
    fn the_copy_at_the_end_helps() {
        let disk = Disk::new("copy");
        let mut layout = Layout::new(Kind::Gpt, SECTORS, &disk.1).unwrap();
        layout.add(2048..4096, LINUX, "kept").unwrap();
        layout.write(&disk.1).unwrap();
        disk.1.write_all_at(&[7; 600], 2 * SECTOR).unwrap();
        let again = Layout::read(&disk.1, SECTORS).unwrap();
        assert_eq!(again.partitions, layout.partitions);
        again.write(&disk.1).unwrap();
        assert_eq!(disks::table(&disk.1).unwrap().entries[0].label, "kept");
        disk.1.write_all_at(&[7; 600], 2 * SECTOR).unwrap();
        disk.1.write_all_at(&[7; 600], (SECTORS - 33) * SECTOR).unwrap();
        assert!(Layout::read(&disk.1, SECTORS).is_err());
    }

    #[test]
    fn places_are_checked() {
        let disk = Disk::new("places");
        let mut layout = Layout::new(Kind::Gpt, SECTORS, &disk.1).unwrap();
        layout.add(4096..8192, LINUX, "").unwrap();
        for wrong in [0..4096, 2048..4097, 8191..9000, 5000..6000, 9000..9000, 9000..SECTORS] {
            assert!(layout.add(wrong.clone(), LINUX, "").is_err(), "{wrong:?}");
        }
        layout.add(8192..9000, LINUX, "").unwrap();
        assert!(layout.resize(1, 8193).is_err());
        assert!(layout.add(10_240..12_288, "0x83", "").is_err());
        assert!(layout.add(10_240..12_288, LINUX, &"long".repeat(10)).is_err());
        assert!(Layout::new(Kind::Gpt, 1000, &disk.1).is_err());
    }

    #[test]
    fn old_tables_have_four() {
        let disk = Disk::new("old");
        let mut before = Layout::new(Kind::Gpt, SECTORS, &disk.1).unwrap();
        before.add(2048..4096, LINUX, "").unwrap();
        before.write(&disk.1).unwrap();
        let mut layout = Layout::new(Kind::Dos, SECTORS, &disk.1).unwrap();
        for index in 0..4 {
            let start = 2048 * (index + 1);
            layout.add(start..start + 2048, "0xc", "").unwrap();
        }
        assert!(layout.add(20_480..22_528, "0x83", "").is_err());
        layout.get(2).unwrap().is_active = true;
        layout.write(&disk.1).unwrap();
        let again = Layout::read(&disk.1, SECTORS).unwrap();
        assert_eq!((again.kind, &again.partitions), (Kind::Dos, &layout.partitions_without_ids()));
        assert_eq!(disks::table(&disk.1).unwrap().kind, "dos");
        // Nothing of the other table is left.
        let mut start = [0; 8];
        disk.1.read_exact_at(&mut start, (SECTORS - 1) * SECTOR).unwrap();
        assert_eq!(start, [0; 8]);
    }

    impl Layout {
        fn partitions_without_ids(&self) -> Vec<Partition> {
            let without = |it: &Partition| Partition { uuid: [0; 16], ..it.clone() };
            self.partitions.iter().map(without).collect()
        }
    }
}
