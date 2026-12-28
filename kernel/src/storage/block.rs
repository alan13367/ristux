//! The disks of the computer, whatever drives them.

use alloc::{
    boxed::Box,
    collections::btree_map::{BTreeMap, Entry},
    format,
    string::String,
    sync::Arc,
    vec,
    vec::Vec,
};
use core::{
    iter,
    ops::Range,
    slice,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use super::{
    cache::Cache,
    packed::{self, Packed},
    partitions,
};
use crate::{
    fs::node::BlockDevice,
    memory::{page::Page, paging::phys_to_virt},
    multiboot::BootInfo,
    sync::{
        mutex::{Mutex, Rank},
        spinlock::SpinLock,
    },
};

pub const SECTOR: usize = 512;
/// Bytes written to the disk at a time by `write_bytes`.
const MAX_TRANSFER: usize = 64 * 1024;

/// Also those that were unplugged, as long as something still uses them.
static DISKS: SpinLock<Vec<Arc<Disk>>> = SpinLock::new(Vec::new());
static NEXT_INDEX: AtomicUsize = AtomicUsize::new(0);

/// How many sectors were read from all disks, and written to them.
static SECTORS_READ: AtomicU64 = AtomicU64::new(0);
static SECTORS_WRITTEN: AtomicU64 = AtomicU64::new(0);

fn count(counter: &AtomicU64, bytes: &[u8]) {
    counter.fetch_add((bytes.len() / SECTOR) as u64, Ordering::Relaxed);
}

pub fn moved_sectors() -> (u64, u64) {
    let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
    (get(&SECTORS_READ), get(&SECTORS_WRITTEN))
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BlockError {
    IoError,
    /// The user has to allow writing first.
    ReadOnly,
}

/// What a driver does for one disk. The caller has checked that the sectors exist, and that
/// the buffer has a whole number of them.
pub trait Driver: Send {
    fn read(&mut self, sector: u64, output: &mut [u8]) -> Result<(), BlockError>;

    /// `input` is kernel memory.
    fn write(&mut self, sector: u64, input: &[u8]) -> Result<(), BlockError>;

    /// Returns once all earlier writes would survive a power cut.
    fn flush(&mut self) -> Result<(), BlockError>;

    /// Prepares the disk for losing its power. Nothing uses it after this.
    fn stop(&mut self) {}
}

#[derive(Clone, Copy, PartialEq)]
pub enum Bus {
    Memory,
    VirtIo,
    Sata,
    Nvme {
        controller: u32,
        namespace: u32,
    },
    Usb,
    /// An SD card or eMMC.
    Card,
    /// A view of another disk, see `encrypted`.
    Mapped,
}

impl Bus {
    pub fn text(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::VirtIo => "virtio",
            Self::Sata => "sata",
            Self::Nvme { .. } => "nvme",
            Self::Usb => "usb",
            Self::Card => "mmc",
            Self::Mapped => "mapped",
        }
    }
}

/// A disk that a driver has found.
pub struct Found {
    pub bus: Bus,
    pub sectors: u64,
    /// The name of the product, if it says so.
    pub model: String,
    /// The answer to the ATA command IDENTIFY DEVICE.
    pub identity: Option<Box<[u8; SECTOR]>>,
    pub driver: Box<dyn Driver>,
}

pub struct Disk {
    /// No other disk ever gets the same one.
    pub index: usize,
    /// Without `/dev/`, for example `sda`.
    pub name: String,
    /// The major number, and the minor one of the whole disk.
    number: (u32, u32),
    pub bus: Bus,
    pub sectors: u64,
    pub model: String,
    pub identity: Option<Box<[u8; SECTOR]>>,
    is_read_only: AtomicBool,
    is_gone: AtomicBool,
    /// Held for a whole transfer, so that the cache always matches the disk.
    work: Mutex<Work>,
}

struct Work {
    driver: Box<dyn Driver>,
    /// None for a disk in memory.
    cache: Option<Cache>,
}

/// Gives a disk its name. The name is also what is returned.
pub fn add(found: Found) -> String {
    let is_live = is_live();
    let mut disks = DISKS.lock();
    disks.retain(|disk| !disk.is_gone() || Arc::strong_count(disk) > 1);
    let name_for = |place: u32| match found.bus {
        Bus::Memory => (format!("ram{place}"), (1, place)),
        Bus::VirtIo => (format!("vd{}", letters(place)), (254, place * 16)),
        Bus::Sata | Bus::Usb => (format!("sd{}", letters(place)), (8, place * 16)),
        Bus::Card => (format!("mmcblk{place}"), (179, place * 16)),
        Bus::Mapped => (format!("dm-{place}"), (252, place)),
        Bus::Nvme {
            controller,
            namespace,
        } => (format!("nvme{controller}n{namespace}"), (259, place * 16)),
    };
    // The first place whose number is free.
    let is_free = |number| disks.iter().all(|disk| disk.number != number);
    let mut places = (0..).map(name_for);
    let (name, number) = places
        .find(|(_, number)| is_free(*number))
        .expect("there are always more names");
    crate::println!(
        "Disk /dev/{}: {}, {} MiB.",
        name,
        if found.model.is_empty() {
            found.bus.text()
        } else {
            &found.model
        },
        found.sectors / 2048
    );
    let index = NEXT_INDEX.fetch_add(1, Ordering::Relaxed);
    let cache = (found.bus != Bus::Memory).then(Cache::new);
    disks.push(Arc::new(Disk {
        index,
        name: name.clone(),
        number,
        bus: found.bus,
        sectors: found.sectors,
        model: found.model,
        identity: found.identity,
        // One that comes later is not for a system in memory either.
        is_read_only: AtomicBool::new(is_live),
        is_gone: AtomicBool::new(false),
        work: Mutex::new(
            match found.bus {
                Bus::Mapped => Rank::MappedDisk,
                _ => Rank::DiskCache,
            },
            Work {
                driver: found.driver,
                cache,
            },
        ),
    }));
    name
}

/// The letters of a disk: `a` to `z`, then `aa` and so on.
fn letters(place: u32) -> String {
    let last = char::from(b'a' + (place % 26) as u8);
    match place / 26 {
        0 => String::from(last),
        more => format!("{}{last}", letters(more - 1)),
    }
}

/// Forgets a disk that was unplugged. What still uses it gets errors from its driver.
pub fn remove(name: &str) {
    for disk in all() {
        if disk.name == name {
            disk.is_gone.store(true, Ordering::Relaxed);
            crate::println!("Disk /dev/{} removed.", name);
            super::encrypted::forget_above(disk.index);
        }
    }
}

/// Says whether programs may write to a disk.
pub fn set_read_only(name: &str, is_read_only: bool) {
    for disk in all() {
        if disk.name == name {
            disk.set_read_only(is_read_only);
        }
    }
}

pub fn all() -> Vec<Arc<Disk>> {
    let disks = DISKS.lock();
    disks
        .iter()
        .filter(|disk| !disk.is_gone())
        .cloned()
        .collect()
}

pub fn get(index: usize) -> Option<Arc<Disk>> {
    all().into_iter().find(|disk| disk.index == index)
}

/// The disk that the system is on if nobody says which one: that in memory, or the first one.
pub fn first() -> Option<Arc<Disk>> {
    let disks = all();
    let memory = disks.iter().find(|disk| disk.bus == Bus::Memory);
    let disks: Vec<_> = disks
        .iter()
        .filter(|disk| disk.bus != Bus::Mapped)
        .collect();
    memory.or(disks.first().copied()).cloned()
}

/// Whether the system runs from an image in memory.
pub fn is_live() -> bool {
    first().is_some_and(|disk| disk.bus == Bus::Memory)
}

/// Uses the image in the boot module `rootdisk`, if there is one. A system started from it
/// must not touch the disks of the computer, so that nobody can write to them by accident.
pub fn init(boot_info: &BootInfo) {
    let module = boot_info
        .modules()
        .find(|module| module.command_line.split_whitespace().next() == Some("rootdisk"));
    if let Some(module) = module {
        for disk in all() {
            disk.set_read_only(true);
        }
        // SAFETY: the frame allocator keeps the memory of modules reserved, it stays mapped, and
        // nobody changes it.
        let data = unsafe {
            slice::from_raw_parts(
                phys_to_virt(module.start as usize) as *const u8,
                module.size(),
            )
        };
        let Some((image, size)) = Image::new(data) else {
            // Never go on with a disk of the computer instead.
            panic!("the image of the system is damaged: write the stick or disc again");
        };
        let sectors = size / SECTOR as u64;
        let add_memory = |model: &str, driver| {
            add(Found {
                bus: Bus::Memory,
                sectors,
                model: model.into(),
                identity: None,
                driver,
            });
        };
        add_memory(
            "Running system",
            Box::new(MemoryDisk {
                image: image.clone(),
                sectors,
                changes: BTreeMap::new(),
            }),
        );
        // As it was made, so that it can be installed at any time.
        add_memory("System to install", Box::new(image));
    }
    if first().is_none() {
        crate::println!("No disk was found.");
    }
}

/// The disk image that the boot loader has put into memory.
#[derive(Clone)]
enum Image {
    Plain(&'static [u8]),
    Packed(Unpacker),
}

impl Image {
    /// Also returns how many bytes the image has, or nothing if it is damaged.
    fn new(data: &'static [u8]) -> Option<(Self, u64)> {
        if !packed::is_packed(data) {
            return Some((Self::Plain(data), data.len() as u64));
        }
        let image = Packed::new(data).ok()?;
        let unpacker = Unpacker {
            image,
            blocks: Vec::new(),
        };
        Some((Self::Packed(unpacker), image.size))
    }
}

/// How many unpacked blocks are kept. The cache above has what programs read again.
const KEPT_BLOCKS: usize = 32;

/// Unpacks the parts of an image that are read.
#[derive(Clone)]
struct Unpacker {
    image: Packed<'static>,
    /// The last ones with their numbers. That which was used last is at the end.
    blocks: Vec<(usize, Box<[u8; packed::BLOCK]>)>,
}

impl Unpacker {
    fn block(&mut self, number: usize) -> Result<&[u8; packed::BLOCK], BlockError> {
        let known = self.blocks.iter().position(|(known, _)| *known == number);
        if let Some(place) = known {
            self.blocks[place..].rotate_left(1);
        } else {
            let mut block = if self.blocks.len() < KEPT_BLOCKS {
                let mut new = Vec::new();
                new.try_reserve_exact(packed::BLOCK)
                    .map_err(|_| BlockError::IoError)?;
                new.resize(packed::BLOCK, 0);
                let new = new.into_boxed_slice().try_into();
                new.map_err(|_| BlockError::IoError)?
            } else {
                self.blocks.remove(0).1
            };
            if self.image.read(number, &mut block).is_err() {
                crate::println!("Block {} of the image of the system is damaged.", number);
                return Err(BlockError::IoError);
            }
            self.blocks.push((number, block));
        }
        let (_, block) = self.blocks.last().ok_or(BlockError::IoError)?;
        Ok(block)
    }
}

impl Driver for Image {
    fn read(&mut self, sector: u64, output: &mut [u8]) -> Result<(), BlockError> {
        let mut at = sector as usize * SECTOR;
        match self {
            Self::Plain(data) => output.copy_from_slice(&data[at..at + output.len()]),
            Self::Packed(unpacker) => {
                let mut output = output;
                while !output.is_empty() {
                    let block = unpacker.block(at / packed::BLOCK)?;
                    let rest = &block[at % packed::BLOCK..];
                    let count = rest.len().min(output.len());
                    let (now, later) = output.split_at_mut(count);
                    now.copy_from_slice(&rest[..count]);
                    output = later;
                    at += count;
                }
            }
        }
        Ok(())
    }

    fn write(&mut self, _sector: u64, _input: &[u8]) -> Result<(), BlockError> {
        Err(BlockError::ReadOnly)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}

/// How much of the image is replaced at a time, like the blocks of the file system.
const PIECE_SECTORS: u64 = 8;
type Piece = [u8; PIECE_SECTORS as usize * SECTOR];

/// An image with changes, which are lost at power-off.
struct MemoryDisk {
    image: Image,
    sectors: u64,
    changes: BTreeMap<u64, Changed>,
}

/// A piece of the image that was written.
enum Changed {
    Page(Page),
    /// From the memory of the kernel, when all other is used. Losing a change would break the
    /// file system.
    Reserve(Box<Piece>),
}

impl Changed {
    fn new() -> Result<Self, BlockError> {
        if let Ok(page) = Page::new() {
            return Ok(Self::Page(page));
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size_of::<Piece>())
            .map_err(|_| BlockError::IoError)?;
        bytes.resize(size_of::<Piece>(), 0);
        let bytes = bytes.into_boxed_slice().try_into();
        bytes.map(Self::Reserve).map_err(|_| BlockError::IoError)
    }

    fn read(&self, offset: usize, output: &mut [u8]) {
        match self {
            Self::Page(page) => page.read(offset, output),
            Self::Reserve(bytes) => {
                output.copy_from_slice(&bytes[offset..offset + output.len()]);
            }
        }
    }

    fn write(&mut self, offset: usize, input: &[u8]) {
        match self {
            Self::Page(page) => page.write(offset, input),
            Self::Reserve(bytes) => bytes[offset..offset + input.len()].copy_from_slice(input),
        }
    }
}

/// The pieces that some sectors are in: their numbers, where the sectors start in them, and which
/// bytes of the whole these are.
fn pieces(sector: u64, bytes: usize) -> impl Iterator<Item = (u64, usize, Range<usize>)> {
    let mut done = 0;
    iter::from_fn(move || {
        let (piece, skip) = {
            let at = sector + (done / SECTOR) as u64;
            (at / PIECE_SECTORS, (at % PIECE_SECTORS) as usize * SECTOR)
        };
        let part = done..bytes.min(done + size_of::<Piece>() - skip);
        done = part.end;
        (!part.is_empty()).then_some((piece, skip, part))
    })
}

impl Driver for MemoryDisk {
    fn read(&mut self, sector: u64, output: &mut [u8]) -> Result<(), BlockError> {
        for (piece, skip, part) in pieces(sector, output.len()) {
            let output = &mut output[part];
            match self.changes.get(&piece) {
                Some(changed) => changed.read(skip, output),
                None => {
                    let first = piece * PIECE_SECTORS + (skip / SECTOR) as u64;
                    self.image.read(first, output)?;
                }
            }
        }
        Ok(())
    }

    fn write(&mut self, sector: u64, input: &[u8]) -> Result<(), BlockError> {
        for (piece, skip, part) in pieces(sector, input.len()) {
            let changed = match self.changes.entry(piece) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    // Programs can write more than there is memory.
                    let mut changed = Changed::new()?;
                    if part.len() < size_of::<Piece>() {
                        // The image can end in the middle of the last piece.
                        let first = piece * PIECE_SECTORS;
                        for at in 0..PIECE_SECTORS.min(self.sectors.saturating_sub(first)) {
                            let mut old = [0; SECTOR];
                            self.image.read(first + at, &mut old)?;
                            changed.write(at as usize * SECTOR, &old);
                        }
                    }
                    entry.insert(changed)
                }
            };
            changed.write(skip, &input[part]);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}

impl Disk {
    /// The device number of a partition, or with 0 that of the whole disk.
    pub fn number(&self, partition: u32) -> (u32, u32) {
        (self.number.0, self.number.1 + partition)
    }

    /// The name of a partition. A name that ends with a digit gets a `p` between the two.
    pub fn partition_name(&self, partition: u32) -> String {
        match self.name.ends_with(|end: char| end.is_ascii_digit()) {
            true => format!("{}p{partition}", self.name),
            false => format!("{}{partition}", self.name),
        }
    }

    fn is_gone(&self) -> bool {
        self.is_gone.load(Ordering::Relaxed)
    }

    /// Whether it is an image that came with the kernel.
    pub fn is_in_memory(&self) -> bool {
        self.bus == Bus::Memory
    }

    pub fn is_read_only(&self) -> bool {
        self.is_read_only.load(Ordering::Relaxed)
    }

    pub fn set_read_only(&self, is_read_only: bool) {
        self.is_read_only.store(is_read_only, Ordering::Relaxed);
    }

    fn check(&self, sector: u64, bytes: usize) -> Result<(), BlockError> {
        let end = sector.checked_add((bytes / SECTOR) as u64);
        match bytes % SECTOR == 0 && end.is_some_and(|end| end <= self.sectors) {
            true => Ok(()),
            false => Err(BlockError::IoError),
        }
    }

    /// Reads as many sectors as fit into `output`.
    pub fn read_sectors(&self, sector: u64, output: &mut [u8]) -> Result<(), BlockError> {
        self.check(sector, output.len())?;
        let mut work = self.work.lock();
        let Work { driver, cache } = &mut *work;
        match cache {
            Some(cache) => cache.read(sector, output, self.sectors, |sector, output| {
                count(&SECTORS_READ, output);
                driver.read(sector, output)
            }),
            None => {
                count(&SECTORS_READ, output);
                driver.read(sector, output)
            }
        }
    }

    /// `input` must be kernel memory.
    pub fn write_sectors(&self, sector: u64, input: &[u8]) -> Result<(), BlockError> {
        self.check(sector, input.len())?;
        if self.is_read_only() {
            return Err(BlockError::ReadOnly);
        }
        let mut work = self.work.lock();
        count(&SECTORS_WRITTEN, input);
        let result = work.driver.write(sector, input);
        if let Some(cache) = &mut work.cache {
            match result {
                Ok(()) => cache.wrote(sector, input),
                Err(_) => cache.discard(sector, input.len() / SECTOR),
            }
        }
        result
    }

    /// Reads without keeping anything in memory, because the caller does that.
    pub fn read_directly(&self, sector: u64, output: &mut [u8]) -> Result<(), BlockError> {
        self.check(sector, output.len())?;
        count(&SECTORS_READ, output);
        self.work.lock().driver.read(sector, output)
    }

    /// Writes like `write_sectors`, but does not keep it either.
    pub fn write_directly(&self, sector: u64, input: &[u8]) -> Result<(), BlockError> {
        self.check(sector, input.len())?;
        if self.is_read_only() {
            return Err(BlockError::ReadOnly);
        }
        let mut work = self.work.lock();
        if let Some(cache) = &mut work.cache {
            cache.discard(sector, input.len() / SECTOR);
        }
        count(&SECTORS_WRITTEN, input);
        work.driver.write(sector, input)
    }

    pub fn flush(&self) -> Result<(), BlockError> {
        self.work.lock().driver.flush()
    }

    /// Reads up to the end of the disk, and returns the number of bytes.
    pub fn read_bytes(&self, offset: u64, output: &mut [u8]) -> Result<usize, BlockError> {
        let count = self.bytes_until_end(offset, output.len());
        let mut done = 0;
        while done < count {
            let (sector, skip) = split(offset + done as u64);
            let rest = &mut output[done..count];
            if skip == 0 && rest.len() >= SECTOR {
                let bytes = rest.len() / SECTOR * SECTOR;
                self.read_sectors(sector, &mut rest[..bytes])?;
                done += bytes;
            } else {
                let mut bounce = [0; SECTOR];
                self.read_sectors(sector, &mut bounce)?;
                let part = rest.len().min(SECTOR - skip);
                rest[..part].copy_from_slice(&bounce[skip..skip + part]);
                done += part;
            }
        }
        Ok(count)
    }

    /// Writes up to the end of the disk, and returns the number of bytes.
    pub fn write_bytes(&self, offset: u64, input: &[u8]) -> Result<usize, BlockError> {
        let count = self.bytes_until_end(offset, input.len());
        // `input` may be user memory, which a disk controller cannot find.
        let mut bounce = vec![0; count.next_multiple_of(SECTOR).min(MAX_TRANSFER)];
        let mut done = 0;
        while done < count {
            let (sector, skip) = split(offset + done as u64);
            let rest = &input[done..count];
            let part = if skip == 0 && rest.len() >= SECTOR {
                (rest.len() / SECTOR * SECTOR).min(bounce.len())
            } else {
                self.read_sectors(sector, &mut bounce[..SECTOR])?;
                rest.len().min(SECTOR - skip)
            };
            bounce[skip..skip + part].copy_from_slice(&rest[..part]);
            let bytes = (skip + part).next_multiple_of(SECTOR);
            self.write_sectors(sector, &bounce[..bytes])?;
            done += part;
        }
        Ok(count)
    }

    fn bytes_until_end(&self, offset: u64, wanted: usize) -> usize {
        let left = (self.sectors * SECTOR as u64).saturating_sub(offset);
        usize::try_from(left).map_or(wanted, |left| left.min(wanted))
    }
}

/// Splits a byte offset into a sector and the position in it.
fn split(offset: u64) -> (u64, usize) {
    (offset / SECTOR as u64, (offset % SECTOR as u64) as usize)
}

/// The names of all disks and of their partitions.
pub fn devices() -> Vec<(String, BlockDevice)> {
    let mut found = Vec::new();
    for disk in all() {
        found.push((disk.name.clone(), BlockDevice::whole(&disk)));
        if disk.bus == Bus::Mapped {
            continue;
        }
        for partition in partitions::read(&disk) {
            let name = disk.partition_name(partition.number);
            found.push((name, BlockDevice::partition(&disk, &partition)));
        }
    }
    found
}

/// The computer is about to stop.
pub fn stop_all() {
    for disk in all() {
        disk.work.lock().driver.stop();
    }
}

/// Makes all disks save what they still keep in their own memory.
pub fn flush_all() -> Result<(), BlockError> {
    let results: Vec<_> = all().iter().map(|disk| disk.flush()).collect();
    results.into_iter().collect()
}
