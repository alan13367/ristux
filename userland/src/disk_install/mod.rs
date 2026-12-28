//! Puts an installed system on a disk. The installer and the host tool
//! `tools/build_vm_disk.rs` share this code.
//!
//! A whole disk starts both on UEFI and on BIOS computers:
//!
//! 1. A small partition for GRUB's BIOS version, which the boot sector loads.
//! 2. The EFI system partition with GRUB's UEFI version.
//! 3. The ext2 root filesystem, which fills the rest.
//!
//! In free space beside other systems, only the last two are added, because the boot sector
//! belongs to the others.
//!
//! GRUB cannot read an encrypted root. Then there is another small partition before it, for the
//! files that GRUB needs. Who installs fills it.

use alloc::{vec, vec::Vec};
use core::ops::Range;

pub mod ext2;
mod gpt;
// Not the crate, because `build_vm_disk` is compiled without Cargo.
#[path = "../../../partitions/src/table.rs"]
#[allow(dead_code)]
mod table;

pub const SECTOR: u64 = 512;
/// Partitions start at multiples of 1 MiB, which suits every kind of disk.
const ALIGNMENT: u64 = 2048;
const BIOS_BOOT_START: u64 = ALIGNMENT;
const ESP_START: u64 = 2 * ALIGNMENT;
/// Random bytes for the identifiers of the disk, its partitions, and the root
/// filesystem.
pub const RANDOM_BYTES: usize = 6 * 16;
/// For a few kernels.
pub const BOOT_BYTES: u64 = 256 << 20;

/// Images that are too large to keep in memory.
#[derive(Clone, Copy)]
pub enum Source {
    /// The EFI system partition, a complete FAT filesystem.
    Esp,
    /// The root filesystem.
    Root,
}

pub trait Disk {
    /// Writes whole sectors at a byte offset.
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), &'static str>;
    /// Fills the whole buffer.
    fn read(&mut self, from: Source, offset: u64, buffer: &mut [u8]) -> Result<(), &'static str>;
    fn progress(&mut self, done: u64, total: u64);
    /// Whether the root is encrypted, and needs a partition for GRUB's files before it.
    fn is_encrypted(&self) -> bool {
        false
    }
    /// Hears where the root goes, before anything is written there. Returns how many bytes the
    /// filesystem can have. What is written there from now on belongs to the filesystem, which
    /// starts at the same offset.
    fn prepare_root(&mut self, _start: u64, bytes: u64) -> Result<u64, &'static str> {
        Ok(bytes)
    }
}

pub struct BootImages<'a> {
    pub bios_boot_sector: &'a [u8],
    pub bios_core: &'a [u8],
    /// Size of `Source::Esp`.
    pub esp_bytes: u64,
}

/// A partition of the new system.
#[allow(dead_code)]
pub struct Partition {
    pub number: u32,
    pub first: u64,
    pub sectors: u64,
    pub id: gpt::Guid,
}

/// Where the system is now. The host tool does not need to know.
#[allow(dead_code)]
pub struct Installed {
    /// With GRUB for UEFI.
    pub esp: Partition,
    /// With the files for GRUB, if it cannot read the root.
    pub boot: Option<Partition>,
    pub root: Partition,
}

/// Puts the partitions with the files for UEFI and with the system into free space. Those of
/// others stay as they are. `old` is the start of the disk, with `TABLE_BYTES` bytes.
///
/// The partition table is written last, and first at the end of the disk. Until then, nothing
/// has happened to the disk as others see it.
#[allow(dead_code)]
pub fn install_beside(
    disk: &mut impl Disk,
    disk_bytes: u64,
    old: &[u8],
    space: Range<u64>,
    esp_bytes: u64,
    random: &[u8; RANDOM_BYTES],
) -> Result<Installed, &'static str> {
    let sectors = disk_bytes / SECTOR;
    let esp_start = space.start.next_multiple_of(ALIGNMENT);
    let boot_start = (esp_start + esp_bytes.div_ceil(SECTOR)).next_multiple_of(ALIGNMENT);
    let root_end = space.end / ALIGNMENT * ALIGNMENT;
    let partitions = partitions(random, esp_start, boot_start, root_end, disk.is_encrypted());
    let partitions = partitions.ok_or("the free space is too small")?;
    let (tables, number) = gpt::add(sectors, old, &partitions)?;

    copy_root(disk, &partitions, random)?;
    copy_esp(disk, esp_start, esp_bytes)?;
    disk.write((sectors - gpt::BACKUP_SECTORS) * SECTOR, &tables.backup)?;
    // The boot sector is not ours.
    disk.write(SECTOR, &tables.primary[SECTOR as usize..])?;
    Ok(installed(&partitions, number))
}

/// The last partition gets the root filesystem.
fn copy_root(
    disk: &mut impl Disk,
    partitions: &[gpt::Partition],
    random: &[u8; RANDOM_BYTES],
) -> Result<(), &'static str> {
    let root = partitions.last().ok_or("there is no partition")?;
    let start = root.first * SECTOR;
    let bytes = disk.prepare_root(start, (root.end - root.first) * SECTOR)?;
    ext2::Image::open(disk, bytes)?.copy_to(disk, start, id(random, 4))
}

/// What `install_beside` needs to know of the disk.
#[allow(dead_code)]
pub const TABLE_BYTES: usize = (gpt::PRIMARY_SECTORS * SECTOR) as usize;

