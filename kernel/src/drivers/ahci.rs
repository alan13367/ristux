//! SATA disks on an AHCI controller. It does one command at a time.

use alloc::{boxed::Box, string::String};
use core::ptr;

use super::{pci, virtio_blk::BlockError};
use crate::{
    memory::paging::{self, DeviceMemory, virt_to_phys},
    sched::{self, Event},
    sync::{
        mutex::{Mutex, Rank},
        spinlock::SpinLock,
    },
};

const CLASS_AHCI: u32 = 0x01_06_01;
const REGISTERS_SIZE: usize = 0x1100;
const SECTOR: usize = 512;
/// Largest transfer in one command.
pub const MAX_SECTORS: usize = 128;

const GLOBAL_CONTROL: usize = 0x04;
const GLOBAL_INTERRUPT_STATUS: usize = 0x08;
const PORTS_IMPLEMENTED: usize = 0x0c;
const CAPABILITIES_2: usize = 0x24;
const HANDOFF: usize = 0x28;
const AHCI_ENABLE: u32 = 1 << 31;
const INTERRUPT_ENABLE: u32 = 1 << 1;
const HANDOFF_SUPPORTED: u32 = 1 << 0;
const HANDOFF_FIRMWARE_OWNS: u32 = 1 << 0;
const HANDOFF_SYSTEM_OWNS: u32 = 1 << 1;

const COMMAND_LIST: usize = 0x00;
const RECEIVED_FIS: usize = 0x08;
const INTERRUPT_STATUS: usize = 0x10;
const PORT_INTERRUPT_ENABLE: usize = 0x14;
const COMMAND: usize = 0x18;
const TASK_FILE: usize = 0x20;
const SIGNATURE: usize = 0x24;
const SATA_STATUS: usize = 0x28;
const SATA_ERROR: usize = 0x30;
const COMMAND_ISSUE: usize = 0x38;

const START: u32 = 1 << 0;
const FIS_RECEIVE: u32 = 1 << 4;
const FIS_RUNNING: u32 = 1 << 14;
const LIST_RUNNING: u32 = 1 << 15;
/// The disk has answered a command, in one of two ways.
const ANSWERS: u32 = 0b11;
/// Task file error, host bus errors and interface errors.
const ANY_ERROR: u32 = 0x7800_0000;
const BUSY_OR_REQUEST: u32 = 0x88;
const DEVICE_PRESENT: u32 = 3;
const SIGNATURE_DISK: u32 = 0x0000_0101;

const ATA_IDENTIFY: u8 = 0xec;
const ATA_READ: u8 = 0x25;
const ATA_WRITE: u8 = 0x35;
const ATA_FLUSH_CACHE: u8 = 0xea;
/// Saving a full cache can take the longest.
const COMMAND_TIMEOUT_MS: u64 = 30_000;

/// Memory shared with the controller. Zeroed heap memory is physically
/// contiguous and lies below 4 GiB, which every controller can address.
#[repr(C, align(1024))]
struct PortMemory {
    command_list: [u32; 256],
    received_fis: [u8; 256],
    table: CommandTable,
    data: [u8; MAX_SECTORS * SECTOR],
}

#[repr(C, align(128))]
struct CommandTable {
    command_fis: [u8; 64],
    atapi_command: [u8; 16],
    reserved: [u8; 48],
    /// One region: address low, address high, reserved, byte count minus one.
    region: [u32; 4],
}

/// What the interrupts of the port have said since the last command started. The lock also
/// keeps the interrupt of one command away from the next one.
struct Signals {
    /// Virtual addresses of the registers, or 0 without interrupts.
    global: usize,
    port: usize,
    status: u32,
}

static SIGNALS: SpinLock<Signals> = SpinLock::new(Signals {
    global: 0,
    port: 0,
    status: 0,
});

