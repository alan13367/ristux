//! Makes empty volumes.

use alloc::vec::Vec;

use crate::{
    Error, Result, buffer,
    clusters::Kind,
    disk::Disk,
    names, times,
};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
/// How much is written at once.
const CHUNK: u64 = 256 * 1024;

#[derive(Clone, Debug)]
pub struct Wanted<'a> {
    /// The usual one for the size, if nothing.
    pub kind: Option<Kind>,
    pub cluster_bytes: Option<u32>,
    pub label: &'a str,
    pub serial: u32,
    /// In bytes. Most disks have 512.
    pub sector: u32,
    /// How many sectors are before the volume on the disk.
    pub hidden: u64,
    pub now: u64,
    pub ahead: i64,
}

fn put(bytes: &mut [u8], at: usize, len: usize, value: u64) {
    bytes[at..at + len].copy_from_slice(&value.to_le_bytes()[..len]);
}

fn clear(disk: &impl Disk, mut place: u64, end: u64) -> Result<()> {
    let nothing = buffer(CHUNK as usize)?;
    while place < end {
        let count = (end - place).min(CHUNK);
        disk.write(place, &nothing[..count as usize])?;
        place += count;
    }
    Ok(())
}

/// Makes a volume that fills the disk. All that was there is lost.
pub fn make(disk: &impl Disk, wanted: &Wanted) -> Result<()> {
    if !matches!(wanted.sector, 512 | 1024 | 2048 | 4096) {
        return Err(Error::Unknown);
    }
    if let Some(cluster) = wanted.cluster_bytes
        && !(cluster.is_power_of_two() && cluster >= wanted.sector)
    {
        return Err(Error::Unknown);
    }
    let len = disk.len() / u64::from(wanted.sector) * u64::from(wanted.sector);
    let kind = wanted.kind.unwrap_or(match len {
        // As Windows does it: what is larger than cards of the old kind has exFAT.
        ..4_194_304 => Kind::Fat12,
        ..536_870_912 => Kind::Fat16,
        ..34_359_738_369 => Kind::Fat32,
        _ => Kind::ExFat,
    });
    match kind {
        Kind::ExFat => make_exfat(disk, wanted, len),
        _ => make_fat(disk, wanted, len, kind),
    }?;
    disk.flush()
}

/// The usual size of a cluster.
fn cluster_bytes(kind: Kind, len: u64) -> u64 {
    match kind {
        Kind::Fat12 => (len / 4000).next_power_of_two().clamp(512, 32_768),
        Kind::Fat16 => (len / 65_000).next_power_of_two().clamp(2048, 32_768),
        Kind::Fat32 if len <= 260 * MIB => 512,
        Kind::Fat32 if len <= 8 * GIB => 4096,
        Kind::Fat32 if len <= 16 * GIB => 8192,
        Kind::Fat32 if len <= 32 * GIB => 16_384,
        Kind::Fat32 => 32_768,
        Kind::ExFat if len <= 256 * MIB => 4096,
        Kind::ExFat if len <= 32 * GIB => 32_768,
        Kind::ExFat => 131_072,
    }
}

