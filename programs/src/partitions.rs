//! Changing the table of partitions of a disk. `disks::table` only shows it.

use std::{
    fs::File,
    io::{self, Read},
    ops::Range,
    os::unix::fs::FileExt,
};

pub use ristux_partitions::Kind;
use ristux_partitions::{
    self as table, BACKUP_SECTORS, ENTRY_COUNT, Entry, Guid, OLD_COUNT, PRIMARY_SECTORS, Table, guid_text,
    name_units, parse_guid, random_guid,
};

const SECTOR: u64 = 512;
/// Where partitions begin and end, which suits all disks.
pub const ALIGNMENT: u64 = 2048;

pub const EFI_SYSTEM: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
pub const BIOS_BOOT: &str = "21686148-6449-6e6f-744e-656564454649";
pub const LINUX: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";
pub const LINUX_SWAP: &str = "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f";
pub const LINUX_LVM: &str = "e6d6d379-f507-44c2-a23c-238f2a3df928";
pub const BASIC_DATA: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";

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

fn mistake(text: impl Into<String>) -> io::Error {
    io::Error::other(text.into())
}

impl Layout {
    /// An empty table. What the first sector has to start old computers stays.
    pub fn new(kind: Kind, sectors: u64, disk: &File) -> io::Result<Self> {
        let least = match kind {
            Kind::Gpt => 2 * PRIMARY_SECTORS + ALIGNMENT,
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
            Kind::Gpt => random_guid(random()?),
            Kind::Dos => {
                let mut id = [0; 16];
                id[..4].copy_from_slice(&random::<4>()?);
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
        let read = |sector: u64, buffer: &mut [u8]| {
            let place = sector.checked_mul(SECTOR);
            place.is_some_and(|place| disk.read_exact_at(buffer, place).is_ok())
        };
        // Errors of the disk are something else than a disk without a table.
        let mut boot = [0; SECTOR as usize];
        disk.read_exact_at(&mut boot, 0)?;
        let has_gpt = boot[510..] == [0x55, 0xaa] && (0..4).any(|index| boot[450 + index * 16] == 0xee);
        let table = table::read(Some(sectors), read).filter(|table| table.is_usual);
        let table = table.ok_or_else(|| {
            mistake(match has_gpt {
                true => "the partition table is damaged or unusual",
                false => "unrecognised disk label",
            })
        })?;
        if table.kind == Kind::Dos && table.entries.is_empty() && table.id == [0; 16] {
            return Err(mistake("unrecognised disk label"));
        }
        let partitions = table.entries.iter().map(|entry| Partition {
            number: entry.number,
            start: entry.start,
            sectors: entry.sectors,
            kind: match table.kind {
                Kind::Gpt => guid_text(&entry.kind),
                Kind::Dos => format!("{:#x}", entry.old_kind),
            },
            name: entry.name(),
            is_active: entry.is_active,
            uuid: entry.id,
            attributes: entry.attributes,
        });
        Ok(Self {
            kind: table.kind,
            sectors,
            partitions: partitions.collect(),
            id: table.id,
            boot: table.boot,
        })
    }

    /// The sectors that partitions can have.
    pub fn usable(&self) -> Range<u64> {
        match self.kind {
            Kind::Gpt => table::usable(self.sectors),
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
            Kind::Gpt => (ENTRY_COUNT, parse_guid(kind).is_some()),
            Kind::Dos => (OLD_COUNT, old_kind(kind).is_some()),
        };
        if !is_kind || name_units(name).is_none() {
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
            uuid: random_guid(random()?),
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
        if name_units(name).is_none() {
            return Err(mistake("a name has at most 36 letters"));
        }
        self.get(number)?.name = name.to_owned();
        Ok(())
    }

    fn table(&self) -> io::Result<Table> {
        let entries = self.partitions.iter().map(|it| {
            let kind = match self.kind {
                Kind::Gpt => parse_guid(&it.kind),
                Kind::Dos => Some([0; 16]),
            };
            Ok(Entry {
                number: it.number,
                start: it.start,
                sectors: it.sectors,
                kind: kind.ok_or_else(|| mistake("unknown kind of partition"))?,
                old_kind: old_kind(&it.kind).unwrap_or(0x83),
                id: it.uuid,
                attributes: it.attributes,
                name: name_units(&it.name).ok_or_else(|| mistake("a name has at most 36 letters"))?,
                is_active: it.is_active,
            })
        });
        Ok(Table {
            kind: self.kind,
            id: self.id,
            boot: self.boot,
            usable: self.usable(),
            entries: entries.collect::<io::Result<_>>()?,
            is_usual: true,
            copy: None,
        })
    }

    /// Writes all of the table. With a GPT, one of the two is always whole.
    pub fn write(&self, disk: &File) -> io::Result<()> {
        let table = self.table()?;
        if self.kind == Kind::Dos {
            let boot = table.old_bytes().ok_or_else(|| mistake("the disk is too large"))?;
            // The parts of a GPT must not be found again.
            for place in [1, self.sectors - 1] {
                let mut start = [0; 8];
                disk.read_exact_at(&mut start, place * SECTOR)?;
                if &start == b"EFI PART" {
                    disk.write_all_at(&[0; SECTOR as usize], place * SECTOR)?;
                }
            }
            disk.write_all_at(&boot, 0)?;
            return disk.sync_all();
        }
        let tables = table.gpt_bytes(self.sectors);
        disk.write_all_at(&tables.backup, (self.sectors - BACKUP_SECTORS) * SECTOR)?;
        disk.sync_all()?;
        // The first sector comes last, because it says that there is a GPT.
        let (boot, rest) = tables.primary.split_at(SECTOR as usize);
        disk.write_all_at(rest, SECTOR)?;
        disk.write_all_at(boot, 0)?;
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
