//! Partition tables: GPT, and the older MBR format.

use alloc::{format, string::String, sync::Arc, vec, vec::Vec};

use super::block::{self, Disk};

const SECTOR: usize = 512;
/// MBR entry type that only says: this disk uses GPT.
const PROTECTIVE: u8 = 0xee;
/// Real tables have 128 entries.
const MAX_ENTRIES: usize = 256;

pub type Guid = [u8; 16];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Partition {
    pub number: u32,
    pub start: u64,
    pub sectors: u64,
    /// The partition's own identifier. MBR partitions have none.
    pub guid: Option<Guid>,
}

/// Reads the table of a disk.
pub fn read(disk: &Disk) -> Vec<Partition> {
    parse(disk.sectors, |sector, buffer| {
        disk.read_sectors(sector, buffer).is_ok()
    })
}

/// Finds a partition by an identifier like `0fc63daf-8483-4772-8e79-3d69d8477de4`.
pub fn find(guid: &str) -> Option<(Arc<Disk>, Partition)> {
    let guid = parse_guid(guid)?;
    block::all().into_iter().find_map(|disk| {
        let mut partitions = read(&disk).into_iter();
        let found = partitions.find(|partition| partition.guid == Some(guid))?;
        Some((disk, found))
    })
}

fn parse(sectors: u64, mut read: impl FnMut(u64, &mut [u8]) -> bool) -> Vec<Partition> {
    let mut boot = [0u8; SECTOR];
    if sectors < 2 || !read(0, &mut boot) || boot[510..] != [0x55, 0xaa] {
        return Vec::new();
    }
    let entries = boot[446..510].chunks(16);
    if entries.clone().any(|entry| entry[4] == PROTECTIVE) {
        // The second copy of the table is at the end of the disk.
        return [1, sectors - 1]
            .into_iter()
            .find_map(|header| parse_gpt(header, sectors, &mut read))
            .unwrap_or_default();
    }
    entries
        .zip(1..)
        .filter(|(entry, _)| entry[4] != 0)
        .map(|(entry, number)| Partition {
            number,
            start: read_u32(entry, 8).into(),
            sectors: read_u32(entry, 12).into(),
            guid: None,
        })
        .filter(|partition| is_inside(partition, sectors))
        .collect()
}

fn parse_gpt(
    header_sector: u64,
    sectors: u64,
    read: &mut impl FnMut(u64, &mut [u8]) -> bool,
) -> Option<Vec<Partition>> {
    let mut header = [0u8; SECTOR];
    if !read(header_sector, &mut header) || !header.starts_with(b"EFI PART") {
        return None;
    }
    let header_bytes = read_u32(&header, 12) as usize;
    let checksum = read_u32(&header, 16);
    header[16..20].fill(0);
    if !(92..=SECTOR).contains(&header_bytes)
        || crc32(&header[..header_bytes]) != checksum
        || read_u64(&header, 24) != header_sector
    {
        return None;
    }
    let count = read_u32(&header, 80) as usize;
    let entry_bytes = read_u32(&header, 84) as usize;
    if count > MAX_ENTRIES || !matches!(entry_bytes, 128 | 256 | 512) {
        return None;
    }
    let mut table = vec![0u8; (count * entry_bytes).next_multiple_of(SECTOR)];
    if !read(read_u64(&header, 72), &mut table)
        || crc32(&table[..count * entry_bytes]) != read_u32(&header, 88)
    {
        return None;
    }
    let partitions = table[..count * entry_bytes]
        .chunks(entry_bytes)
        .zip(1..)
        .filter(|(entry, _)| entry[..16] != [0; 16])
        .filter_map(|(entry, number)| {
            let start = read_u64(entry, 32);
            Some(Partition {
                number,
                start,
                sectors: read_u64(entry, 40).checked_sub(start)?.checked_add(1)?,
                guid: entry[16..32].try_into().ok(),
            })
        })
        .filter(|partition| is_inside(partition, sectors))
        .collect();
    Some(partitions)
}

