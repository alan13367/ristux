//! The first sector, which says how the rest of a volume is arranged.

use alloc::{string::String, vec::Vec};

use crate::{
    Error, Result, buffer,
    clusters::Kind,
    disk::{Disk, Page, Stage, Store},
    number,
};

const SECTOR: usize = 512;
/// The first sector of exFAT says this where FAT has numbers.
const EXFAT: &[u8] = b"EXFAT   ";
/// In the flags of exFAT, and in the second number of a table of FAT, where 0 means it.
const IN_USE: u8 = 2;

/// Where everything is on a volume. All places are in bytes.
#[derive(Clone, Debug, PartialEq)]
pub struct Start {
    pub kind: Kind,
    pub len: u64,
    /// The copies of the table that are kept in step. The first one counts.
    pub tables: Vec<u64>,
    pub table_len: u64,
    /// The first cluster, their number, and the size of one.
    pub clusters: u64,
    pub count: u32,
    pub cluster_bytes: u32,
    /// The first directory: a cluster, or 0 if it has a place before all of them.
    pub root: u32,
    pub root_place: u64,
    /// Where FAT32 counts the free clusters.
    pub counts: Option<u64>,
    pub serial: u32,
    pub sector: u32,
}

impl Start {
    pub fn read(disk: &impl Disk) -> Result<Self> {
        let mut bytes = buffer(SECTOR)?;
        if disk.len() < SECTOR as u64 {
            return Err(Error::Unknown);
        }
        disk.read(0, &mut bytes)?;
        if bytes[510..] != [0x55, 0xaa] {
            return Err(Error::Unknown);
        }
        let start = match &bytes[3..11] == EXFAT {
            true => Self::read_exfat(&bytes)?,
            false => Self::read_fat(&bytes)?,
        };
        // A stick can be smaller than the volume that was copied to it.
        match start.len <= disk.len() {
            true => Ok(start),
            false => Err(Error::Damaged),
        }
    }

    fn read_fat(bytes: &[u8]) -> Result<Self> {
        let field = |at: usize, len: usize| number(&bytes[at..at + len]);
        let (sector, per_cluster) = (field(11, 2), field(13, 1));
        let (before, copies) = (field(14, 2), field(16, 1));
        let either = |small: u64, large: u64| if small != 0 { small } else { large };
        let table = either(field(22, 2), field(36, 4));
        let sectors = either(field(19, 2), field(32, 4));
        let is_fat = matches!(sector, 512 | 1024 | 2048 | 4096)
            && per_cluster.is_power_of_two()
            && matches!(copies, 1 | 2)
            && before > 0
            && table > 0
            && matches!(field(21, 1), 0xf0 | 0xf8..);
        if !is_fat {
            return Err(Error::Unknown);
        }
        let root_bytes = field(17, 2) * 32;
        let root_place = before + copies * table;
        let clusters = root_place + root_bytes.div_ceil(sector);
        let count = sectors.saturating_sub(clusters) / per_cluster;
        // The number of clusters alone says which kind it is.
        let kind = match count {
            0 => return Err(Error::Damaged),
            1..4085 => Kind::Fat12,
            4085..65_525 => Kind::Fat16,
            65_525..0x0fff_fff5 => Kind::Fat32,
            _ => return Err(Error::Damaged),
        };
        let is_large = kind == Kind::Fat32;
        if is_large != (root_bytes == 0) || is_large && field(42, 2) != 0 {
            return Err(Error::Damaged);
        }
        let count = count as u32;
        let tables = (0..copies).map(|copy| (before + copy * table) * sector);
        let flags = field(40, 2);
        let tables = match is_large && flags & 0x80 != 0 {
            // Only one of them is in use.
            true => tables.skip((flags & 15) as usize).take(1).collect(),
            false => tables.collect::<Vec<u64>>(),
        };
        let root = if is_large { field(44, 4) as u32 } else { 0 };
        if tables.is_empty() || is_large && !(2..count + 2).contains(&root) {
            return Err(Error::Damaged);
        }
        let counts = field(48, 2);
        let start = Self {
            kind,
            len: sectors * sector,
            tables,
            table_len: table * sector,
            clusters: clusters * sector,
            count,
            cluster_bytes: (per_cluster * sector) as u32,
            root,
            root_place: root_place * sector,
            counts: (is_large && counts != 0 && counts < before).then_some(counts * sector),
            serial: if is_large { field(67, 4) } else { field(39, 4) } as u32,
            sector: sector as u32,
        };
        start.check()
    }

