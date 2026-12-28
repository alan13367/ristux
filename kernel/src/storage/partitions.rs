//! The partitions of disks. `ristux-partitions` reads the tables.

use alloc::{sync::Arc, vec::Vec};

pub use ristux_partitions::{Guid, guid_text, parse_guid};

use super::block::{self, Disk};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Partition {
    pub number: u32,
    pub start: u64,
    pub sectors: u64,
    /// The partition's own identifier. Those of an old table have none.
    pub guid: Option<Guid>,
}

/// Reads the table of a disk.
pub fn read(disk: &Disk) -> Vec<Partition> {
    let table = ristux_partitions::read(Some(disk.sectors), |sector, buffer| {
        disk.read_sectors(sector, buffer).is_ok()
    });
    let Some(table) = table else {
        return Vec::new();
    };
    let has_ids = table.kind == ristux_partitions::Kind::Gpt;
    let inside = table.entries.iter().filter(|entry| entry.is_inside(disk.sectors));
    let partitions = inside.map(|entry| Partition {
        number: entry.number,
        start: entry.start,
        sectors: entry.sectors,
        guid: has_ids.then_some(entry.id),
    });
    partitions.collect()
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
