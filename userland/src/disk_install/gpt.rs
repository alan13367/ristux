//! GUID partition tables, as defined by the UEFI specification.

use alloc::{vec, vec::Vec};

use super::SECTOR;

pub const BOOT_CODE_BYTES: usize = 440;
const SIGNATURE: &[u8; 8] = b"EFI PART";
const HEADER_BYTES: usize = 92;
const ENTRY_COUNT: usize = 128;
const ENTRY_BYTES: usize = 128;
const ENTRY_SECTORS: u64 = (ENTRY_COUNT * ENTRY_BYTES) as u64 / SECTOR;
/// Boot sector, header, and entries.
pub const PRIMARY_SECTORS: u64 = 2 + ENTRY_SECTORS;
/// Entries and header, at the end of the disk.
pub const BACKUP_SECTORS: u64 = ENTRY_SECTORS + 1;

pub type Guid = [u8; 16];

pub const EFI_SYSTEM: Guid = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];
pub const BIOS_BOOT: Guid = *b"Hah!IdontNeedEFI";
pub const LINUX_DATA: Guid = [
    0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4,
];
#[allow(dead_code)]
pub const ENCRYPTED: Guid = [
    0xcb, 0x7c, 0x7d, 0xca, 0xed, 0x63, 0x53, 0x4c, 0x86, 0x1c, 0x17, 0x42, 0x53, 0x60, 0x59, 0xcc,
];

pub struct Partition {
    pub kind: Guid,
    pub id: Guid,
    pub first: u64,
    /// The sector after the last one.
    pub end: u64,
    pub name: &'static str,
}

pub struct Tables {
    /// For the start of the disk.
    pub primary: Vec<u8>,
    /// For the last `BACKUP_SECTORS` sectors.
    pub backup: Vec<u8>,
}

pub fn tables(
    disk_sectors: u64,
    disk_id: Guid,
    partitions: &[Partition],
    boot_code: &[u8; BOOT_CODE_BYTES],
) -> Tables {
    let mut entries = vec![0u8; ENTRY_COUNT * ENTRY_BYTES];
    for (entry, partition) in entries.chunks_mut(ENTRY_BYTES).zip(partitions) {
        fill_entry(entry, partition);
    }
    let mut header = [0u8; SECTOR as usize];
    header[..8].copy_from_slice(SIGNATURE);
    header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    header[12..16].copy_from_slice(&(HEADER_BYTES as u32).to_le_bytes());
    header[40..48].copy_from_slice(&PRIMARY_SECTORS.to_le_bytes());
    header[48..56].copy_from_slice(&(disk_sectors - BACKUP_SECTORS - 1).to_le_bytes());
    header[56..72].copy_from_slice(&disk_id);
    header[80..84].copy_from_slice(&(ENTRY_COUNT as u32).to_le_bytes());
    header[84..88].copy_from_slice(&(ENTRY_BYTES as u32).to_le_bytes());
    let boot_sector = protective_boot_sector(disk_sectors, boot_code);
    finish(disk_sectors, &boot_sector, &header, &entries)
}

fn fill_entry(entry: &mut [u8], partition: &Partition) {
    entry[..16].copy_from_slice(&partition.kind);
    entry[16..32].copy_from_slice(&partition.id);
    entry[32..40].copy_from_slice(&partition.first.to_le_bytes());
    entry[40..48].copy_from_slice(&(partition.end - 1).to_le_bytes());
    for (unit, letter) in entry[56..].chunks_mut(2).zip(partition.name.encode_utf16()) {
        unit.copy_from_slice(&letter.to_le_bytes());
    }
}

/// Makes both tables. `header` lacks only the positions and the checksums.
fn finish(disk_sectors: u64, boot_sector: &[u8], header: &[u8], entries: &[u8]) -> Tables {
    let header = |own_sector: u64, other_sector: u64, entries_sector: u64| {
        let mut header = header.to_vec();
        header[16..20].fill(0);
        header[24..32].copy_from_slice(&own_sector.to_le_bytes());
        header[32..40].copy_from_slice(&other_sector.to_le_bytes());
        header[72..80].copy_from_slice(&entries_sector.to_le_bytes());
        header[88..92].copy_from_slice(&crc32(entries).to_le_bytes());
        // Computed while its own field is still zero.
        let checksum = crc32(&header[..HEADER_BYTES]);
        header[16..20].copy_from_slice(&checksum.to_le_bytes());
        header
    };
    let last = disk_sectors - 1;
    let primary = [boot_sector, &header(1, last, 2), entries].concat();
    let backup = [entries, &header(last, 1, disk_sectors - BACKUP_SECTORS)].concat();
    Tables { primary, backup }
}

