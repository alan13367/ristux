//! Reads the directories of FAT volumes, such as the EFI system partition.

use std::{fs::File, os::unix::fs::FileExt};

const ENTRY: usize = 32;
/// A directory with more than this is not one of a boot loader.
const MOST_CLUSTERS: usize = 64;

pub struct Volume<'a> {
    file: &'a File,
    /// 12, 16, or 32 bits for each cluster.
    bits: u32,
    cluster_bytes: usize,
    table: u64,
    /// Where cluster 2 is.
    data: u64,
    clusters: u32,
    root: Root,
}

#[derive(Clone, Copy)]
enum Root {
    /// Where it is, and its size, on small volumes.
    Fixed(u64, usize),
    Cluster(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub is_directory: bool,
    cluster: u32,
}

fn number(bytes: &[u8]) -> u32 {
    let bytes = bytes.iter().rev();
    bytes.fold(0, |value, byte| value << 8 | u32::from(*byte))
}

impl<'a> Volume<'a> {
    pub fn open(file: &'a File) -> Option<Self> {
        let mut boot = [0; 512];
        file.read_exact_at(&mut boot, 0).ok()?;
        let field = |at: usize, len: usize| number(&boot[at..at + len]);
        let (sector, per_cluster) = (field(11, 2), field(13, 1));
        let is_sound = matches!(sector, 512 | 1024 | 2048 | 4096)
            && per_cluster.is_power_of_two()
            && matches!(field(16, 1), 1 | 2)
            && boot[510..] == [0x55, 0xaa];
        if !is_sound {
            return None;
        }
        let either = |small: u32, large: u32| if small != 0 { small } else { large };
        let table_sectors = either(field(22, 2), field(36, 4));
        let sectors = either(field(19, 2), field(32, 4));
        let root_bytes = field(17, 2) * ENTRY as u32;
        let root_start =
            u64::from(field(14, 2)) + u64::from(field(16, 1)) * u64::from(table_sectors);
        let data = root_start + u64::from(root_bytes.div_ceil(sector));
        let clusters = u64::from(sectors).checked_sub(data)? / u64::from(per_cluster);
        let bits = match clusters {
            0..4085 => 12,
            4085..65525 => 16,
            _ => 32,
        };
        let sector_bytes = u64::from(sector);
        Some(Self {
            file,
            bits,
            cluster_bytes: (sector * per_cluster) as usize,
            table: u64::from(field(14, 2)) * sector_bytes,
            data: data * sector_bytes,
            clusters: clusters as u32,
            root: match bits {
                32 => Root::Cluster(field(44, 4)),
                _ => Root::Fixed(root_start * sector_bytes, root_bytes as usize),
            },
        })
    }

    fn after(&self, cluster: u32) -> Option<u32> {
        let bit = u64::from(cluster) * u64::from(self.bits);
        let mut bytes = [0; 4];
        let count = if self.bits == 32 { 4 } else { 2 };
        let at = self.table + bit / 8;
        self.file.read_exact_at(&mut bytes[..count], at).ok()?;
        let value = number(&bytes[..count]) >> (bit % 8);
        // The upper four bits of 32 mean nothing.
        Some(value & ((1u64 << self.bits.min(28)) - 1) as u32)
    }

    fn read(&self, start: Root) -> Option<Vec<u8>> {
        let mut cluster = match start {
            Root::Fixed(at, len) => {
                let mut data = vec![0; len];
                self.file.read_exact_at(&mut data, at).ok()?;
                return Some(data);
            }
            Root::Cluster(cluster) => cluster,
        };
        let mut data = Vec::new();
        for _ in 0..MOST_CLUSTERS {
            // Anything else is the end.
            if !(2..self.clusters + 2).contains(&cluster) {
                break;
            }
            let start = data.len();
            data.resize(start + self.cluster_bytes, 0);
            let at = self.data + u64::from(cluster - 2) * self.cluster_bytes as u64;
            self.file.read_exact_at(&mut data[start..], at).ok()?;
            cluster = self.after(cluster)?;
        }
        Some(data)
    }

    /// What is in a directory, such as `EFI/ubuntu`. Capital letters make no difference.
    pub fn list(&self, path: &str) -> Option<Vec<Entry>> {
        let mut entries = entries(&self.read(self.root)?);
        for part in path.split('/').filter(|part| !part.is_empty()) {
            let is_it =
                |entry: &&Entry| entry.is_directory && entry.name.eq_ignore_ascii_case(part);
            let cluster = entries.iter().find(is_it)?.cluster;
            entries = self::entries(&self.read(Root::Cluster(cluster))?);
        }
        Some(entries)
    }
}

/// The entries in the bytes of a directory.
fn entries(data: &[u8]) -> Vec<Entry> {
    const LONG_NAME: u8 = 0x0f;
    const IS_LABEL: u8 = 0x08;
    const IS_DIRECTORY: u8 = 0x10;
    const LAST: u8 = 0x40;
    let mut found = Vec::new();
    // Parts of a long name come before the entry, the last one first.
    let mut long: Vec<u16> = Vec::new();
    for entry in data.as_chunks::<ENTRY>().0 {
        match (entry[0], entry[11]) {
            (0, _) => break,
            (0xe5, _) => long.clear(),
            (order, LONG_NAME) => {
                if order & LAST != 0 {
                    long.clear();
                }
                let places = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
                let part = places.map(|at| u16::from_le_bytes([entry[at], entry[at + 1]]));
                long.splice(0..0, part);
            }
            (b'.', _) => long.clear(),
            (_, kind) if kind & IS_LABEL != 0 => long.clear(),
            (_, kind) => {
                let end = long.iter().position(|unit| *unit == 0);
                let name = match long.is_empty() {
                    true => short_name(entry),
                    false => String::from_utf16_lossy(&long[..end.unwrap_or(long.len())]),
                };
                long.clear();
                found.push(Entry {
                    name,
                    is_directory: kind & IS_DIRECTORY != 0,
                    cluster: number(&entry[20..22]) << 16 | number(&entry[26..28]),
                });
            }
        }
    }
    found
}

fn short_name(entry: &[u8; ENTRY]) -> String {
    let part = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim_end().to_lowercase();
    let (name, end) = (part(&entry[..8]), part(&entry[8..11]));
    if end.is_empty() {
        name
    } else {
        format!("{name}.{end}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_entries() {
        let mut data = Vec::new();
        let mut long = [0u8; ENTRY];
        (long[0], long[11]) = (0x41, 0x0f);
        let places = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        for (at, unit) in places.into_iter().zip("Microsoft\0".encode_utf16()) {
            long[at..at + 2].copy_from_slice(&unit.to_le_bytes());
        }
        data.extend(long);
        let mut short = *b"MICROS~1   \x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x07\0\0\0\0\0";
        data.extend(short);
        short[..12].copy_from_slice(b"BOOTX64 EFI\x20");
        data.extend(short);
        data.extend([0; ENTRY]);
        data.extend(short);
        let found = entries(&data);
        assert_eq!(found.len(), 2);
        assert_eq!(
            (&*found[0].name, found[0].is_directory),
            ("Microsoft", true)
        );
        assert_eq!(found[0].cluster, 7);
        assert_eq!(
            (&*found[1].name, found[1].is_directory),
            ("bootx64.efi", false)
        );
    }
}
