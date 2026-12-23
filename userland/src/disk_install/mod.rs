//! Puts an installed system on a whole disk. The installer and the host tool
//! `tools/build_vm_disk.rs` share this code.
//!
//! The disk starts both on UEFI and on BIOS computers:
//!
//! 1. A small partition for GRUB's BIOS version, which the boot sector loads.
//! 2. The EFI system partition with GRUB's UEFI version.
//! 3. The ext2 root filesystem, which fills the rest.

use alloc::{vec, vec::Vec};

mod ext2;
mod gpt;

pub const SECTOR: u64 = 512;
// The host tool does not mount what it wrote.
#[allow(dead_code)]
pub const ROOT_PARTITION: u32 = 3;
/// Partitions start at multiples of 1 MiB, which suits every kind of disk.
const ALIGNMENT: u64 = 2048;
const BIOS_BOOT_START: u64 = ALIGNMENT;
const ESP_START: u64 = 2 * ALIGNMENT;
/// Random bytes for the identifiers of the disk, its partitions, and the root
/// filesystem.
pub const RANDOM_BYTES: usize = 5 * 16;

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
}

pub struct BootImages<'a> {
    pub bios_boot_sector: &'a [u8],
    pub bios_core: &'a [u8],
    /// Size of `Source::Esp`.
    pub esp_bytes: u64,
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
) -> Result<(), &'static str> {
    let sectors = disk_bytes / SECTOR;
    let root_start = (ESP_START + images.esp_bytes.div_ceil(SECTOR)).next_multiple_of(ALIGNMENT);
    let root_end = sectors.saturating_sub(gpt::BACKUP_SECTORS) / ALIGNMENT * ALIGNMENT;
    if root_end <= root_start {
        return Err("the disk is too small");
    }
    let root_bytes = (root_end - root_start) * SECTOR;
    if images.bios_core.len() as u64 > (ESP_START - BIOS_BOOT_START) * SECTOR {
        return Err("GRUB does not fit in its partition");
    }
    let id = |index: usize| gpt::random_guid(&random[index * 16..][..16]);
    let mut root = ext2::Image::open(disk, root_bytes)?;

    disk.write(0, &vec![0; (gpt::PRIMARY_SECTORS * SECTOR) as usize])?;
    root.copy_to(disk, root_start * SECTOR, id(4))?;
    copy_esp(disk, images.esp_bytes)?;
    disk.write(BIOS_BOOT_START * SECTOR, &patched_core(images.bios_core)?)?;

    let partitions = [
        gpt::Partition {
            kind: gpt::BIOS_BOOT,
            id: id(1),
            first: BIOS_BOOT_START,
            end: ESP_START,
            name: "Ristux BIOS boot",
        },
        gpt::Partition {
            kind: gpt::EFI_SYSTEM,
            id: id(2),
            first: ESP_START,
            end: root_start,
            name: "Ristux EFI system",
        },
        gpt::Partition {
            kind: gpt::LINUX_DATA,
            id: id(3),
            first: root_start,
            end: root_end,
            name: "Ristux root",
        },
    ];
    let boot_code = patched_boot_sector(images.bios_boot_sector)?;
    let tables = gpt::tables(sectors, id(0), &partitions, &boot_code);
    disk.write((sectors - gpt::BACKUP_SECTORS) * SECTOR, &tables.backup)?;
    disk.write(0, &tables.primary)
}

fn copy_esp(disk: &mut impl Disk, bytes: u64) -> Result<(), &'static str> {
    if !bytes.is_multiple_of(SECTOR) {
        return Err("the EFI system partition is incomplete");
    }
    let mut buffer = vec![0; 1 << 20];
    let mut done = 0;
    while done < bytes {
        let count = (bytes - done).min(buffer.len() as u64);
        let data = &mut buffer[..count as usize];
        disk.read(Source::Esp, done, data)?;
        disk.write(ESP_START * SECTOR + done, data)?;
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
