//! Partition tables: GPT, as defined by the UEFI specification, and the older one of PCs (MBR).

use alloc::{format, string::String, vec, vec::Vec};
use core::ops::Range;

pub const SECTOR: usize = 512;
const SIGNATURE: &[u8; 8] = b"EFI PART";
const MARK: [u8; 2] = [0x55, 0xaa];
const HEADER_BYTES: usize = 92;
pub const ENTRY_COUNT: usize = 128;
const ENTRY_BYTES: usize = 128;
const ENTRY_SECTORS: u64 = (ENTRY_COUNT * ENTRY_BYTES / SECTOR) as u64;
/// Boot sector, header, and entries.
pub const PRIMARY_SECTORS: u64 = 2 + ENTRY_SECTORS;
/// Entries and header, at the end of the disk.
pub const BACKUP_SECTORS: u64 = ENTRY_SECTORS + 1;
/// The entries of a table that is no usual one can take so much.
const MOST_BYTES: usize = 1 << 17;
/// The letters of a name, in units of UTF-16.
pub const NAME_UNITS: usize = 36;
/// An old table has no room for more.
pub const OLD_COUNT: usize = 4;
/// Where the old entries are in the first sector, and how long each is.
const OLD_START: usize = 446;
const OLD_BYTES: usize = 16;
/// The kind of an old entry that only says: this disk has a GPT.
const PROTECTIVE: u8 = 0xee;
const ACTIVE: u8 = 0x80;

/// An identifier, as it is on the disk.
pub type Guid = [u8; 16];

pub const EFI_SYSTEM: Guid = known("c12a7328-f81f-11d2-ba4b-00a0c93ec93b");
pub const BIOS_BOOT: Guid = known("21686148-6449-6e6f-744e-656564454649");
pub const LINUX: Guid = known("0fc63daf-8483-4772-8e79-3d69d8477de4");
pub const LINUX_ENCRYPTED: Guid = known("ca7d7ccb-63ed-4c53-861c-1742536059cc");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Gpt,
    /// The table of old PCs, in the first sector.
    Dos,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    /// From 1 on.
    pub number: u32,
    pub start: u64,
    pub sectors: u64,
    pub kind: Guid,
    /// An old table has this instead of the other one.
    pub old_kind: u8,
    pub id: Guid,
    pub attributes: u64,
    pub name: [u16; NAME_UNITS],
    /// An old computer starts from it.
    pub is_active: bool,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            number: 0,
            start: 0,
            sectors: 0,
            kind: [0; 16],
            old_kind: 0,
            id: [0; 16],
            attributes: 0,
            name: [0; NAME_UNITS],
            is_active: false,
        }
    }
}

impl Entry {
    pub fn end(&self) -> u64 {
        self.start.saturating_add(self.sectors)
    }

    pub fn is_inside(&self, sectors: u64) -> bool {
        let end = self.start.checked_add(self.sectors);
        self.start != 0 && self.sectors != 0 && end.is_some_and(|end| end <= sectors)
    }

    pub fn name(&self) -> String {
        let len = self.name.iter().position(|unit| *unit == 0);
        String::from_utf16_lossy(&self.name[..len.unwrap_or(NAME_UNITS)])
    }
}