fn id(random: &[u8; RANDOM_BYTES], index: usize) -> gpt::Guid {
    let mut id = [0; 16];
    id.copy_from_slice(&random[index * 16..][..16]);
    gpt::random_guid(id)
}

fn partitions(
    random: &[u8; RANDOM_BYTES],
    esp_start: u64,
    boot_start: u64,
    root_end: u64,
    is_encrypted: bool,
) -> Option<Vec<gpt::Partition>> {
    let mut all = vec![gpt::Partition {
        kind: gpt::EFI_SYSTEM,
        id: id(random, 2),
        first: esp_start,
        end: boot_start,
        name: "Ristux EFI system",
    }];
    let mut root_start = boot_start;
    if is_encrypted {
        root_start += BOOT_BYTES / SECTOR;
        all.push(gpt::Partition {
            kind: gpt::LINUX,
            id: id(random, 5),
            first: boot_start,
            end: root_start,
            name: "Ristux boot",
        });
    }
    all.push(gpt::Partition {
        kind: match is_encrypted {
            true => gpt::LINUX_ENCRYPTED,
            false => gpt::LINUX,
        },
        id: id(random, 3),
        first: root_start,
        end: root_end,
        name: "Ristux root",
    });
    (root_start < root_end).then_some(all)
}

fn installed(partitions: &[gpt::Partition], number: u32) -> Installed {
    let part = |index: usize| Partition {
        number: number + index as u32,
        first: partitions[index].first,
        sectors: partitions[index].end - partitions[index].first,
        id: partitions[index].id,
    };
    let last = partitions.len() - 1;
    Installed {
        esp: part(0),
        boot: (last == 2).then(|| part(1)),
        root: part(last),
    }
}

/// Erases the disk and installs the system.
///
/// The partition table is removed first and written last, so that a disk with an
/// unfinished installation is recognized as empty.
pub fn install(
    disk: &mut impl Disk,
    disk_bytes: u64,
    images: &BootImages,
    random: &[u8; RANDOM_BYTES],
) -> Result<Installed, &'static str> {
    let sectors = disk_bytes / SECTOR;
    let boot_start = (ESP_START + images.esp_bytes.div_ceil(SECTOR)).next_multiple_of(ALIGNMENT);
    let root_end = sectors.saturating_sub(gpt::BACKUP_SECTORS) / ALIGNMENT * ALIGNMENT;
    let others = partitions(random, ESP_START, boot_start, root_end, disk.is_encrypted());
    let others = others.ok_or("the disk is too small")?;
    if let Some(root) = others.last() {
        // This finds out whether the image is right, while the disk is still as before.
        ext2::Image::open(disk, (root.end - root.first) * SECTOR)?;
    }
    if images.bios_core.len() as u64 > (ESP_START - BIOS_BOOT_START) * SECTOR {
        return Err("GRUB does not fit in its partition");
    }

    disk.write(0, &vec![0; (gpt::PRIMARY_SECTORS * SECTOR) as usize])?;
    copy_root(disk, &others, random)?;
    copy_esp(disk, ESP_START, images.esp_bytes)?;
    disk.write(BIOS_BOOT_START * SECTOR, &patched_core(images.bios_core)?)?;

    let bios = gpt::Partition {
        kind: gpt::BIOS_BOOT,
        id: id(random, 1),
        first: BIOS_BOOT_START,
        end: ESP_START,
        name: "Ristux BIOS boot",
    };
    let mut all = vec![bios];
    all.extend(others);
    let boot_code = patched_boot_sector(images.bios_boot_sector)?;
    let tables = gpt::tables(sectors, id(random, 0), &all, &boot_code);
    disk.write((sectors - gpt::BACKUP_SECTORS) * SECTOR, &tables.backup)?;
    disk.write(0, &tables.primary)?;
    Ok(installed(&all[1..], 2))
}

fn copy_esp(disk: &mut impl Disk, start: u64, bytes: u64) -> Result<(), &'static str> {
    if !bytes.is_multiple_of(SECTOR) {
        return Err("the EFI system partition is incomplete");
    }
    let mut buffer = vec![0; 1 << 20];
    let mut done = 0;
    while done < bytes {
        let count = (bytes - done).min(buffer.len() as u64);
        let data = &mut buffer[..count as usize];
        disk.read(Source::Esp, done, data)?;
        disk.write(start * SECTOR + done, data)?;
        done += count;
    }
    Ok(())
}

/// GRUB's boot sector holds the position of the rest of GRUB.
fn patched_boot_sector(boot: &[u8]) -> Result<[u8; gpt::BOOT_CODE_BYTES], &'static str> {
    let mut code = [0; gpt::BOOT_CODE_BYTES];
    code.copy_from_slice(
        boot.get(..gpt::BOOT_CODE_BYTES)
            .ok_or("GRUB's boot sector is too short")?,
    );
    code[0x5c..0x64].copy_from_slice(&BIOS_BOOT_START.to_le_bytes());
    Ok(code)
}

/// The first sector of the rest of GRUB loads what follows it. The result is
/// padded to whole sectors.
fn patched_core(core: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut core = Vec::from(core);
    core.get_mut(0x1f4..0x1fc)
        .ok_or("GRUB's BIOS image is too short")?
        .copy_from_slice(&(BIOS_BOOT_START + 1).to_le_bytes());
    core.resize(core.len().next_multiple_of(SECTOR as usize), 0);
    Ok(core)
}
