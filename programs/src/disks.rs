//! The disks of the computer, their partitions, and what is on them.

use std::{fs, fs::File, io, ops::Range, os::unix::fs::FileExt};

const SECTOR: u64 = 512;

/// A disk or a partition, with what the kernel knows about it.
#[derive(Clone, Debug, Default)]
pub struct Device {
    pub name: String,
    pub number: (u32, u32),
    pub sectors: u64,
    /// The name of the disk that a partition is on.
    pub parent: Option<String>,
    /// The name of the encrypted device whose contents this one shows.
    pub below: Option<String>,
    /// How the disk is connected, such as `sata`.
    pub bus: String,
    pub model: String,
    pub is_read_only: bool,
}

impl Device {
    pub fn path(&self) -> String {
        format!("/dev/{}", self.name)
    }

    /// The device that this one is a part or a view of.
    pub fn above(&self) -> Option<&String> {
        self.parent.as_ref().or(self.below.as_ref())
    }

    /// The number at the end of the name of a partition.
    pub fn partition(&self) -> Option<u32> {
        let rest = self.name.strip_prefix(self.parent.as_deref()?)?;
        rest.trim_start_matches('p').parse().ok()
    }
}

/// Every disk, followed by its partitions.
pub fn all() -> io::Result<Vec<Device>> {
    let mut disks: Vec<Device> = fs::read_to_string("/proc/devices.txt")?
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            let ["disk", name, number, sectors, bus, state, model] = fields[..] else {
                return None;
            };
            let (major, minor) = number.split_once(':')?;
            Some(Device {
                name: name.to_owned(),
                number: (major.parse().ok()?, minor.parse().ok()?),
                sectors: sectors.parse().ok()?,
                parent: None,
                below: None,
                bus: bus.to_owned(),
                model: model.to_owned(),
                is_read_only: state == "ro",
            })
        })
        .collect();
    // The kernel lists them in the same order, each disk before its partitions.
    let mut found: Vec<Device> = Vec::new();
    for line in fs::read_to_string("/proc/partitions")?.lines().skip(2) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [major, minor, blocks, name] = fields[..] else {
            continue;
        };
        if let Some(at) = disks.iter().position(|disk| disk.name == name) {
            found.push(disks.remove(at));
        } else if let Some(disk) = found.iter().rfind(|device| device.parent.is_none()) {
            found.push(Device {
                name: name.to_owned(),
                number: (major.parse().unwrap_or(0), minor.parse().unwrap_or(0)),
                sectors: blocks.parse::<u64>().unwrap_or(0) * 2,
                parent: Some(disk.name.clone()),
                model: String::new(),
                ..disk.clone()
            });
        }
    }
    let views = fs::read_to_string("/proc/mapped").unwrap_or_default();
    for line in views.lines() {
        let mut words = line.split(' ');
        let (Some(name), Some(below)) = (words.next(), words.nth(1)) else {
            continue;
        };
        if let Some(device) = found.iter_mut().find(|device| device.name == name) {
            device.below = Some(below.to_owned());
        }
    }
    Ok(found)
}

/// What a disk or partition holds, by the names that `blkid` uses.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Content {
    /// The kind of the file system, such as `ext4` or `ntfs`.
    pub kind: String,
    pub version: String,
    pub uuid: String,
    pub label: String,
    pub block_size: Option<u32>,
}

/// An entry of a partition table.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entry {
    pub number: u32,
    pub start: u64,
    pub sectors: u64,
    /// The identifier of the kind, or its number in an old table, such as `0x83`.
    pub kind: String,
    pub uuid: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Table {
    /// `gpt` or `dos`.
    pub kind: &'static str,
    pub uuid: String,
    pub entries: Vec<Entry>,
}

struct Bytes(Vec<u8>);

impl Bytes {
    fn read(file: &File, offset: u64, len: usize) -> Option<Self> {
        let mut data = vec![0; len];
        file.read_exact_at(&mut data, offset).ok()?;
        Some(Self(data))
    }

    fn has(&self, at: usize, text: &[u8]) -> bool {
        self.0.get(at..at + text.len()) == Some(text)
    }

    fn little(&self, at: usize, len: usize) -> u64 {
        let bytes = &self.0[at..at + len];
        bytes
            .iter()
            .rev()
            .fold(0, |value, byte| value << 8 | u64::from(*byte))
    }