/// None if it is too long.
pub fn name_units(text: &str) -> Option<[u16; NAME_UNITS]> {
    let mut units = [0; NAME_UNITS];
    let mut places = units.iter_mut();
    for unit in text.encode_utf16() {
        *places.next()? = unit;
    }
    Some(units)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Table {
    pub kind: Kind,
    /// Of the disk. An old table has only the first four bytes.
    pub id: Guid,
    /// The first sector, which can have a boot loader.
    pub boot: [u8; SECTOR],
    /// The sectors that partitions can have, as a GPT says.
    pub usable: Range<u64>,
    /// In the order of their numbers.
    pub entries: Vec<Entry>,
    /// Whether it is like those that `gpt_bytes` makes, so that it can be changed.
    pub is_usual: bool,
    /// The sector with the other copy, if this is the first one, and None if that is damaged.
    pub copy: Option<u64>,
}

/// What a GPT consists of.
pub struct Tables {
    /// For the start of the disk.
    pub primary: Vec<u8>,
    /// For the last `BACKUP_SECTORS` sectors.
    pub backup: Vec<u8>,
}

/// Reads the table of a disk. `read` gets a sector, and fills the whole buffer or returns false. When it is not
/// known how many sectors there are, the copy at the end cannot help.
pub fn read(sectors: Option<u64>, mut read: impl FnMut(u64, &mut [u8]) -> bool) -> Option<Table> {
    let mut boot = [0; SECTOR];
    if !read(0, &mut boot) || boot[SECTOR - 2..] != MARK {
        return None;
    }
    let old = boot[OLD_START..SECTOR - 2].chunks_exact(OLD_BYTES);
    if old.clone().any(|entry| entry[4] == PROTECTIVE) {
        let last = sectors.and_then(|sectors| sectors.checked_sub(1));
        let places = [Some(1), last].into_iter().flatten();
        return places.into_iter().find_map(|place| read_gpt(place, &boot, &mut read));
    }
    let used = old.zip(1..).filter(|(entry, _)| entry[4] != 0);
    let entries = used.map(|(entry, number)| Entry {
        number,
        start: short(entry, 8).into(),
        sectors: short(entry, 12).into(),
        old_kind: entry[4],
        is_active: entry[0] == ACTIVE,
        ..Entry::default()
    });
    let entries = entries.collect();
    let mut id = [0; 16];
    id[..4].copy_from_slice(&boot[440..444]);
    // The first sector of a volume without partitions has the same mark, and other bytes here.
    let mut starts = (0..OLD_COUNT).map(|index| boot[OLD_START + index * OLD_BYTES]);
    let is_usual = starts.all(|start| matches!(start, 0 | ACTIVE));
    Some(Table {
        kind: Kind::Dos,
        id,
        boot,
        usable: 1..u64::from(u32::MAX) + 1,
        entries,
        is_usual,
        copy: None,
    })
}

fn read_gpt(
    place: u64,
    boot: &[u8; SECTOR],
    read: &mut impl FnMut(u64, &mut [u8]) -> bool,
) -> Option<Table> {
    let mut header = [0; SECTOR];
    if !read(place, &mut header) || !header.starts_with(SIGNATURE) {
        return None;
    }
    let header_bytes = short(&header, 12) as usize;
    let checksum = short(&header, 16);
    header[16..20].fill(0);
    if !(HEADER_BYTES..=SECTOR).contains(&header_bytes)
        || crc32(&header[..header_bytes]) != checksum
        || long(&header, 24) != place
    {
        return None;
    }
    let (count, entry_bytes) = (short(&header, 80) as usize, short(&header, 84) as usize);
    let bytes = count.checked_mul(entry_bytes).filter(|bytes| *bytes <= MOST_BYTES)?;
    if entry_bytes < ENTRY_BYTES || !entry_bytes.is_power_of_two() {
        return None;
    }
    let mut table = vec![0; bytes.next_multiple_of(SECTOR)];
    if !read(long(&header, 72), &mut table) || crc32(&table[..bytes]) != short(&header, 88) {
        return None;
    }
    let used = table[..bytes].chunks_exact(entry_bytes).zip(1..);
    let entries = used.filter(|(entry, _)| entry[..16] != [0; 16]).map(|(entry, number)| {
        let start = long(entry, 32);
        let mut name = [0; NAME_UNITS];
        for (unit, bytes) in name.iter_mut().zip(entry[56..].chunks_exact(2)) {
            *unit = u16::from_le_bytes([bytes[0], bytes[1]]);
        }
        Entry {
            number,
            start,
            sectors: long(entry, 40).saturating_add(1).saturating_sub(start),
            kind: sixteen(entry, 0),
            id: sixteen(entry, 16),
            attributes: long(entry, 48),
            name,
            ..Entry::default()
        }
    });
    Some(Table {
        kind: Kind::Gpt,
        id: sixteen(&header, 56),
        boot: *boot,
        usable: long(&header, 40)..long(&header, 48).saturating_add(1),
        entries: entries.collect(),
        is_usual: (header_bytes, count, entry_bytes) == (HEADER_BYTES, ENTRY_COUNT, ENTRY_BYTES),
        copy: (place == 1).then(|| long(&header, 32)),
    })
}

/// The sectors that partitions of a new GPT can have.
pub fn usable(sectors: u64) -> Range<u64> {
    PRIMARY_SECTORS..sectors.saturating_sub(BACKUP_SECTORS)
}

impl Table {
    /// Both copies, for a disk with so many sectors. Before that, the first sector keeps its boot loader, and gets
    /// one entry that makes old programs see a full disk.
    pub fn gpt_bytes(&self, sectors: u64) -> Tables {
        let mut entries = vec![0; ENTRY_COUNT * ENTRY_BYTES];
        for it in &self.entries {
            let entry = &mut entries[(it.number as usize - 1) * ENTRY_BYTES..][..ENTRY_BYTES];
            put(entry, 0, it.kind);
            put(entry, 16, it.id);
            put(entry, 32, it.start.to_le_bytes());
            put(entry, 40, (it.end() - 1).to_le_bytes());
            put(entry, 48, it.attributes.to_le_bytes());
            for (bytes, unit) in entry[56..].chunks_exact_mut(2).zip(it.name) {
                bytes.copy_from_slice(&unit.to_le_bytes());
            }
        }
        let header = |own: u64, other: u64, place: u64| {
            let mut header = [0; SECTOR];
            put(&mut header, 0, *SIGNATURE);
            put(&mut header, 8, 0x0001_0000u32.to_le_bytes());
            put(&mut header, 12, (HEADER_BYTES as u32).to_le_bytes());
            put(&mut header, 24, own.to_le_bytes());
            put(&mut header, 32, other.to_le_bytes());
            put(&mut header, 40, self.usable.start.to_le_bytes());
            put(&mut header, 48, (self.usable.end - 1).to_le_bytes());
            put(&mut header, 56, self.id);
            put(&mut header, 72, place.to_le_bytes());
            put(&mut header, 80, (ENTRY_COUNT as u32).to_le_bytes());
            put(&mut header, 84, (ENTRY_BYTES as u32).to_le_bytes());
            put(&mut header, 88, crc32(&entries).to_le_bytes());
            // Computed while its own field is still zero.
            let checksum = crc32(&header[..HEADER_BYTES]);
            put(&mut header, 16, checksum.to_le_bytes());
            header
        };
        let last = sectors - 1;
        let mut boot = self.boot;
        boot[OLD_START..].fill(0);
        let covered = u32::try_from(last).unwrap_or(u32::MAX);
        put(&mut boot, OLD_START, [0, 0, 2, 0, PROTECTIVE, 0xff, 0xff, 0xff]);
        put(&mut boot, OLD_START + 8, 1u32.to_le_bytes());
        put(&mut boot, OLD_START + 12, covered.to_le_bytes());
        put(&mut boot, SECTOR - 2, MARK);
        Tables {
            primary: [&boot[..], &header(1, last, 2), &entries].concat(),
            backup: [&entries[..], &header(last, 1, sectors - BACKUP_SECTORS)].concat(),
        }
    }

    /// The first sector with an old table. None if it cannot say where something is.
    pub fn old_bytes(&self) -> Option<[u8; SECTOR]> {
        let mut boot = self.boot;
        boot[OLD_START..].fill(0);
        put(&mut boot, SECTOR - 2, MARK);
        boot[440..444].copy_from_slice(&self.id[..4]);
        for it in &self.entries {
            let entry = &mut boot[OLD_START + (it.number as usize - 1) * OLD_BYTES..][..OLD_BYTES];
            entry[0] = if it.is_active { ACTIVE } else { 0 };
            // Nobody uses these any more: they say that the sectors after them count.
            put(entry, 1, [0xfe, 0xff, 0xff]);
            entry[4] = it.old_kind;
            put(entry, 5, [0xfe, 0xff, 0xff]);
            put(entry, 8, u32::try_from(it.start).ok()?.to_le_bytes());
            put(entry, 12, u32::try_from(it.sectors).ok()?.to_le_bytes());
        }
        Some(boot)
    }
}

/// The order of the bytes in the text. The first three parts have the lowest byte first on the disk.
const ORDER: [usize; 16] = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];