fn is_inside(partition: &Partition, sectors: u64) -> bool {
    let end = partition.start.checked_add(partition.sectors);
    partition.start != 0 && partition.sectors != 0 && end.is_some_and(|end| end <= sectors)
}

/// The order of the bytes in the text. The first three fields are stored with the lowest byte
/// first.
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

pub fn parse_guid(text: &str) -> Option<Guid> {
    let bytes = text.as_bytes();
    if bytes.len() != 36 || [8, 13, 18, 23].iter().any(|index| bytes[*index] != b'-') {
        return None;
    }
    let mut digits = text
        .chars()
        .filter(|letter| *letter != '-')
        .map(|letter| letter.to_digit(16));
    let mut guid = [0; 16];
    for index in ORDER {
        guid[index] = (digits.next()?? << 4 | digits.next()??) as u8;
    }
    digits.next().is_none().then_some(guid)
}

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            crc >> 1 ^ 0xedb8_8320 * (crc & 1)
        })
    })
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    (0..4).fold(0, |value, i| {
        value | u32::from(bytes[offset + i]) << (8 * i)
    })
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from(read_u32(bytes, offset)) | u64::from(read_u32(bytes, offset + 4)) << 32
}

pub fn self_test() -> bool {
    const SECTORS: u64 = 100;
    const GUID: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";
    let read_from = |disk: &[u8], sector: u64, buffer: &mut [u8]| {
        let start = sector as usize * SECTOR;
        match disk.get(start..start + buffer.len()) {
            Some(data) => {
                buffer.copy_from_slice(data);
                true
            }
            None => false,
        }
    };

    let mut disk = vec![0u8; SECTORS as usize * SECTOR];
    let blank = parse(SECTORS, |sector, buffer| read_from(&disk, sector, buffer));
    disk[510..512].copy_from_slice(&[0x55, 0xaa]);
    // Two MBR partitions, of which the second does not fit on the disk.
    disk[450] = 0x83;
    disk[454] = 10;
    disk[458] = 90;
    disk[466] = 0x83;
    disk[470] = 11;
    disk[474] = 90;
    let mbr = parse(SECTORS, |sector, buffer| read_from(&disk, sector, buffer));

    // One GPT partition, in the third entry of a table with four.
    disk[450] = PROTECTIVE;
    let entry = 2 * SECTOR + 2 * 128;
    disk[entry] = 1;
    disk[entry + 16..entry + 32].copy_from_slice(&parse_guid(GUID).unwrap_or_default());
    disk[entry + 32] = 40;
    disk[entry + 40] = 59;
    let table_checksum = crc32(&disk[2 * SECTOR..3 * SECTOR]);
    for sector in [1, SECTORS as usize - 1] {
        let header = &mut disk[sector * SECTOR..][..SECTOR];
        header[..8].copy_from_slice(b"EFI PART");
        header[12] = 92;
        header[24] = sector as u8;
        header[72] = 2;
        header[80] = 4;
        header[84] = 128;
        header[88..92].copy_from_slice(&table_checksum.to_le_bytes());
        let checksum = crc32(&header[..92]);
        header[16..20].copy_from_slice(&checksum.to_le_bytes());
    }
    let gpt = parse(SECTORS, |sector, buffer| read_from(&disk, sector, buffer));
    disk[SECTOR + 40] ^= 1;
    let from_backup = parse(SECTORS, |sector, buffer| read_from(&disk, sector, buffer));
    disk[entry + 40] = 60;
    let damaged = parse(SECTORS, |sector, buffer| read_from(&disk, sector, buffer));

    let expected = Partition {
        number: 3,
        start: 40,
        sectors: 20,
        guid: parse_guid(GUID),
    };
    crc32(b"123456789") == 0xcbf4_3926
        && expected
            .guid
            .is_some_and(|guid| guid.starts_with(&[0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84]))
        && blank.is_empty()
        && mbr.len() == 1
        && (mbr[0].number, mbr[0].start, mbr[0].sectors) == (1, 10, 90)
        && gpt == [expected]
        && from_backup == [expected]
        && damaged.is_empty()
}
