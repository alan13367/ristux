//! Disks whose sectors are encrypted: a view of a part of another disk, as `dm-crypt` has on Linux.
//!
//! The kernel only knows the key of the data. Passwords, and how the key is kept on the disk
//! (LUKS), are the business of `cryptsetup`, `unlock`, and the setup.

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::fmt::Write;

use super::block::{self, BlockError, Bus, Disk, Driver, Found, SECTOR};
use crate::{
    arch::x86_64::aes::{KEY_BYTES, Keys},
    fs::node::BlockDevice,
    sync::spinlock::SpinLock,
};

/// As much is written at once.
const BUFFER: usize = 128 * 1024;
/// What a unit of the encryption can have, in sectors.
const UNITS: [u64; 2] = [1, 8];
pub const LONGEST_NAME: usize = 64;

struct Mapping {
    /// The name of the disk that programs see, such as `dm-0`.
    disk: String,
    /// What the user calls it.
    name: String,
    below: BlockDevice,
    below_name: String,
    start: u64,
    sectors: u64,
    unit: u64,
}

static MAPPINGS: SpinLock<Vec<Mapping>> = SpinLock::new(Vec::new());

#[derive(Debug, Eq, PartialEq)]
pub enum MappingError {
    /// The processor has no instructions for it.
    NoInstructions,
    /// The numbers do not fit the disk, or each other.
    Invalid,
    NameTaken,
    NotFound,
    OutOfMemory,
}

struct Encrypted {
    below: Arc<Disk>,
    /// The first sector of the data on the disk below.
    start: u64,
    /// Sectors that are encrypted together.
    unit: u64,
    keys: Keys,
    buffer: Box<[u8]>,
}

impl Encrypted {
    /// Decrypts whole units, which begin at a sector.
    fn decrypt(&self, sector: u64, data: &mut [u8]) {
        let bytes = self.unit as usize * SECTOR;
        for (index, unit) in data.chunks_exact_mut(bytes).enumerate() {
            self.keys.decrypt(sector + index as u64 * self.unit, unit);
        }
    }

    /// The part of a transfer that the buffer can take at once: the first unit, how many bytes of
    /// units, and where the first byte of the transfer is in them.
    fn part(&self, sector: u64, bytes: usize) -> (u64, usize, usize) {
        let first = sector / self.unit * self.unit;
        let skip = (sector - first) as usize * SECTOR;
        let whole = (skip + bytes)
            .next_multiple_of(self.unit as usize * SECTOR)
            .min(self.buffer.len());
        (first, whole, skip)
    }
}

impl Driver for Encrypted {
    fn read(&mut self, sector: u64, output: &mut [u8]) -> Result<(), BlockError> {
        let bytes = self.unit as usize * SECTOR;
        if sector.is_multiple_of(self.unit) && output.len().is_multiple_of(bytes) {
            self.below.read_directly(self.start + sector, output)?;
            self.decrypt(sector, output);
            return Ok(());
        }
        let mut done = 0;
        while done < output.len() {
            let sector = sector + (done / SECTOR) as u64;
            let (first, whole, skip) = self.part(sector, output.len() - done);
            self.below
                .read_directly(self.start + first, &mut self.buffer[..whole])?;
            let mut buffer = core::mem::take(&mut self.buffer);
            self.decrypt(first, &mut buffer[..whole]);
            let count = (whole - skip).min(output.len() - done);
            output[done..done + count].copy_from_slice(&buffer[skip..skip + count]);
            self.buffer = buffer;
            done += count;
        }
        Ok(())
    }