    fn big(&self, at: usize, len: usize) -> u64 {
        let bytes = &self.0[at..at + len];
        bytes
            .iter()
            .fold(0, |value, byte| value << 8 | u64::from(*byte))
    }

    /// Text that ends with a zero or with spaces.
    fn text(&self, at: usize, len: usize) -> String {
        let bytes = &self.0[at..at + len];
        let bytes = bytes.split(|byte| *byte == 0).next().unwrap_or_default();
        String::from_utf8_lossy(bytes).trim_end().to_owned()
    }

    fn wide_text(&self, at: usize, len: usize) -> String {
        let units: Vec<u16> = (at..at + len)
            .step_by(2)
            .map(|at| self.little(at, 2) as u16)
            .take_while(|unit| *unit != 0)
            .collect();
        String::from_utf16_lossy(&units)
    }

    fn uuid(&self, at: usize) -> String {
        dashed(&self.0[at..at + 16])
    }

    /// The first three parts of these have the lowest byte first.
    fn guid(&self, at: usize) -> String {
        let mut bytes = self.0[at..at + 16].to_vec();
        bytes[..4].reverse();
        bytes[4..6].reverse();
        bytes[6..8].reverse();
        dashed(&bytes)
    }
}

fn dashed(bytes: &[u8]) -> String {
    let mut text = String::new();
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// Finds out what kind of file system something holds.
pub fn content(file: &File) -> Option<Content> {
    [ext, xfs, btrfs, luks, ntfs, exfat, fat, swap, iso]
        .into_iter()
        .find_map(|check| check(file))
}

fn ext(file: &File) -> Option<Content> {
    const JOURNAL: u64 = 0x4;
    // What `ext3` knows: sparse superblocks, large files, and hashed directories, and types in
    // directories, recovery, and groups of descriptors.
    const RO_COMPAT_3: u64 = 0x7;
    const INCOMPAT_3: u64 = 0x16;
    let block = Bytes::read(file, 1024, 1024)?;
    if !block.has(56, &[0x53, 0xef]) {
        return None;
    }
    let revision = block.little(76, 4);
    let [compat, incompat, ro_compat] = [92, 96, 100].map(|at| block.little(at, 4));
    let kind = if ro_compat & !RO_COMPAT_3 != 0 || incompat & !INCOMPAT_3 != 0 {
        "ext4"
    } else if compat & JOURNAL != 0 {
        "ext3"
    } else {
        "ext2"
    };
    Some(Content {
        kind: kind.to_owned(),
        version: format!("{revision}.{}", block.little(62, 2)),
        uuid: block.uuid(104),
        label: block.text(120, 16),
        block_size: 1024u32.checked_shl(block.little(24, 4) as u32),
    })
}

fn xfs(file: &File) -> Option<Content> {
    let block = Bytes::read(file, 0, 512)?;
    block.has(0, b"XFSB").then(|| Content {
        kind: "xfs".to_owned(),
        uuid: block.uuid(32),
        label: block.text(108, 12),
        block_size: Some(block.big(102, 2) as u32),
        ..Content::default()
    })
}

fn btrfs(file: &File) -> Option<Content> {
    let block = Bytes::read(file, 0x1_0000, 1024)?;
    block.has(64, b"_BHRfS_M").then(|| Content {
        kind: "btrfs".to_owned(),
        uuid: block.uuid(32),
        label: block.text(299, 256),
        block_size: Some(block.little(144, 4) as u32),
        ..Content::default()
    })
}

fn luks(file: &File) -> Option<Content> {
    let block = Bytes::read(file, 0, 512)?;
    block.has(0, b"LUKS\xba\xbe").then(|| Content {
        kind: "crypto_LUKS".to_owned(),
        version: block.big(6, 2).to_string(),
        uuid: block.text(168, 40),
        ..Content::default()
    })
}

/// The label, which is in one of the files that describe the volume.
fn ntfs_label(file: &File) -> Option<String> {
    let volume = crate::foreign::open(file.try_clone().ok()?, crate::foreign::Format::Ntfs);
    volume.ok()?.label().ok()
}

fn ntfs(file: &File) -> Option<Content> {
    let block = Bytes::read(file, 0, 512)?;
    block.has(3, b"NTFS    ").then(|| Content {
        kind: "ntfs".to_owned(),
        uuid: format!("{:016X}", block.little(72, 8)),
        label: ntfs_label(file).unwrap_or_default(),
        block_size: Some(block.little(11, 2) as u32),
        ..Content::default()
    })
}

/// The number that FAT and its relatives use for a volume.
fn serial(number: u64) -> String {
    format!("{:04X}-{:04X}", number >> 16, number & 0xffff)
}

/// The label, which is in the first directory.
fn label(file: &File) -> Option<String> {
    let volume = crate::fat::open(file.try_clone().ok()?)?;
    volume.label().ok()?
}

fn exfat(file: &File) -> Option<Content> {
    let block = Bytes::read(file, 0, 512)?;
    block.has(3, b"EXFAT   ").then(|| Content {
        kind: "exfat".to_owned(),
        version: format!("{}.{}", block.0[105], block.0[104]),
        uuid: serial(block.little(100, 4)),
        label: label(file).unwrap_or_default(),
        block_size: 1u32.checked_shl(block.0[108].into()),
    })
}

fn fat(file: &File) -> Option<Content> {
    let block = Bytes::read(file, 0, 512)?;
    let sector = block.little(11, 2);
    let cluster = u64::from(block.0[13]);
    let (reserved, tables) = (block.little(14, 2), u64::from(block.0[16]));
    let is_sane = block.has(510, &[0x55, 0xaa])
        && matches!(sector, 512 | 1024 | 2048 | 4096)
        && cluster.is_power_of_two()
        && reserved != 0
        && matches!(tables, 1 | 2)
        && matches!(block.0[21], 0xf0 | 0xf8..);
    if !is_sane {
        return None;
    }
    let either = |small: usize, large: usize| match block.little(small, 2) {
        0 => block.little(large, 4),
        value => value,
    };
    let entries = block.little(17, 2);
    let table = either(22, 36);
    let root = reserved + tables * table;
    let data = root + (entries * 32).div_ceil(sector);
    let clusters = either(19, 32).checked_sub(data)? / cluster;
    let is_large = block.little(22, 2) == 0;
    let version = match clusters {
        _ if is_large => "FAT32",
        ..4085 => "FAT12",
        _ => "FAT16",
    };
    // The label is an entry of the first directory.
    let (at, len) = match is_large {
        true => {
            let first = block.little(44, 4).saturating_sub(2).min(clusters);
            (data + first * cluster, cluster * sector)
        }
        false => (root, entries * 32),
    };
    let label = Bytes::read(file, at * sector, len as usize).and_then(|directory| {
        (0..len as usize)
            .step_by(32)
            .take_while(|at| directory.0[*at] != 0)
            .find(|at| directory.0[*at] != 0xe5 && directory.0[at + 11] & 0x3f == 0x08)
            .map(|at| directory.text(at, 11))
    });
    Some(Content {
        kind: "vfat".to_owned(),
        version: version.to_owned(),
        uuid: serial(block.little(if is_large { 67 } else { 39 }, 4)),
        label: label.unwrap_or_default(),
        block_size: Some(sector as u32),
    })
}

fn swap(file: &File) -> Option<Content> {
    let block = Bytes::read(file, 0, 4096)?;
    block.has(4086, b"SWAPSPACE2").then(|| Content {
        kind: "swap".to_owned(),
        version: block.little(1024, 4).to_string(),
        uuid: block.uuid(1036),
        label: block.text(1052, 16),
        ..Content::default()
    })
}

fn iso(file: &File) -> Option<Content> {
    let block = Bytes::read(file, 0x8000, 2048)?;
    // The time when it was made, without the hundredths being cut off.
    let time = block.text(813, 16);
    let part = |from: usize, to: usize| time.get(from..to).unwrap_or("00").to_owned();
    block.has(1, b"CD001").then(|| Content {
        kind: "iso9660".to_owned(),
        version: "Joliet Extension".to_owned(),
        uuid: [
            (0, 4),
            (4, 6),
            (6, 8),
            (8, 10),
            (10, 12),
            (12, 14),
            (14, 16),
        ]
        .map(|(from, to)| part(from, to))
        .join("-"),
        label: block.text(40, 32),
        block_size: Some(2048),
    })
}

/// Reads the partition table of a disk.
pub fn table(file: &File) -> Option<Table> {
    const PROTECTIVE: u8 = 0xee;
    const MOST_ENTRIES: u64 = 1024;
    let boot = Bytes::read(file, 0, 512)?;
    // A FAT volume without partitions ends with the same mark.
    if !boot.has(510, &[0x55, 0xaa]) || fat(file).is_some() {
        return None;
    }
    let old = (0..4).map(|index| 446 + index * 16);
    if !old.clone().any(|at| boot.0[at + 4] == PROTECTIVE) {
        let id = boot.little(440, 4);
        let entries: Vec<Entry> = old
            .zip(1..)
            .filter(|(at, _)| boot.0[at + 4] != 0)
            .map(|(at, number)| Entry {
                number,
                start: boot.little(at + 8, 4),
                sectors: boot.little(at + 12, 4),
                kind: format!("{:#x}", boot.0[at + 4]),
                uuid: format!("{id:08x}-{number:02x}"),
                label: String::new(),
            })
            .collect();
        return (!entries.is_empty()).then(|| Table {
            kind: "dos",
            uuid: format!("{id:08x}"),
            entries,
        });
    }
    let header = Bytes::read(file, SECTOR, 512).filter(|header| header.has(0, b"EFI PART"))?;
    let (count, size) = (header.little(80, 4), header.little(84, 4) as usize);
    if count > MOST_ENTRIES || !(128..=4096).contains(&size) {
        return None;
    }
    let start = header.little(72, 8).checked_mul(SECTOR)?;
    let table = Bytes::read(file, start, count as usize * size)?;
    let entries = (0..count as usize)
        .map(|index| (index * size, index as u32 + 1))
        .filter(|(at, _)| table.0[*at..at + 16] != [0; 16])
        .map(|(at, number)| {
            let (start, last) = (table.little(at + 32, 8), table.little(at + 40, 8));
            Entry {
                number,
                start,
                sectors: (last + 1).saturating_sub(start),
                kind: table.guid(at),
                uuid: table.guid(at + 16),
                label: table.wide_text(at + 56, 72),
            }
        })
        .collect();
    Some(Table {
        kind: "gpt",
        uuid: header.guid(56),
        entries,
    })
}

/// The largest part of a disk that no partition has, in sectors. It begins and ends where
/// partitions should.
pub fn free_space(table: &Table, sectors: u64) -> Range<u64> {
    const ALIGNMENT: u64 = 2048;
    /// Of a GPT, at the end of the disk.
    const BACKUP: u64 = 33;
    let end = sectors.saturating_sub(BACKUP);
    let mut used: Vec<_> = table
        .entries
        .iter()
        .map(|entry| (entry.start, entry.start.saturating_add(entry.sectors)))
        .collect();
    used.push((end, u64::MAX));
    used.sort_unstable();
    let (mut free_from, mut largest) = (ALIGNMENT, 0..0);
    for (first, last) in used {
        let gap = free_from.next_multiple_of(ALIGNMENT)..first.min(end) / ALIGNMENT * ALIGNMENT;
        if gap.end.saturating_sub(gap.start) > largest.end - largest.start {
            largest = gap;
        }
        free_from = free_from.max(last.min(end));
    }
    largest
}

/// What a kind of partition is for.
pub fn kind_name(kind: &str) -> &'static str {
    match kind {
        "c12a7328-f81f-11d2-ba4b-00a0c93ec93b" => "EFI System",
        "21686148-6449-6e6f-744e-656564454649" => "BIOS boot",
        "0fc63daf-8483-4772-8e79-3d69d8477de4" => "Linux filesystem",
        "4f68bce3-e8cd-4db1-96e7-fbcaf984b709" => "Linux root (x86-64)",
        "933ac7e1-2eb4-4f13-b844-0e14e2aef915" => "Linux home",
        "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f" => "Linux swap",
        "e6d6d379-f507-44c2-a23c-238f2a3df928" => "Linux LVM",
        "bc13c2ff-59e6-4262-a352-b275fd6f7172" => "Linux extended boot",
        "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7" => "Microsoft basic data",
        "e3c9e316-0b5c-4db8-817d-f92df00215ae" => "Microsoft reserved",
        "de94bba4-06d1-4d40-a16a-bfd50179d6ac" => "Windows recovery environment",
        "48465300-0000-11aa-aa11-00306543ecac" => "Apple HFS/HFS+",
        "7c3457ef-0000-11aa-aa11-00306543ecac" => "Apple APFS",
        "0x5" | "0xf" => "Extended",
        "0x7" => "HPFS/NTFS/exFAT",
        "0xb" => "W95 FAT32",
        "0xc" => "W95 FAT32 (LBA)",
        "0x82" => "Linux swap / Solaris",
        "0x83" => "Linux",
        "0x8e" => "Linux LVM",
        "0xef" => "EFI (FAT-12/16/32)",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_spaces() {
        let table = |parts: &[(u64, u64)]| Table {
            kind: "gpt",
            uuid: String::new(),
            entries: parts
                .iter()
                .map(|(start, sectors)| Entry {
                    number: 1,
                    start: *start,
                    sectors: *sectors,
                    kind: String::new(),
                    uuid: String::new(),
                    label: String::new(),
                })
                .collect(),
        };
        let free = |parts: &[(u64, u64)]| free_space(&table(parts), 100_000);
        assert_eq!(free(&[]), 2048..98_304);
        assert_eq!(free(&[(2048, 10_001)]), 12_288..98_304);
        assert_eq!(free(&[(80_000, 19_000), (2048, 2048)]), 4096..79_872);
        // Entries that make no sense hide space, but never offer what is in use.
        assert_eq!(free(&[(34, u64::MAX)]), 0..0);
        assert_eq!(free(&[(2048, 60_000), (4096, 10)]), 63_488..98_304);
        assert_eq!(free_space(&table(&[]), 10), 0..0);
    }

    fn image(name: &str, parts: &[(usize, &[u8])], len: usize) -> File {
        let mut data = vec![0u8; len];
        for (at, bytes) in parts {
            data[*at..at + bytes.len()].copy_from_slice(bytes);
        }
        let path = std::env::temp_dir().join(format!("disks-{}-{name}", std::process::id()));
        fs::write(&path, data).unwrap();
        let file = File::open(&path).unwrap();
        fs::remove_file(path).unwrap();
        file
    }

    #[test]
    fn nothing() {
        for len in [0, 100, 512, 2048, 100_000] {
            let file = image("nothing", &[], len);
            assert_eq!((content(&file), table(&file)), (None, None));
        }
    }

    #[test]
    fn systems() {
        let file = image(
            "ext",
            &[
                (1024 + 56, &[0x53, 0xef]),
                (1024 + 24, &[2]),
                (1024 + 76, &[1]),
                (1024 + 104, &[0xab; 16]),
                (1024 + 120, b"system"),
            ],
            8192,
        );
        let found = content(&file).unwrap();
        assert_eq!(
            (found.kind.as_str(), found.version.as_str()),
            ("ext2", "1.0")
        );
        assert_eq!(found.uuid, "abababab-abab-abab-abab-abababababab");
        assert_eq!(
            (found.label.as_str(), found.block_size),
            ("system", Some(4096))
        );

        let file = image("ntfs", &[(3, b"NTFS    "), (72, &[1, 2, 3])], 8192);
        assert_eq!(content(&file).unwrap().uuid, "0000000000030201");
    }

    #[test]
    fn old_table() {
        let entry = [0, 0, 0, 0, 7, 0, 0, 0, 0, 8, 0, 0, 100, 0, 0, 0];
        let file = image(
            "dos",
            &[(440, &[1, 0, 0, 0xc0]), (462, &entry), (510, &[0x55, 0xaa])],
            512,
        );
        let found = table(&file).unwrap();
        assert_eq!((found.kind, found.uuid.as_str()), ("dos", "c0000001"));
        assert_eq!(found.entries.len(), 1);
        let entry = &found.entries[0];
        assert_eq!((entry.number, entry.start, entry.sectors), (2, 2048, 100));
        assert_eq!(entry.uuid, "c0000001-02");
        assert_eq!(kind_name(&entry.kind), "HPFS/NTFS/exFAT");
    }
}
