//! Disk of a virtual machine: VirtIO block device with the legacy PCI interface.

use alloc::boxed::Box;
use core::{
    ptr,
    sync::atomic::{Ordering, fence},
};

use super::pci;
use crate::{
    arch::x86_64::port,
    memory::paging::virt_to_phys,
    sched::{self, Event},
    sync::mutex::{Mutex, Rank},
};

const VENDOR: u16 = 0x1af4;
const LEGACY_DEVICE: u16 = 0x1001;

const READ: u32 = 0;
const WRITE: u32 = 1;
const STATUS_OK: u8 = 0;

const ACKNOWLEDGE: u8 = 1;
const DRIVER: u8 = 2;
const DRIVER_OK: u8 = 4;

// Registers.
const DRIVER_FEATURES: u16 = 0x04;
const QUEUE_ADDRESS: u16 = 0x08;
const QUEUE_SIZE: u16 = 0x0c;
const QUEUE_SELECT: u16 = 0x0e;
const QUEUE_NOTIFY: u16 = 0x10;
const DEVICE_STATUS: u16 = 0x12;
const CAPACITY: u16 = 0x14;
/// Only while the device sends messages: which one is for the selected queue.
const QUEUE_MESSAGE: u16 = 0x16;

const HAS_NEXT: u16 = 1;
/// The device writes to this buffer, and the driver reads it.
const DEVICE_WRITES: u16 = 2;
/// The driver looks at the queue itself.
const NO_INTERRUPT: u16 = 1;

const PAGE: usize = 4096;
const SECTOR: usize = 512;
/// Sectors that one request moves at most.
const MAX_SECTORS: usize = 128;
/// The largest queue has 256 entries. Its parts are at most 4 KiB of descriptors, two
/// pages with the ring of the driver, and one with that of the device.
const MAX_QUEUE: u16 = 256;
const QUEUE_BYTES: usize = 4 * PAGE;
/// Far longer than a working disk needs.
const TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum BlockError {
    NotReady,
    IoError,
}

/// Everything that the device reads or writes. The kernel heap, where this is, is
/// contiguous in physical memory.
#[repr(C, align(4096))]
struct Shared {
    queue: [u8; QUEUE_BYTES],
    data: [u8; MAX_SECTORS * SECTOR],
    request: Request,
    status: u8,
}

#[repr(C)]
struct Request {
    kind: u32,
    reserved: u32,
    sector: u64,
}

struct Disk {
    io: u16,
    queue_size: u16,
    /// How many requests the device has answered, modulo 2^16.
    answered: u16,
    sectors: u64,
    shared: Box<Shared>,
    has_interrupts: bool,
    /// The device did not answer. It could still change the shared memory at any time.
    is_lost: bool,
}

static DISK: Mutex<Option<Disk>> = Mutex::new(Rank::DiskDriver, None);

pub fn init() {
    let disk = Disk::probe();
    if let Some(disk) = &disk {
        crate::println!(
            "VirtIO disk at I/O port {:#x}: {} MiB, {}.",
            disk.io,
            disk.sectors / 2048,
            super::interrupt_name(disk.has_interrupts)
        );
    }
    *DISK.lock() = disk;
}

pub fn is_present() -> bool {
    DISK.lock().is_some()
}

pub fn sector_count() -> u64 {
    DISK.lock().as_ref().map_or(0, |disk| disk.sectors)
}

pub fn read_sectors(sector: u64, count: u32, output: &mut [u8]) -> Result<(), BlockError> {
    let mut guard = DISK.lock();
    let disk = guard.as_mut().ok_or(BlockError::NotReady)?;
    disk.check(sector, count, output.len())?;
    let output = &mut output[..count as usize * SECTOR];
    for (index, chunk) in output.chunks_mut(MAX_SECTORS * SECTOR).enumerate() {
        disk.request(READ, sector + (index * MAX_SECTORS) as u64, chunk.len())?;
        chunk.copy_from_slice(&disk.shared.data[..chunk.len()]);
    }
    Ok(())
}

pub fn write_sectors(sector: u64, count: u32, input: &[u8]) -> Result<(), BlockError> {
    let mut guard = DISK.lock();
    let disk = guard.as_mut().ok_or(BlockError::NotReady)?;
    disk.check(sector, count, input.len())?;
    let input = &input[..count as usize * SECTOR];
    for (index, chunk) in input.chunks(MAX_SECTORS * SECTOR).enumerate() {
        disk.shared.data[..chunk.len()].copy_from_slice(chunk);
        disk.request(WRITE, sector + (index * MAX_SECTORS) as u64, chunk.len())?;
    }
    Ok(())
}

