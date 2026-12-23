//! The system disk: one interface for whichever block device was found.

use core::ptr;

use super::cache::Cache;
use crate::{
    drivers::{
        ahci,
        virtio_blk::{self, BlockError},
    },
    memory::paging::phys_to_virt,
    multiboot::BootInfo,
    sync::spinlock::SpinLock,
};

const SECTOR: usize = 512;

static DISK: SpinLock<Disk> = SpinLock::new(Disk::None);
/// Held for a whole transfer, so that it always matches the disk.
static CACHE: SpinLock<Option<Cache>> = SpinLock::new(None);

#[derive(Clone, Copy)]
enum Disk {
    None,
    VirtIo,
    Sata,
    /// A disk image that the boot loader placed in memory. Changes are lost at
    /// power-off.
    Memory(MemoryDisk),
}

#[derive(Clone, Copy)]
struct MemoryDisk {
    base: usize,
    sectors: u64,
}

impl MemoryDisk {
    fn address(&self, sector: u64, count: u32, buffer: usize) -> Result<usize, BlockError> {
        let end = sector
            .checked_add(count.into())
            .ok_or(BlockError::IoError)?;
        if end > self.sectors || buffer < count as usize * SECTOR {
            return Err(BlockError::IoError);
        }
        Ok(self.base + sector as usize * SECTOR)
    }
}

/// Picks the system disk. A boot module named `rootdisk` comes first: a system
/// started from it must not touch the disks of the computer.
pub fn init(boot_info: &BootInfo) {
    let module = boot_info
        .modules()
        .find(|module| module.command_line.split_whitespace().next() == Some("rootdisk"));
    let disk = if let Some(module) = module {
        // The frame allocator keeps module memory reserved.
        Disk::Memory(MemoryDisk {
            base: phys_to_virt(module.start as usize),
            sectors: (module.size() / SECTOR) as u64,
        })
    } else if virtio_blk::is_present() {
        Disk::VirtIo
    } else if ahci::is_present() {
        Disk::Sata
    } else {
        Disk::None
    };
    if matches!(disk, Disk::VirtIo | Disk::Sata) {
        *CACHE.lock() = Some(Cache::new());
    }
    *DISK.lock() = disk;
    match name() {
        Some(name) => crate::println!("System disk: /dev/{}, {} MiB.", name, sector_count() / 2048),
        None => crate::println!("No system disk found."),
    }
}

/// Device name without `/dev/`, for example `vda`.
pub fn name() -> Option<&'static str> {
    match *DISK.lock() {
        Disk::None => None,
        Disk::VirtIo => Some("vda"),
        Disk::Sata => Some("sda"),
        Disk::Memory(_) => Some("ram0"),
    }
}

pub fn sector_count() -> u64 {
    match *DISK.lock() {
        Disk::None => 0,
        Disk::VirtIo => virtio_blk::sector_count(),
        Disk::Sata => ahci::sector_count(),
        Disk::Memory(disk) => disk.sectors,
    }
}

pub fn read_sectors(sector: u64, count: u32, buf: &mut [u8]) -> Result<(), BlockError> {
    match &*DISK.lock() {
        Disk::None => Err(BlockError::NotReady),
        Disk::VirtIo => read_cached(
            sector,
            count,
            buf,
            virtio_blk::sector_count(),
            virtio_blk::read_sectors,
        ),
        Disk::Sata => read_cached(sector, count, buf, ahci::sector_count(), ahci::read_sectors),
        Disk::Memory(disk) => {
            let source = disk.address(sector, count, buf.len())?;
            let bytes = count as usize * SECTOR;
            unsafe { ptr::copy_nonoverlapping(source as *const u8, buf.as_mut_ptr(), bytes) };
            Ok(())
        }
    }
}

pub fn write_sectors(sector: u64, count: u32, buf: &[u8]) -> Result<(), BlockError> {
    match &*DISK.lock() {
        Disk::None => Err(BlockError::NotReady),
        Disk::VirtIo => write_cached(sector, count, buf, virtio_blk::write_sectors),
        Disk::Sata => write_cached(sector, count, buf, ahci::write_sectors),
        Disk::Memory(disk) => {
            let target = disk.address(sector, count, buf.len())?;
            let bytes = count as usize * SECTOR;
            unsafe { ptr::copy_nonoverlapping(buf.as_ptr(), target as *mut u8, bytes) };
            Ok(())
        }
    }
}

/// Returns once all earlier writes would survive a power cut.
pub fn flush() -> Result<(), BlockError> {
    match &*DISK.lock() {
        Disk::Sata => ahci::flush(),
        // The VirtIO driver does not accept the feature for a write cache, so
        // the host has to save each write before it reports it as done.
        Disk::None | Disk::VirtIo | Disk::Memory(_) => Ok(()),
    }
}

fn read_cached(
    sector: u64,
    count: u32,
    buf: &mut [u8],
    disk_sectors: u64,
    read: fn(u64, u32, &mut [u8]) -> Result<(), BlockError>,
) -> Result<(), BlockError> {
    let bytes = count as usize * SECTOR;
    let output = buf.get_mut(..bytes).ok_or(BlockError::IoError)?;
    match CACHE.lock().as_mut() {
        Some(cache) => cache.read(sector, output, disk_sectors, read),
        None => read(sector, count, output),
    }
}

fn write_cached(
    sector: u64,
    count: u32,
    buf: &[u8],
    write: fn(u64, u32, &[u8]) -> Result<(), BlockError>,
) -> Result<(), BlockError> {
    let bytes = count as usize * SECTOR;
    let input = buf.get(..bytes).ok_or(BlockError::IoError)?;
    let mut cache = CACHE.lock();
    let result = write(sector, count, input);
    if let Some(cache) = cache.as_mut() {
        match result {
            Ok(()) => cache.wrote(sector, input),
            Err(_) => cache.discard(sector, count),
        }
    }
    result
}

pub fn read_bytes(offset: u64, output: &mut [u8]) -> Result<usize, BlockError> {
    if output.is_empty() {
        return Ok(0);
    }
    let disk_bytes = sector_count().saturating_mul(512);
    if offset >= disk_bytes {
        return Ok(0);
    }
    let count = output.len().min((disk_bytes - offset) as usize);
    let mut done = 0usize;
    while done < count {
        let absolute = offset + done as u64;
        let sector = absolute / 512;
        let sector_offset = (absolute % 512) as usize;
        let chunk = (512 - sector_offset).min(count - done);
        let mut bounce = [0u8; 512];
        read_sectors(sector, 1, &mut bounce)?;
        output[done..done + chunk].copy_from_slice(&bounce[sector_offset..sector_offset + chunk]);
        done += chunk;
    }
    Ok(done)
}

pub fn write_bytes(offset: u64, input: &[u8]) -> Result<usize, BlockError> {
    if input.is_empty() {
        return Ok(0);
    }
    let disk_bytes = sector_count().saturating_mul(512);
    if offset >= disk_bytes {
        return Ok(0);
    }
    let count = input.len().min((disk_bytes - offset) as usize);
    let mut done = 0usize;
    while done < count {
        let absolute = offset + done as u64;
        let sector = absolute / 512;
        let sector_offset = (absolute % 512) as usize;
        let chunk = (512 - sector_offset).min(count - done);
        let mut bounce = [0u8; 512];
        if sector_offset != 0 || chunk != 512 {
            read_sectors(sector, 1, &mut bounce)?;
        }
        bounce[sector_offset..sector_offset + chunk].copy_from_slice(&input[done..done + chunk]);
        write_sectors(sector, 1, &bounce)?;
        done += chunk;
    }
    Ok(done)
}