fn make_fat(disk: &impl Disk, wanted: &Wanted, len: u64, kind: Kind) -> Result<()> {
    let sector = u64::from(wanted.sector);
    let sectors = len / sector;
    let largest = 128 * sector;
    let range = match kind {
        Kind::Fat12 => 1..4085,
        Kind::Fat16 => 4085..65_525,
        _ => 65_525..0x0fff_fff5,
    };
    let mut cluster = wanted
        .cluster_bytes
        .map_or(cluster_bytes(kind, len), u64::from)
        .max(sector);
    let is_large = kind == Kind::Fat32;
    let before = if is_large { 32 } else { 1 };
    let root = if is_large {
        0
    } else {
        (512 * 32u64).div_ceil(sector)
    };
    // The table needs room itself, so there can be fewer clusters than it knows.
    let layout = |cluster: u64| {
        let per_cluster = cluster / sector;
        let most = (sectors.saturating_sub(before + root) / per_cluster) as u32;
        let table = kind.table_len(most.saturating_add(2)).div_ceil(sector);
        // The clusters begin where a page of the disk does.
        let align = (cluster.max(4096) / sector).min(sectors / 64).max(1);
        let align = if align.is_power_of_two() { align } else { 1 };
        let clusters = (before + 2 * table + root).next_multiple_of(align);
        let count = sectors.saturating_sub(clusters) / per_cluster;
        (table, clusters, count)
    };
    while wanted.cluster_bytes.is_none() && layout(cluster).2 >= range.end && cluster < largest {
        cluster *= 2;
    }
    while wanted.cluster_bytes.is_none() && layout(cluster).2 < range.start && cluster > sector {
        cluster /= 2;
    }
    let (table, clusters, count) = layout(cluster);
    let is_possible = range.contains(&count)
        && sectors <= u64::from(u32::MAX)
        && cluster <= largest
        && cluster / sector <= 128
        && (is_large || table <= u64::from(u16::MAX));
    if !is_possible {
        return Err(Error::Unknown);
    }
    let before = clusters - root - 2 * table;
    let mut bytes = buffer(sector as usize)?;
    bytes[..11].copy_from_slice(b"\xeb\x58\x90RISTUX  ");
    put(&mut bytes, 11, 2, sector);
    put(&mut bytes, 13, 1, cluster / sector);
    put(&mut bytes, 14, 2, before);
    put(&mut bytes, 16, 1, 2);
    put(&mut bytes, 17, 2, root * sector / 32);
    let is_small = !is_large && sectors < 65_536;
    put(&mut bytes, 19, 2, if is_small { sectors } else { 0 });
    put(&mut bytes, 21, 1, 0xf8);
    put(&mut bytes, 24, 2, 63);
    put(&mut bytes, 26, 2, 255);
    let hidden = u32::try_from(wanted.hidden).unwrap_or(0);
    put(&mut bytes, 28, 4, hidden.into());
    put(&mut bytes, 32, 4, if is_small { 0 } else { sectors });
    let more = if is_large {
        put(&mut bytes, 36, 4, table);
        put(&mut bytes, 44, 4, 2);
        put(&mut bytes, 48, 2, 1);
        put(&mut bytes, 50, 2, 6);
        64
    } else {
        put(&mut bytes, 22, 2, table);
        36
    };
    let label = label(wanted.label)?;
    put(&mut bytes, more, 1, 0x80);
    put(&mut bytes, more + 2, 1, 0x29);
    put(&mut bytes, more + 3, 4, wanted.serial.into());
    bytes[more + 7..more + 18].copy_from_slice(&label.unwrap_or(*b"NO NAME    "));
    let name = match kind {
        Kind::Fat12 => b"FAT12   ",
        Kind::Fat16 => b"FAT16   ",
        _ => b"FAT32   ",
    };
    bytes[more + 18..more + 26].copy_from_slice(name);
    // Computers that start from this wait for a key, and then try the next disk.
    let code = more + 26;
    bytes[1] = (code - 2) as u8;
    bytes[code..code + 7].copy_from_slice(&[0x31, 0xc0, 0xcd, 0x16, 0xcd, 0x19, 0xf4]);
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);

    // The first sector comes last, so that nothing is taken for a volume before.
    let end = clusters * sector + if is_large { cluster } else { 0 };
    clear(disk, 0, end)?;
    if is_large {
        let mut counts = buffer(sector as usize)?;
        put(&mut counts, 0, 4, 0x4161_5252);
        put(&mut counts, 484, 4, 0x6141_7272);
        put(&mut counts, 488, 4, count - 1);
        put(&mut counts, 492, 4, 3);
        put(&mut counts, 508, 4, 0xaa55_0000);
        disk.write(sector, &counts)?;
        disk.write(7 * sector, &counts)?;
        disk.write(6 * sector, &bytes)?;
    }
    let mut first = buffer(sector as usize)?;
    match kind {
        Kind::Fat12 => put(&mut first, 0, 3, 0xff_fff8),
        Kind::Fat16 => put(&mut first, 0, 4, 0xffff_fff8),
        _ => {
            put(&mut first, 0, 8, 0x0fff_ffff_0fff_fff8);
            put(&mut first, 8, 4, 0x0fff_ffff);
        }
    }
    for copy in 0..2 {
        disk.write((before + copy * table) * sector, &first)?;
    }
    if let Some(label) = label {
        let mut entries = buffer(sector as usize)?;
        entries[..11].copy_from_slice(&label);
        entries[11] = 0x08;
        let (time, _) = times::encode(wanted.now, wanted.ahead);
        put(&mut entries, 22, 4, time.into());
        let root = match is_large {
            true => clusters,
            false => clusters - root,
        };
        disk.write(root * sector, &entries)?;
    }
    disk.flush()?;
    disk.write(0, &bytes)
}