    fn read_exfat(bytes: &[u8]) -> Result<Self> {
        let field = |at: usize, len: usize| number(&bytes[at..at + len]);
        let (sector, per_cluster) = (field(108, 1), field(109, 1));
        if !(9..=12).contains(&sector) || sector + per_cluster > 25 || field(105, 1) != 1 {
            return Err(Error::Unknown);
        }
        // Two tables are only for a kind of exFAT that nobody uses.
        if field(110, 1) != 1 {
            return Err(Error::Unknown);
        }
        let count = field(92, 4);
        let root = field(96, 4);
        let sectors = field(72, 8);
        if count == 0 || count > 0xffff_fff5 || !(2..count + 2).contains(&root) {
            return Err(Error::Damaged);
        }
        let start = Self {
            kind: Kind::ExFat,
            len: sectors
                .checked_mul(1 << sector)
                .ok_or(Error::Damaged)?,
            tables: [field(80, 4) << sector].into(),
            table_len: field(84, 4) << sector,
            clusters: field(88, 4) << sector,
            count: count as u32,
            cluster_bytes: 1 << (sector + per_cluster),
            root: root as u32,
            root_place: 0,
            counts: None,
            serial: field(100, 4) as u32,
            sector: 1 << sector,
        };
        start.check()
    }

    /// Everything has to be where there is room for it.
    fn check(self) -> Result<Self> {
        let needed = self.kind.table_len(self.count + 2);
        let end = u128::from(self.clusters)
            + u128::from(self.count) * u128::from(self.cluster_bytes);
        let has_room = |table: &u64| {
            *table >= SECTOR as u64 && table.saturating_add(self.table_len) <= self.clusters
        };
        let is_sound = needed <= self.table_len
            && end <= u128::from(self.len)
            && self.tables.iter().all(has_room);
        match is_sound {
            true => Ok(self),
            false => Err(Error::Damaged),
        }
    }

    /// Where the note is that the volume is in use, and how it looks then.
    fn mark_place(&self) -> Option<(u64, u8, bool)> {
        match self.kind {
            // The note would not have room.
            Kind::Fat12 => None,
            Kind::Fat16 => Some((self.tables[0] + 3, 0x80, false)),
            Kind::Fat32 => Some((self.tables[0] + 7, 0x08, false)),
            Kind::ExFat => Some((106, IN_USE, true)),
        }
    }

    pub fn is_marked<D: Disk, P: Page>(&self, store: &Store<D, P>) -> Result<bool> {
        let Some((place, bit, when_set)) = self.mark_place() else {
            return Ok(false);
        };
        let mut byte = [0];
        store.read(place, &mut byte)?;
        Ok((byte[0] & bit != 0) == when_set)
    }

    /// Notes whether somebody is using the volume.
    pub fn mark<D: Disk, P: Page>(&self, store: &mut Store<D, P>, is_used: bool) -> Result<()> {
        let Some((place, bit, when_set)) = self.mark_place() else {
            return Ok(());
        };
        let mut byte = [0];
        store.read(place, &mut byte)?;
        byte[0] = match is_used == when_set {
            true => byte[0] | bit,
            false => byte[0] & !bit,
        };
        store.write(Stage::Mark, place, &byte, false)?;
        // The copies of the table have the note, too.
        for table in self.tables.iter().skip(1) {
            store.write(Stage::Mark, place - self.tables[0] + table, &byte, false)?;
        }
        Ok(())
    }

    /// Notes how many clusters are free, for systems that do not count them.
    pub fn put_counts<D: Disk, P: Page>(
        &self,
        store: &mut Store<D, P>,
        free: u32,
        next: u32,
    ) -> Result<()> {
        let Some(place) = self.counts else {
            return Ok(());
        };
        let mut old = [0; SECTOR];
        store.read(place, &mut old)?;
        if number(&old[..4]) != 0x4161_5252 || number(&old[484..488]) != 0x6141_7272 {
            return Ok(());
        }
        let mut counts = [0; 8];
        counts[..4].copy_from_slice(&free.to_le_bytes());
        counts[4..].copy_from_slice(&next.to_le_bytes());
        match old[488..496] == counts {
            true => Ok(()),
            false => store.write(Stage::Names, place + 488, &counts, false),
        }
    }
}

/// Says what is on a disk without reading more than it must: `vfat` or `exfat`, and its number as
/// people see it.
pub fn probe(disk: &impl Disk) -> Option<(&'static str, String)> {
    let start = Start::read(disk).ok()?;
    let name = match start.kind {
        Kind::ExFat => "exfat",
        _ => "vfat",
    };
    let (high, low) = (start.serial >> 16, start.serial & 0xffff);
    Some((name, alloc::format!("{high:04X}-{low:04X}")))
}