impl Signals {
    /// Takes over what the port reports.
    fn collect(&mut self, port: usize) {
        let status = read(port + INTERRUPT_STATUS);
        write(port + INTERRUPT_STATUS, status);
        self.status |= status;
    }
}

fn interrupt() {
    let mut signals = SIGNALS.lock();
    if signals.global != 0 {
        let port = signals.port;
        signals.collect(port);
        let ports = read(signals.global + GLOBAL_INTERRUPT_STATUS);
        write(signals.global + GLOBAL_INTERRUPT_STATUS, ports);
    }
    drop(signals);
    sched::notify(Event::Disk);
}

pub struct Disk {
    /// Virtual address of the port registers.
    port: usize,
    memory: Box<PortMemory>,
    sectors: u64,
    has_interrupts: bool,
    identity: [u8; SECTOR],
}

static DISK: Mutex<Option<Disk>> = Mutex::new(Rank::DiskDriver, None);

/// Uses the first SATA disk.
pub fn init() {
    let disk = pci::scan_all()
        .iter()
        .filter(|device| device.class == CLASS_AHCI)
        .find_map(probe);
    *DISK.lock() = disk;
}

pub fn is_present() -> bool {
    DISK.lock().is_some()
}

pub fn sector_count() -> u64 {
    DISK.lock().as_ref().map_or(0, |disk| disk.sectors)
}

pub fn identity() -> Option<[u8; SECTOR]> {
    DISK.lock().as_ref().map(|disk| disk.identity)
}

pub fn read_sectors(sector: u64, count: u32, output: &mut [u8]) -> Result<(), BlockError> {
    let mut guard = DISK.lock();
    let disk = guard.as_mut().ok_or(BlockError::NotReady)?;
    disk.check(sector, count, output.len())?;
    let output = &mut output[..count as usize * SECTOR];
    for (index, chunk) in output.chunks_mut(MAX_SECTORS * SECTOR).enumerate() {
        let first = sector + (index * MAX_SECTORS) as u64;
        disk.command(ATA_READ, first, chunk.len(), false)?;
        chunk.copy_from_slice(&disk.memory.data[..chunk.len()]);
    }
    Ok(())
}

pub fn write_sectors(sector: u64, count: u32, input: &[u8]) -> Result<(), BlockError> {
    let mut guard = DISK.lock();
    let disk = guard.as_mut().ok_or(BlockError::NotReady)?;
    disk.check(sector, count, input.len())?;
    let input = &input[..count as usize * SECTOR];
    for (index, chunk) in input.chunks(MAX_SECTORS * SECTOR).enumerate() {
        let first = sector + (index * MAX_SECTORS) as u64;
        disk.memory.data[..chunk.len()].copy_from_slice(chunk);
        disk.command(ATA_WRITE, first, chunk.len(), true)?;
    }
    Ok(())
}

/// Makes the disk save the writes that it still keeps in its own memory.
pub fn flush() -> Result<(), BlockError> {
    let mut guard = DISK.lock();
    let disk = guard.as_mut().ok_or(BlockError::NotReady)?;
    disk.command(ATA_FLUSH_CACHE, 0, 0, false)
}

fn probe(device: &pci::PciDevice) -> Option<Disk> {
    let physical = device.memory_bar(5)?;
    pci::enable_bus_master(device);
    let base = paging::map_device(physical, REGISTERS_SIZE, DeviceMemory::Uncached).ok()?;
    take_from_firmware(base);
    let control = read(base + GLOBAL_CONTROL);
    write(
        base + GLOBAL_CONTROL,
        (control | AHCI_ENABLE) & !INTERRUPT_ENABLE,
    );

    let ports = read(base + PORTS_IMPLEMENTED);
    let mut disk = (0..32)
        .filter(|port| ports & (1 << port) != 0)
        .find_map(|port| Disk::open(base + 0x100 + port * 0x80, port))?;
    if device.enable_messages(interrupt) {
        *SIGNALS.lock() = Signals {
            global: base,
            port: disk.port,
            status: 0,
        };
        write(base + GLOBAL_INTERRUPT_STATUS, u32::MAX);
        write(disk.port + PORT_INTERRUPT_ENABLE, ANSWERS | ANY_ERROR);
        write(
            base + GLOBAL_CONTROL,
            control | AHCI_ENABLE | INTERRUPT_ENABLE,
        );
        disk.has_interrupts = true;
    }
    crate::println!("SATA: {}.", super::interrupt_name(disk.has_interrupts));
    Some(disk)
}