/// A name for a volume of FAT.
fn label(text: &str) -> Result<Option<names::Short>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let mut label = [b' '; 11];
    let is_right = |byte: u8| (b' '..0x7f).contains(&byte) && !b"\"*+,./:;<=>?[\\]|".contains(&byte);
    if text.len() > label.len() || !text.bytes().all(is_right) {
        return Err(Error::WrongName);
    }
    label[..text.len()].copy_from_slice(text.to_ascii_uppercase().as_bytes());
    Ok(Some(label))
}

fn make_exfat(disk: &impl Disk, wanted: &Wanted, len: u64) -> Result<()> {
    let sector = u64::from(wanted.sector);
    let cluster = wanted
        .cluster_bytes
        .map_or(cluster_bytes(Kind::ExFat, len), u64::from)
        .max(sector);
    if cluster > 32 << 20 || len < MIB {
        return Err(Error::Unknown);
    }
    // Where flash memory erases as a whole, if the volume is not tiny.
    let align = if len >= 64 * MIB { MIB } else { cluster.max(4096) };
    let table = (24 * sector).next_multiple_of(align);
    let most = (len - table) / cluster;
    let table_len = (4 * (most + 2)).next_multiple_of(sector);
    let clusters = (table + table_len).next_multiple_of(align.max(cluster));
    let count = len.saturating_sub(clusters) / cluster;
    if count < 16 || count > 0xffff_fff5 {
        return Err(Error::Unknown);
    }
    let upper = upper_list();
    let upper_bytes: Vec<u8> = upper.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    let bitmap_len = count.div_ceil(8);
    // The list of free clusters, that of letters, and the first directory follow each other.
    let bitmap_clusters = bitmap_len.div_ceil(cluster);
    let upper_clusters = (upper_bytes.len() as u64).div_ceil(cluster);
    let (upper_first, root) = (2 + bitmap_clusters, 2 + bitmap_clusters + upper_clusters);
    let used = root - 1;
    if used >= count {
        return Err(Error::Unknown);
    }
    let place = |cluster_number: u64| clusters + (cluster_number - 2) * cluster;

    let mut start = buffer(12 * sector as usize)?;
    start[..11].copy_from_slice(b"\xeb\x76\x90EXFAT   ");
    put(&mut start, 64, 8, wanted.hidden);
    put(&mut start, 72, 8, len / sector);
    put(&mut start, 80, 4, table / sector);
    put(&mut start, 84, 4, table_len / sector);
    put(&mut start, 88, 4, clusters / sector);
    put(&mut start, 92, 4, count);
    put(&mut start, 96, 4, root);
    put(&mut start, 100, 4, wanted.serial.into());
    put(&mut start, 104, 2, 0x100);
    put(&mut start, 108, 1, sector.trailing_zeros().into());
    put(&mut start, 109, 1, (cluster / sector).trailing_zeros().into());
    put(&mut start, 110, 1, 1);
    put(&mut start, 111, 1, 0x80);
    put(&mut start, 112, 1, used * 100 / count);
    start[120..127].copy_from_slice(&[0x31, 0xc0, 0xcd, 0x16, 0xcd, 0x19, 0xf4]);
    put(&mut start, 510, 2, 0xaa55);
    let sector_len = sector as usize;
    for index in 1..9 {
        put(&mut start, (index + 1) * sector_len - 4, 4, 0xaa55_0000);
    }
    let bytes = start[..11 * sector_len].iter().enumerate();
    // What changes while the volume is in use does not count.
    let bytes = bytes.filter(|(at, _)| !matches!(at, 106 | 107 | 112));
    let sum = sum32(bytes.map(|(_, byte)| *byte));
    for sum_place in start[11 * sector_len..].chunks_exact_mut(4) {
        sum_place.copy_from_slice(&sum.to_le_bytes());
    }

    clear(disk, 0, table + table_len)?;
    clear(disk, clusters, place(root + 1))?;
    let mut numbers = Vec::new();
    numbers.extend(u64::to_le_bytes(0xffff_ffff_ffff_fff8));
    for (first, clusters) in [(2, bitmap_clusters), (upper_first, upper_clusters), (root, 1)] {
        for number in first..first + clusters {
            let next = match number + 1 == first + clusters {
                true => u32::MAX,
                false => number as u32 + 1,
            };
            numbers.extend(next.to_le_bytes());
        }
    }
    let mut bitmap = buffer(used.div_ceil(8) as usize)?;
    for cluster in 0..used {
        bitmap[(cluster / 8) as usize] |= 1 << (cluster % 8);
    }
    let mut entries = Vec::new();
    let mut entry = [0u8; 32];
    let units: Vec<u16> = wanted.label.trim().encode_utf16().collect();
    if units.len() > 11 {
        return Err(Error::WrongName);
    }
    entry[0] = if units.is_empty() { 0x03 } else { 0x83 };
    entry[1] = units.len() as u8;
    for (index, unit) in units.iter().enumerate() {
        put(&mut entry, 2 + 2 * index, 2, (*unit).into());
    }
    entries.extend(entry);
    entry = [0; 32];
    entry[0] = 0x81;
    put(&mut entry, 20, 4, 2);
    put(&mut entry, 24, 8, bitmap_len);
    entries.extend(entry);
    entry = [0; 32];
    entry[0] = 0x82;
    put(&mut entry, 4, 4, sum32(upper_bytes.iter().copied()).into());
    put(&mut entry, 20, 4, upper_first);
    put(&mut entry, 24, 8, upper_bytes.len() as u64);
    entries.extend(entry);
    for (place, bytes) in [
        (table, &numbers),
        (place(2), &bitmap),
        (place(upper_first), &upper_bytes),
        (place(root), &entries),
    ] {
        // Whole sectors, as disks want them.
        let mut whole = buffer(bytes.len().next_multiple_of(sector_len))?;
        whole[..bytes.len()].copy_from_slice(bytes);
        disk.write(place, &whole)?;
    }
    disk.write(12 * sector, &start)?;
    disk.flush()?;
    disk.write(0, &start)
}

fn sum32(bytes: impl Iterator<Item = u8>) -> u32 {
    bytes.fold(0u32, |sum, byte| {
        sum.rotate_right(1).wrapping_add(byte.into())
    })
}

/// The large letter for each letter, with the many that have none left out.
fn upper_list() -> Vec<u16> {
    let upper = |unit: u16| {
        let letter = char::from_u32(unit.into());
        let upper = letter.map(|letter| names::upper(letter));
        upper.and_then(|upper| u16::try_from(u32::from(upper)).ok()).unwrap_or(unit)
    };
    let mut list = Vec::new();
    let mut unit = 0u32;
    while unit < 65_536 {
        let same = (unit..65_536).take_while(|unit| upper(*unit as u16) == *unit as u16);
        let count = same.count() as u32;
        // The first ones have to be there, and few of them need no more room than their number.
        if count > 2 && unit >= 128 {
            // The number has 16 bits.
            let count = count.min(65_535);
            list.extend([u16::MAX, count as u16]);
            unit += count;
        } else {
            list.push(upper(unit as u16));
            unit += 1;
        }
    }
    list
}