    fn write(&mut self, sector: u64, input: &[u8]) -> Result<(), BlockError> {
        let bytes = self.unit as usize * SECTOR;
        let mut done = 0;
        while done < input.len() {
            let sector = sector + (done / SECTOR) as u64;
            let (first, whole, skip) = self.part(sector, input.len() - done);
            let count = (whole - skip).min(input.len() - done);
            let mut buffer = core::mem::take(&mut self.buffer);
            // Units that are only written in part keep the rest.
            let mut edges = [None; 2];
            if skip > 0 {
                edges[0] = Some(0);
            }
            if skip + count < whole {
                edges[1] = Some(whole - bytes).filter(|last| edges[0] != Some(*last));
            }
            let mut result = Ok(());
            for place in edges.into_iter().flatten() {
                let number = first + (place / SECTOR) as u64;
                let unit = &mut buffer[place..place + bytes];
                result = result.and(self.below.read_directly(self.start + number, unit));
                self.keys.decrypt(number, unit);
            }
            if result.is_ok() {
                buffer[skip..skip + count].copy_from_slice(&input[done..done + count]);
                for (index, unit) in buffer[..whole].chunks_exact_mut(bytes).enumerate() {
                    self.keys.encrypt(first + index as u64 * self.unit, unit);
                }
                result = self
                    .below
                    .write_directly(self.start + first, &buffer[..whole]);
            }
            self.buffer = buffer;
            result?;
            done += count;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.below.flush()
    }
}

/// Makes a part of a device readable under a new name. `start` and `sectors` say which part;
/// without sectors, it is all that follows.
pub fn open(
    device: BlockDevice,
    start: u64,
    sectors: u64,
    unit: u64,
    key: &[u8; KEY_BYTES],
    name: &str,
) -> Result<String, MappingError> {
    let below = device.disk().map_err(|_| MappingError::NotFound)?;
    let left = device
        .sector_count
        .checked_sub(start)
        .ok_or(MappingError::Invalid)?;
    let sectors = if sectors == 0 { left } else { sectors };
    if !UNITS.contains(&unit) || sectors > left || sectors < unit || name.is_empty() {
        return Err(MappingError::Invalid);
    }
    let sectors = sectors / unit * unit;
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    if name.len() > LONGEST_NAME || !name.chars().all(is_plain) || name.starts_with('.') {
        return Err(MappingError::Invalid);
    }
    let keys = Keys::new(key).ok_or(MappingError::NoInstructions)?;
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(BUFFER)
        .map_err(|_| MappingError::OutOfMemory)?;
    buffer.resize(BUFFER, 0);
    let is_read_only = below.is_read_only();
    let below_name = match device.partition {
        0 => below.name.clone(),
        number => below.partition_name(number),
    };
    let mut mapping = Mapping {
        disk: String::new(),
        name: String::from(name),
        below: device,
        below_name,
        start: device.start_sector + start,
        sectors,
        unit,
    };
    if is_taken(name) {
        return Err(MappingError::NameTaken);
    }
    let disk = block::add(Found {
        bus: Bus::Mapped,
        sectors,
        model: String::from(name),
        identity: None,
        driver: Box::new(Encrypted {
            below,
            start: mapping.start,
            unit,
            keys,
            buffer: buffer.into_boxed_slice(),
        }),
    });
    // It is as its disk is, also in a live system, where new disks begin protected.
    block::set_read_only(&disk, is_read_only);
    mapping.disk = disk.clone();
    MAPPINGS.lock().push(mapping);
    crate::fs::refresh_block_devices();
    Ok(disk)
}

fn is_taken(name: &str) -> bool {
    let mappings = MAPPINGS.lock();
    mappings.iter().any(|mapping| mapping.name == name)
}

/// The device that belongs to a name, if there is one.
pub fn find(name: &str) -> Option<BlockDevice> {
    let disk = {
        let mappings = MAPPINGS.lock();
        let mapping = mappings.iter().find(|mapping| mapping.name == name)?;
        mapping.disk.clone()
    };
    let disks = block::all();
    let disk = disks.iter().find(|other| other.name == disk)?;
    Some(BlockDevice::whole(disk))
}

/// Forgets a view and its key. The caller has made sure that nobody uses it.
pub fn close(name: &str) -> Result<(), MappingError> {
    let mapping = {
        let mut mappings = MAPPINGS.lock();
        let place = mappings.iter().position(|mapping| mapping.name == name);
        mappings.remove(place.ok_or(MappingError::NotFound)?)
    };
    block::remove(&mapping.disk);
    crate::fs::refresh_block_devices();
    Ok(())
}

/// Whether a view uses something of this part of a disk, so that nobody else may.
pub fn uses(device: BlockDevice) -> bool {
    let end = device.start_sector.saturating_add(device.sector_count);
    let mappings = MAPPINGS.lock();
    mappings.iter().any(|mapping| {
        mapping.below.disk == device.disk
            && mapping.start < end
            && device.start_sector < mapping.start + mapping.sectors
    })
}

/// The views of a disk that has gone go, too.
pub fn forget_above(disk: usize) {
    let gone: Vec<Mapping> = {
        let mut mappings = MAPPINGS.lock();
        let (gone, left) = mappings
            .drain(..)
            .partition(|mapping| mapping.below.disk == disk);
        *mappings = left;
        gone
    };
    for mapping in gone {
        block::remove(&mapping.disk);
    }
}

/// The text of `/proc/mapped`: a line for each view, with its device, its name, the device below,
/// the first sector there, the number of sectors, and the size of a unit in bytes.
pub fn describe() -> String {
    let mut text = String::new();
    for mapping in MAPPINGS.lock().iter() {
        let _ = writeln!(
            text,
            "{} {} {} {} {} {}",
            mapping.disk,
            mapping.name,
            mapping.below_name,
            mapping.start - mapping.below.start_sector,
            mapping.sectors,
            mapping.unit * SECTOR as u64
        );
    }
    text
}
