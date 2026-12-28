//! The table of partitions of a new system.

use alloc::vec::Vec;

use super::table::{self, Entry, Kind, SECTOR, Table};
pub use super::table::{
    BACKUP_SECTORS, BIOS_BOOT, EFI_SYSTEM, Guid, LINUX, LINUX_ENCRYPTED, PRIMARY_SECTORS, Tables, random_guid,
};

pub const BOOT_CODE_BYTES: usize = 440;

pub struct Partition {
    pub kind: Guid,
    pub id: Guid,
    pub first: u64,
    /// The sector after the last one.
    pub end: u64,
    pub name: &'static str,
}

impl Partition {
    fn entry(&self, number: usize) -> Entry {
        Entry {
            number: number as u32,
            start: self.first,
            sectors: self.end - self.first,
            kind: self.kind,
            id: self.id,
            name: table::name_units(self.name).unwrap_or([0; table::NAME_UNITS]),
            ..Entry::default()
        }
    }
}

/// A new table for a whole disk.
pub fn tables(
    disk_sectors: u64,
    disk_id: Guid,
    partitions: &[Partition],
    boot_code: &[u8; BOOT_CODE_BYTES],
) -> Tables {
    let mut boot = [0; SECTOR];
    boot[..BOOT_CODE_BYTES].copy_from_slice(boot_code);
    let entries = partitions.iter().zip(1..).map(|(partition, number)| partition.entry(number));
    let table = Table {
        kind: Kind::Gpt,
        id: disk_id,
        boot,
        usable: table::usable(disk_sectors),
        entries: entries.collect(),
        is_usual: true,
        copy: None,
    };
    table.gpt_bytes(disk_sectors)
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
    let table = table::read(None, |sector, buffer| {
        let start = usize::try_from(sector).ok().and_then(|sector| sector.checked_mul(SECTOR));
        let bytes = start.and_then(|start| old.get(start..start.checked_add(buffer.len())?));
        bytes.map(|bytes| buffer.copy_from_slice(bytes)).is_some()
    });
    let is_ours = |table: &Table| {
        table.kind == Kind::Gpt
            && table.is_usual
            && table.copy == disk_sectors.checked_sub(1)
            && table.usable.start >= PRIMARY_SECTORS
    };
    let mut table = table.filter(is_ours).ok_or(UNUSUAL)?;

    // After all others, so that no number changes its meaning.
    let first = table.entries.last().map_or(1, |last| last.number as usize + 1);
    if first - 1 + partitions.len() > table::ENTRY_COUNT {
        return Err("the partition table of the disk is full");
    }
    let is_free = |new: &Partition| {
        let mut others = table.entries.iter();
        table.usable.start <= new.first
            && new.end <= table.usable.end
            && others.all(|other| new.end <= other.start || other.end() <= new.first)
    };
    if !partitions.iter().all(is_free) {
        return Err("the space on the disk is not free");
    }
    let new = partitions.iter().zip(first..).map(|(partition, number)| partition.entry(number));
    let new: Vec<Entry> = new.collect();
    table.entries.extend(new);
    let mut tables = table.gpt_bytes(disk_sectors);
    // The boot sector is not ours.
    tables.primary[..SECTOR].copy_from_slice(&old[..SECTOR]);
    Ok((tables, first as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISK: u64 = 100_000;
    /// The first entry, and how long each is.
    const ENTRIES: usize = 1024;
    const ENTRY_BYTES: usize = 128;

    fn partition(first: u64, end: u64) -> Partition {
        Partition {
            kind: LINUX,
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
        let entry = ENTRIES + ENTRY_BYTES;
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