/// Adds partitions to a table, and changes nothing else in it. `old` is the start of the disk,
/// with `PRIMARY_SECTORS` sectors. Returns the number of the first new one; the others follow.
#[allow(dead_code)]
pub fn add(
    disk_sectors: u64,
    old: &[u8],
    partitions: &[Partition],
) -> Result<(Tables, u32), &'static str> {
    const UNUSUAL: &str = "the partition table of the disk is damaged or unusual";
    let sector = SECTOR as usize;
    if old.len() != PRIMARY_SECTORS as usize * sector {
        return Err(UNUSUAL);
    }
    let (boot_sector, rest) = old.split_at(sector);
    let (header, entries) = rest.split_at(sector);
    let number = |offset: usize| {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&header[offset..offset + 8]);
        u64::from_le_bytes(bytes)
    };
    let short = |offset: usize| number(offset) as u32;
    let mut blank = header[..HEADER_BYTES].to_vec();
    blank[16..20].fill(0);
    let is_usual = header.starts_with(SIGNATURE)
        && short(12) as usize == HEADER_BYTES
        && short(16) == crc32(&blank)
        && (number(24), number(32), number(72)) == (1, disk_sectors - 1, 2)
        && (short(80) as usize, short(84) as usize) == (ENTRY_COUNT, ENTRY_BYTES)
        && short(88) == crc32(entries);
    if !is_usual {
        return Err(UNUSUAL);
    }

    // After all others, so that no number changes its meaning.
    let is_used = |entry: &[u8]| entry[..16] != [0; 16];
    let used: Vec<&[u8]> = entries.chunks(ENTRY_BYTES).collect();
    let first = used.iter().rposition(|entry| is_used(entry));
    let first = first.map_or(0, |last| last + 1);
    if first + partitions.len() > ENTRY_COUNT {
        return Err("the partition table of the disk is full");
    }
    let (first_usable, last_usable) = (number(40), number(48));
    for new in partitions {
        let is_free = used.iter().filter(|entry| is_used(entry)).all(|entry| {
            let bound = |offset: usize| {
                let mut bytes = [0; 8];
                bytes.copy_from_slice(&entry[offset..offset + 8]);
                u64::from_le_bytes(bytes)
            };
            new.end <= bound(32) || new.first > bound(40)
        });
        if !is_free || new.first < first_usable || new.end > last_usable.saturating_add(1) {
            return Err("the space on the disk is not free");
        }
    }
    let mut entries = entries.to_vec();
    let places = entries.chunks_mut(ENTRY_BYTES).skip(first);
    for (entry, partition) in places.zip(partitions) {
        fill_entry(entry, partition);
    }
    let tables = finish(disk_sectors, boot_sector, header, &entries);
    Ok((tables, first as u32 + 1))
}

/// Holds the BIOS boot code, and one entry that makes old tools see a full disk.
fn protective_boot_sector(
    disk_sectors: u64,
    boot_code: &[u8; BOOT_CODE_BYTES],
) -> [u8; SECTOR as usize] {
    let mut sector = [0u8; SECTOR as usize];
    sector[..BOOT_CODE_BYTES].copy_from_slice(boot_code);
    let covered = u32::try_from(disk_sectors - 1).unwrap_or(u32::MAX);
    sector[446..454].copy_from_slice(&[0, 0, 2, 0, 0xee, 0xff, 0xff, 0xff]);
    sector[454..458].copy_from_slice(&1u32.to_le_bytes());
    sector[458..462].copy_from_slice(&covered.to_le_bytes());
    sector[510..].copy_from_slice(&[0x55, 0xaa]);
    sector
}

pub fn random_guid(random: &[u8]) -> Guid {
    let mut id = [0; 16];
    id.copy_from_slice(random);
    // Version 4 (random), in the usual variant.
    id[7] = id[7] & 0x0f | 0x40;
    id[8] = id[8] & 0x3f | 0x80;
    id
}

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            crc >> 1 ^ 0xedb8_8320 * (crc & 1)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISK: u64 = 100_000;

    fn partition(first: u64, end: u64) -> Partition {
        Partition {
            kind: LINUX_DATA,
            id: [first as u8; 16],
            first,
            end,
            name: "Test",
        }
    }

    #[test]
    fn added_partitions_change_nothing_else() {
        let old = tables(
            DISK,
            [7; 16],
            &[partition(2048, 4096)],
            &[9; BOOT_CODE_BYTES],
        );
        let new = [partition(4096, 6144), partition(6144, 8192)];
        let (tables, number) = add(DISK, &old.primary, &new).unwrap();
        assert_eq!(number, 2);
        let entry = 1024 + ENTRY_BYTES;
        assert_eq!(tables.primary[..512], old.primary[..512]);
        // The identifier of the disk, and the first partition.
        assert_eq!(
            tables.primary[512 + 40..512 + 72],
            old.primary[512 + 40..512 + 72]
        );
        assert_eq!(tables.primary[1024..entry], old.primary[1024..entry]);
        // The result is a right table again, and both copies have the same entries.
        assert_eq!(add(DISK, &tables.primary, &[]).unwrap().1, 4);
        assert_eq!(
            tables.primary[1024..],
            tables.backup[..tables.backup.len() - 512]
        );
    }

    #[test]
    fn wrong_tables_and_places() {
        let old = tables(
            DISK,
            [7; 16],
            &[partition(2048, 4096)],
            &[0; BOOT_CODE_BYTES],
        )
        .primary;
        let is_wrong = |first, end| add(DISK, &old, &[partition(first, end)]).is_err();
        assert!(is_wrong(4095, 5000) && is_wrong(1000, 9000) && is_wrong(2050, 2060));
        assert!(is_wrong(33, 2048) && is_wrong(4096, DISK - 32));
        assert!(!is_wrong(34, 2048) && !is_wrong(4096, DISK - 33));
        // Another size of the disk, and a damaged table.
        assert!(add(DISK + 1, &old, &[]).is_err());
        for at in [512, 512 + 40, 1024 + 60] {
            let mut damaged = old.clone();
            damaged[at] ^= 1;
            assert!(add(DISK, &damaged, &[]).is_err());
        }
    }
}