pub fn guid_text(guid: &Guid) -> String {
    let mut text = String::with_capacity(36);
    for (position, index) in ORDER.into_iter().enumerate() {
        if matches!(position, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text.push_str(&format!("{:02x}", guid[index]));
    }
    text
}

/// Reads an identifier such as `0fc63daf-8483-4772-8e79-3d69d8477de4`.
pub const fn parse_guid(text: &str) -> Option<Guid> {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return None;
    }
    let mut guid = [0; 16];
    let (mut at, mut position) = (0, 0);
    while position < 16 {
        if matches!(at, 8 | 13 | 18 | 23) {
            if bytes[at] != b'-' {
                return None;
            }
            at += 1;
        }
        let digits = ((bytes[at] as char).to_digit(16), (bytes[at + 1] as char).to_digit(16));
        let (Some(high), Some(low)) = digits else {
            return None;
        };
        guid[ORDER[position]] = (high << 4 | low) as u8;
        at += 2;
        position += 1;
    }
    Some(guid)
}

const fn known(text: &str) -> Guid {
    match parse_guid(text) {
        Some(guid) => guid,
        None => panic!("this is no identifier"),
    }
}

/// Makes an identifier out of random bytes.
pub fn random_guid(mut random: Guid) -> Guid {
    // Version 4 (random), in the usual variant.
    random[7] = random[7] & 0x0f | 0x40;
    random[8] = random[8] & 0x3f | 0x80;
    random
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = byte as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = crc >> 1 ^ 0xedb8_8320 * (crc & 1);
            bit += 1;
        }
        table[byte] = crc;
        byte += 1;
    }
    table
};

