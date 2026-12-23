//! GUID partition tables, as defined by the UEFI specification.

use alloc::{vec, vec::Vec};

use super::SECTOR;

pub const BOOT_CODE_BYTES: usize = 440;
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
        entry[..16].copy_from_slice(&partition.kind);
        entry[16..32].copy_from_slice(&partition.id);
        entry[32..40].copy_from_slice(&partition.first.to_le_bytes());
        entry[40..48].copy_from_slice(&(partition.end - 1).to_le_bytes());
        for (unit, letter) in entry[56..].chunks_mut(2).zip(partition.name.encode_utf16()) {
            unit.copy_from_slice(&letter.to_le_bytes());
        }
    }
    let header = |own_sector: u64, other_sector: u64, entries_sector: u64| {
        let mut header = [0u8; SECTOR as usize];
        header[..8].copy_from_slice(b"EFI PART");
        header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[24..32].copy_from_slice(&own_sector.to_le_bytes());
        header[32..40].copy_from_slice(&other_sector.to_le_bytes());
        header[40..48].copy_from_slice(&PRIMARY_SECTORS.to_le_bytes());
        header[48..56].copy_from_slice(&(disk_sectors - BACKUP_SECTORS - 1).to_le_bytes());
        header[56..72].copy_from_slice(&disk_id);
        header[72..80].copy_from_slice(&entries_sector.to_le_bytes());
        header[80..84].copy_from_slice(&(ENTRY_COUNT as u32).to_le_bytes());
        header[84..88].copy_from_slice(&(ENTRY_BYTES as u32).to_le_bytes());
        header[88..92].copy_from_slice(&crc32(&entries).to_le_bytes());
        // Computed while its own field is still zero.
        let checksum = crc32(&header[..92]);
        header[16..20].copy_from_slice(&checksum.to_le_bytes());
        header
    };
    let last = disk_sectors - 1;

    let mut primary = protective_boot_sector(disk_sectors, boot_code).to_vec();
    primary.extend_from_slice(&header(1, last, 2));
    primary.extend_from_slice(&entries);
    let mut backup = entries.clone();
    backup.extend_from_slice(&header(last, 1, disk_sectors - BACKUP_SECTORS));
    Tables { primary, backup }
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