impl Disk {
    fn probe() -> Option<Self> {
        let device = pci::find_device(VENDOR, LEGACY_DEVICE)?;
        if device.bar0 & 1 == 0 {
            return None;
        }
        pci::enable_bus_master(&device);
        let io = (device.bar0 & !0x3) as u16;
        // SAFETY: the ports belong to this device.
        let (queue_size, sectors) = unsafe {
            port::outb(io + DEVICE_STATUS, 0);
            port::outb(io + DEVICE_STATUS, ACKNOWLEDGE);
            port::outb(io + DEVICE_STATUS, ACKNOWLEDGE | DRIVER);
            port::outl(io + DRIVER_FEATURES, 0);
            port::outw(io + QUEUE_SELECT, 0);
            let sectors =
                u64::from(port::inl(io + CAPACITY)) | u64::from(port::inl(io + CAPACITY + 4)) << 32;
            (port::inw(io + QUEUE_SIZE), sectors)
        };
        if !(3..=MAX_QUEUE).contains(&queue_size) || !queue_size.is_power_of_two() {
            crate::println!("VirtIO disk: queue size {} not supported.", queue_size);
            return None;
        }
        // SAFETY: zeros are valid for all its fields.
        let shared = unsafe { Box::<Shared>::new_zeroed().assume_init() };
        // This moves `CAPACITY`, which nobody needs any more.
        let has_interrupts = device.enable_messages(|| sched::notify(Event::Disk))
            // SAFETY: the port belongs to this device.
            && unsafe {
                port::outw(io + QUEUE_MESSAGE, 0);
                port::inw(io + QUEUE_MESSAGE) == 0
            };
        let mut disk = Self {
            io,
            queue_size,
            answered: 0,
            sectors,
            shared,
            has_interrupts,
            is_lost: false,
        };
        if !has_interrupts {
            disk.put(disk.driver_ring(), NO_INTERRUPT);
        }
        let queue = virt_to_phys(disk.shared.queue.as_ptr() as usize);
        // SAFETY: the queue stays where it is, because the disk is never dropped after
        // this, or the device is reset before.
        unsafe {
            port::outl(io + QUEUE_ADDRESS, (queue / PAGE) as u32);
            port::outb(io + DEVICE_STATUS, ACKNOWLEDGE | DRIVER | DRIVER_OK);
        }
        if disk.request(READ, 0, SECTOR).is_err() {
            crate::println!("VirtIO disk: the first read failed.");
            // SAFETY: as above. This makes the device forget the queue.
            unsafe { port::outb(io + DEVICE_STATUS, 0) };
            return None;
        }
        Some(disk)
    }

    fn check(&self, sector: u64, count: u32, buffer: usize) -> Result<(), BlockError> {
        let end = sector.checked_add(count.into());
        if buffer < count as usize * SECTOR || end.is_none_or(|end| end > self.sectors) {
            return Err(BlockError::IoError);
        }
        Ok(())
    }

    /// Moves `bytes` between the disk and `shared.data`.
    fn request(&mut self, kind: u32, sector: u64, bytes: usize) -> Result<(), BlockError> {
        if self.is_lost {
            return Err(BlockError::IoError);
        }
        self.shared.request = Request {
            kind,
            reserved: 0,
            sector,
        };
        // SAFETY: a valid place for one byte.
        unsafe { (&raw mut self.shared.status).write_volatile(!STATUS_OK) };
        let address = |field: *const u8| virt_to_phys(field as usize) as u64;
        let request = address((&raw const self.shared.request).cast());
        let data = address((&raw const self.shared.data).cast());
        let status = address(&raw const self.shared.status);
        let data_flags = if kind == READ {
            HAS_NEXT | DEVICE_WRITES
        } else {
            HAS_NEXT
        };
        self.describe(0, request, size_of::<Request>(), HAS_NEXT);
        self.describe(1, data, bytes, data_flags);
        self.describe(2, status, 1, DEVICE_WRITES);

        // The ring of the driver: flags, how many requests there were, and the first
        // descriptor of each.
        let ring = self.driver_ring();
        let slot = usize::from(self.answered % self.queue_size);
        self.put(ring + 4 + slot * 2, 0u16);
        // The device may look at the request as soon as it sees the new count.
        fence(Ordering::SeqCst);
        self.put(ring + 2, self.answered.wrapping_add(1));
        fence(Ordering::SeqCst);
        // SAFETY: the port belongs to this device.
        unsafe { port::outw(self.io + QUEUE_NOTIFY, 0) };

        let answers = self.device_ring() + 2;
        let is_done = || self.get::<u16>(answers) != self.answered;
        if !sched::wait_for_disk(TIMEOUT_MS, self.has_interrupts, is_done) {
            crate::println!("VirtIO disk: no answer for sector {}.", sector);
            self.is_lost = true;
            return Err(BlockError::IoError);
        }
        fence(Ordering::SeqCst);
        self.answered = self.answered.wrapping_add(1);
        // SAFETY: a valid place, which the device has written.
        let status = unsafe { (&raw const self.shared.status).read_volatile() };
        if status != STATUS_OK {
            crate::println!("VirtIO disk: error {} at sector {}.", status, sector);
            return Err(BlockError::IoError);
        }
        Ok(())
    }

    /// Fills descriptor `index`. The next one follows, if there is one.
    fn describe(&mut self, index: usize, address: u64, bytes: usize, flags: u16) {
        let at = index * 16;
        self.put(at, address);
        self.put(at + 8, bytes as u32);
        self.put(at + 12, flags);
        self.put(at + 14, index as u16 + 1);
    }

    fn driver_ring(&self) -> usize {
        usize::from(self.queue_size) * 16
    }

    fn device_ring(&self) -> usize {
        (self.driver_ring() + 6 + usize::from(self.queue_size) * 2).next_multiple_of(PAGE)
    }

    fn put<T: Copy>(&mut self, at: usize, value: T) {
        let place = self.shared.queue[at..at + size_of::<T>()].as_mut_ptr();
        // SAFETY: the range was checked, and `at` is a multiple of the size.
        unsafe { ptr::write_volatile(place.cast(), value) };
    }

    fn get<T: Copy>(&self, at: usize) -> T {
        let place = self.shared.queue[at..at + size_of::<T>()].as_ptr();
        // SAFETY: the range was checked, and `at` is a multiple of the size. Only used
        // for integers.
        unsafe { ptr::read_volatile(place.cast()) }
    }
}