/// Asks firmware that still drives the controller to let go of it.
fn take_from_firmware(base: usize) {
    if read(base + CAPABILITIES_2) & HANDOFF_SUPPORTED == 0 {
        return;
    }
    write(base + HANDOFF, read(base + HANDOFF) | HANDOFF_SYSTEM_OWNS);
    if !sched::poll_until(2_000, || read(base + HANDOFF) & HANDOFF_FIRMWARE_OWNS == 0) {
        crate::println!("AHCI: firmware did not release the controller.");
    }
}

impl Disk {
    fn open(port: usize, number: usize) -> Option<Self> {
        if read(port + SATA_STATUS) & 0xf != DEVICE_PRESENT
            || read(port + SIGNATURE) != SIGNATURE_DISK
        {
            return None;
        }
        let mut disk = Self {
            port,
            memory: unsafe { Box::<PortMemory>::new_zeroed().assume_init() },
            sectors: 0,
            has_interrupts: false,
            identity: [0; SECTOR],
        };
        if !disk.stop() {
            crate::println!("AHCI port {}: does not stop.", number);
            // The controller may still use its old memory, but not ours.
            return None;
        }
        write(port + PORT_INTERRUPT_ENABLE, 0);
        write_address(
            port + COMMAND_LIST,
            &raw const disk.memory.command_list as usize,
        );
        write_address(
            port + RECEIVED_FIS,
            &raw const disk.memory.received_fis as usize,
        );
        disk.start();
        let identified = disk.identify();
        if identified.is_none() {
            // Our memory is about to be freed.
            disk.stop();
            crate::println!("AHCI port {}: unsupported disk.", number);
        }
        let model = identified?;
        crate::println!(
            "SATA disk on AHCI port {}: {}, {} MiB.",
            number,
            model,
            disk.sectors / 2048
        );
        Some(disk)
    }

    /// Reads the size and the model name.
    fn identify(&mut self) -> Option<String> {
        self.command(ATA_IDENTIFY, 0, SECTOR, false).ok()?;
        let word = |index: usize| {
            u16::from_le_bytes([self.memory.data[index * 2], self.memory.data[index * 2 + 1]])
        };
        let has_48_bit_addresses = word(83) & 1 << 10 != 0;
        // Word 106 is valid if its top bits are 01. Bit 12 means that logical
        // sectors are larger than 512 bytes.
        let large_sectors = word(106) >> 14 == 0b01 && word(106) & 1 << 12 != 0;
        if !has_48_bit_addresses || large_sectors {
            return None;
        }
        let sectors = (0..4).fold(0, |sum, i| sum | u64::from(word(100 + i)) << (16 * i));
        let model: String = (27..47)
            .flat_map(|index| word(index).to_be_bytes())
            .map(char::from)
            .filter(|c| c.is_ascii_graphic() || *c == ' ')
            .collect();
        self.sectors = sectors;
        self.identity.copy_from_slice(&self.memory.data[..SECTOR]);
        (sectors != 0).then(|| String::from(model.trim()))
    }

    fn check(&self, sector: u64, count: u32, buffer: usize) -> Result<(), BlockError> {
        let end = sector.checked_add(count.into());
        if buffer < count as usize * SECTOR || end.is_none_or(|end| end > self.sectors) {
            return Err(BlockError::IoError);
        }
        Ok(())
    }

