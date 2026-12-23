//! The system disk: one interface for whichever block device was found.

use alloc::vec;
use core::ptr;

use super::cache::Cache;
use crate::{
    drivers::{
        ahci,
        virtio_blk::{self, BlockError},
    },
    memory::paging::phys_to_virt,
    multiboot::BootInfo,
    sync::{
        mutex::{Mutex, Rank},
        spinlock::SpinLock,
    },
};

const SECTOR: usize = 512;
/// Bytes written to the disk at a time by `write_bytes`.
const MAX_TRANSFER: usize = 64 * 1024;

static DISK: SpinLock<Disk> = SpinLock::new(Disk::None);
/// Held for a whole transfer, so that it always matches the disk.
static CACHE: Mutex<Option<Cache>> = Mutex::new(Rank::DiskCache, None);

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

fn disk() -> Disk {
    *DISK.lock()
}

/// Device name without `/dev/`, for example `vda`.
pub fn name() -> Option<&'static str> {
    match disk() {
        Disk::None => None,
        Disk::VirtIo => Some("vda"),
        Disk::Sata => Some("sda"),
        Disk::Memory(_) => Some("ram0"),
    }
}

/// What the disk says about itself, in the format of the ATA command IDENTIFY
/// DEVICE.
pub fn identity() -> Option<[u8; SECTOR]> {
    match disk() {
        Disk::Sata => ahci::identity(),
        Disk::None | Disk::VirtIo | Disk::Memory(_) => None,
    }
}

pub fn sector_count() -> u64 {
    match disk() {
        Disk::None => 0,
        Disk::VirtIo => virtio_blk::sector_count(),
        Disk::Sata => ahci::sector_count(),
        Disk::Memory(disk) => disk.sectors,
    }
}

pub fn read_sectors(sector: u64, count: u32, buf: &mut [u8]) -> Result<(), BlockError> {
    match disk() {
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
            let _guard = CACHE.lock();
            let source = disk.address(sector, count, buf.len())?;
            let bytes = count as usize * SECTOR;
            unsafe { ptr::copy_nonoverlapping(source as *const u8, buf.as_mut_ptr(), bytes) };
            Ok(())
        }
    }
}

pub fn write_sectors(sector: u64, count: u32, buf: &[u8]) -> Result<(), BlockError> {
    match disk() {
        Disk::None => Err(BlockError::NotReady),
        Disk::VirtIo => write_cached(sector, count, buf, virtio_blk::write_sectors),
        Disk::Sata => write_cached(sector, count, buf, ahci::write_sectors),
        Disk::Memory(disk) => {
            let _guard = CACHE.lock();
            let target = disk.address(sector, count, buf.len())?;
            let bytes = count as usize * SECTOR;
            unsafe { ptr::copy_nonoverlapping(buf.as_ptr(), target as *mut u8, bytes) };
            Ok(())
        }
    }
}

/// Returns once all earlier writes would survive a power cut.
pub fn flush() -> Result<(), BlockError> {
    match disk() {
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

/// Reads up to the end of the disk, and returns the number of bytes.
pub fn read_bytes(offset: u64, output: &mut [u8]) -> Result<usize, BlockError> {
    let count = bytes_until_end(offset, output.len());
    let mut done = 0;
    while done < count {
        let (sector, skip) = split(offset + done as u64);
        let rest = &mut output[done..count];
        if skip == 0 && rest.len() >= SECTOR {
            let sectors = rest.len() / SECTOR;
            read_sectors(sector, sectors as u32, rest)?;
            done += sectors * SECTOR;
        } else {
            let mut bounce = [0; SECTOR];
            read_sectors(sector, 1, &mut bounce)?;
            let part = rest.len().min(SECTOR - skip);
            rest[..part].copy_from_slice(&bounce[skip..skip + part]);
            done += part;
        }
    }
    Ok(count)
}

/// Writes up to the end of the disk, and returns the number of bytes.
pub fn write_bytes(offset: u64, input: &[u8]) -> Result<usize, BlockError> {
    let count = bytes_until_end(offset, input.len());
    // `input` may be user memory, which a disk controller cannot find.
    let mut bounce = vec![0; count.next_multiple_of(SECTOR).min(MAX_TRANSFER)];
    let mut done = 0;
    while done < count {
        let (sector, skip) = split(offset + done as u64);
        let rest = &input[done..count];
        let part = if skip == 0 && rest.len() >= SECTOR {
            (rest.len() / SECTOR * SECTOR).min(bounce.len())
        } else {
            read_sectors(sector, 1, &mut bounce)?;
            rest.len().min(SECTOR - skip)
        };
        bounce[skip..skip + part].copy_from_slice(&rest[..part]);
        write_sectors(sector, (skip + part).div_ceil(SECTOR) as u32, &bounce)?;
        done += part;
    }
    Ok(count)
}

fn bytes_until_end(offset: u64, wanted: usize) -> usize {
    let left = (sector_count() * SECTOR as u64).saturating_sub(offset);
    usize::try_from(left).map_or(wanted, |left| left.min(wanted))
}

/// Splits a byte offset into a sector and the position in it.
fn split(offset: u64) -> (u64, usize) {
    (offset / SECTOR as u64, (offset % SECTOR as u64) as usize)
}