pub fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, byte| crc >> 8 ^ CRC_TABLE[usize::from(crc as u8 ^ byte)])
}

fn sixteen(bytes: &[u8], at: usize) -> Guid {
    let mut id = [0; 16];
    id.copy_from_slice(&bytes[at..at + 16]);
    id
}

fn short(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn long(bytes: &[u8], at: usize) -> u64 {
    u64::from(short(bytes, at)) | u64::from(short(bytes, at + 4)) << 32
}

fn put<const N: usize>(bytes: &mut [u8], at: usize, value: [u8; N]) {
    bytes[at..at + N].copy_from_slice(&value);
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECTORS: u64 = 5000;

    fn read_from(disk: &[u8]) -> Option<Table> {
        read(Some(disk.len() as u64 / SECTOR as u64), |sector, buffer| {
            let there = usize::try_from(sector).ok().and_then(|sector| sector.checked_mul(SECTOR));
            let there = there.and_then(|start| disk.get(start..start.checked_add(buffer.len())?));
            there.map(|bytes| buffer.copy_from_slice(bytes)).is_some()
        })
    }

    fn new(kind: Kind) -> Table {
        Table {
            kind,
            id: *b"0123456789abcdef",
            boot: [7; SECTOR],
            usable: usable(SECTORS),
            entries: vec![
                Entry {
                    number: 1,
                    start: 40,
                    sectors: 20,
                    kind: LINUX,
                    old_kind: 0x83,
                    id: [1; 16],
                    attributes: 4,
                    name: name_units("Ménage à 2").unwrap(),
                    is_active: true,
                },
                Entry { number: 3, start: 2048, sectors: 1000, kind: EFI_SYSTEM, old_kind: 0xef, ..Entry::default() },
            ],
            is_usual: true,
            copy: Some(SECTORS - 1),
        }
    }

    fn disk() -> Vec<u8> {
        let tables = new(Kind::Gpt).gpt_bytes(SECTORS);
        let mut disk = vec![0; SECTORS as usize * SECTOR];
        disk[..tables.primary.len()].copy_from_slice(&tables.primary);
        let end = disk.len() - tables.backup.len();
        disk[end..].copy_from_slice(&tables.backup);
        disk
    }

    #[test]
    fn a_gpt_comes_back() {
        let mut disk = disk();
        let found = read_from(&disk).unwrap();
        let wanted = new(Kind::Gpt);
        // The marks of an old table are not part of a GPT.
        let mut entries = wanted.entries.clone();
        entries.iter_mut().for_each(|entry| (entry.old_kind, entry.is_active) = (0, false));
        assert_eq!((found.kind, found.id, &found.usable), (Kind::Gpt, wanted.id, &wanted.usable));
        assert_eq!((&found.entries, found.is_usual, found.copy), (&entries, true, wanted.copy));
        assert_eq!(found.entries[0].name(), "Ménage à 2");
        assert_eq!(found.boot[..OLD_START], wanted.boot[..OLD_START]);
        // The other copy helps.
        disk[SECTOR + 40] ^= 1;
        let copy = read_from(&disk).unwrap();
        assert_eq!((&copy.entries, copy.copy), (&entries, None));
        assert_eq!(copy.gpt_bytes(SECTORS).primary, found.gpt_bytes(SECTORS).primary);
        let end = disk.len() - BACKUP_SECTORS as usize * SECTOR;
        disk[end + 32] ^= 1;
        assert_eq!(read_from(&disk), None);
    }

    #[test]
    fn an_old_table_comes_back() {
        let table = new(Kind::Dos);
        let mut disk = vec![0; SECTORS as usize * SECTOR];
        assert_eq!(read_from(&disk), None);
        disk[..SECTOR].copy_from_slice(&table.old_bytes().unwrap());
        let found = read_from(&disk).unwrap();
        assert_eq!((found.kind, &found.id[..5], found.is_usual), (Kind::Dos, &b"0123\0"[..], true));
        let of = |entry: &Entry| (entry.number, entry.start, entry.sectors, entry.old_kind, entry.is_active);
        let found: Vec<_> = found.entries.iter().map(of).collect();
        assert_eq!(found, [(1, 40, 20, 0x83, true), (3, 2048, 1000, 0xef, false)]);
        disk[OLD_START] = 0x12;
        assert!(!read_from(&disk).unwrap().is_usual);
        let far = Entry { number: 2, start: 1 << 32, sectors: 1, ..Entry::default() };
        assert!(Table { entries: vec![far], ..table }.old_bytes().is_none());
    }

    #[test]
    fn places() {
        let entry = |start, sectors| Entry { start, sectors, ..Entry::default() };
        assert!(entry(1, 99).is_inside(100));
        for wrong in [entry(0, 5), entry(5, 0), entry(1, 100), entry(5, u64::MAX)] {
            assert!(!wrong.is_inside(100), "{wrong:?}");
        }
    }

    /// Sticks come from strangers. Also with right checksums, anything can be in them.
    #[test]
    fn nonsense() {
        let right = disk();
        let mut number = 1u64;
        let mut random = |end: usize| {
            number ^= number << 13;
            number ^= number >> 7;
            number ^= number << 17;
            (number.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16) as usize % end
        };
        for _ in 0..3000 {
            let mut disk = right.clone();
            for _ in 0..1 + random(4) {
                let at = [8 + random(90), random(4 * SECTOR)][random(2)];
                disk[SECTOR + at] = [0, 1, 0x7f, 0xff, random(256) as u8][random(5)];
            }
            let bytes = (short(&disk, SECTOR + 80) as usize).saturating_mul(short(&disk, SECTOR + 84) as usize);
            let sum = crc32(&disk[2 * SECTOR..][..bytes.min(MOST_BYTES)]);
            put(&mut disk, SECTOR + 88, sum.to_le_bytes());
            put(&mut disk, SECTOR + 16, [0; 4]);
            let sum = crc32(&disk[SECTOR..][..(short(&disk, SECTOR + 12) as usize).min(SECTOR)]);
            put(&mut disk, SECTOR + 16, sum.to_le_bytes());
            for entry in read_from(&disk).expect("the copy is right").entries {
                let _ = (entry.end(), entry.is_inside(SECTORS), entry.name());
            }
        }
    }

    #[test]
    fn identifiers() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(&BIOS_BOOT, b"Hah!IdontNeedEFI");
        assert_eq!(LINUX[..6], [0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84]);
        let text = "0fc63daf-8483-4772-8e79-3d69d8477de4";
        assert_eq!(guid_text(&parse_guid(text).unwrap()), text);
        assert_eq!(parse_guid(&text.to_uppercase()), Some(LINUX));
        for wrong in ["", &text[1..], "0fc63daf-8483-4772-8e79-3d69d8477dex", "0fc63daf08483-4772-8e79-3d69d8477de4"] {
            assert_eq!(parse_guid(wrong), None, "{wrong}");
        }
        assert_eq!(name_units(&"a".repeat(37)), None);
    }
}