    /// Runs one command that moves `bytes` between the disk and `memory.data`.
    fn command(
        &mut self,
        command: u8,
        sector: u64,
        bytes: usize,
        to_disk: bool,
    ) -> Result<(), BlockError> {
        let sectors = (bytes / SECTOR) as u16;
        let lba = sector.to_le_bytes();
        let fis = &mut self.memory.table.command_fis;
        fis.fill(0);
        fis[0] = 0x27; // from host to device
        fis[1] = 0x80; // a command, not a control request
        fis[2] = command;
        fis[4..7].copy_from_slice(&lba[..3]);
        fis[7] = 0x40; // LBA addressing
        fis[8..11].copy_from_slice(&lba[3..6]);
        fis[12..14].copy_from_slice(&sectors.to_le_bytes());

        let data = virt_to_phys(self.memory.data.as_ptr() as usize);
        let last_byte = (bytes as u32).saturating_sub(1);
        self.memory.table.region = [data as u32, (data >> 32) as u32, 0, last_byte];
        let table = virt_to_phys(&raw const self.memory.table as usize);
        // Command FIS length in 32-bit words, direction, and number of regions.
        let options = 5 | u32::from(to_disk) << 6 | u32::from(bytes != 0) << 16;
        self.memory.command_list[..4].copy_from_slice(&[
            options,
            0,
            table as u32,
            (table >> 32) as u32,
        ]);

        if !sched::poll_until(1_000, || read(self.port + TASK_FILE) & BUSY_OR_REQUEST == 0) {
            self.restart();
            return Err(BlockError::IoError);
        }
        {
            let mut signals = SIGNALS.lock();
            write(self.port + INTERRUPT_STATUS, u32::MAX);
            signals.status = 0;
        }
        // The controller reads the memory written above after this.
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        write(self.port + COMMAND_ISSUE, 1);
        let status = || {
            let mut signals = SIGNALS.lock();
            signals.collect(self.port);
            signals.status
        };
        let failed = || status() & ANY_ERROR != 0;
        let finished = sched::wait_for_disk(COMMAND_TIMEOUT_MS, self.has_interrupts, || {
            read(self.port + COMMAND_ISSUE) & 1 == 0 || failed()
        });
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        if !finished || failed() || read(self.port + TASK_FILE) & 1 != 0 {
            crate::println!(
                "SATA command {:#x} failed at sector {}: status {:#x}, interrupts {:#x}.",
                command,
                sector,
                read(self.port + TASK_FILE),
                status()
            );
            self.restart();
            return Err(BlockError::IoError);
        }
        Ok(())
    }

    fn stop(&self) -> bool {
        let command = self.port + COMMAND;
        write(command, read(command) & !START);
        let list_stopped = sched::poll_until(500, || read(command) & LIST_RUNNING == 0);
        write(command, read(command) & !FIS_RECEIVE);
        list_stopped && sched::poll_until(500, || read(command) & FIS_RUNNING == 0)
    }

    fn start(&self) {
        let command = self.port + COMMAND;
        write(self.port + SATA_ERROR, u32::MAX);
        write(self.port + INTERRUPT_STATUS, u32::MAX);
        write(command, read(command) | FIS_RECEIVE);
        sched::poll_until(1_000, || read(self.port + TASK_FILE) & BUSY_OR_REQUEST == 0);
        write(command, read(command) | START);
    }

    fn restart(&self) {
        self.stop();
        self.start();
    }
}

fn read(address: usize) -> u32 {
    unsafe { ptr::read_volatile(address as *const u32) }
}

fn write(address: usize, value: u32) {
    unsafe { ptr::write_volatile(address as *mut u32, value) };
}

fn write_address(register: usize, memory: usize) {
    let physical = virt_to_phys(memory);
    write(register, physical as u32);
    write(register + 4, (physical >> 32) as u32);
}
