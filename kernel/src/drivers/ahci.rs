//! SATA disks on AHCI controllers. Each does one command at a time.

use alloc::{boxed::Box, string::String, vec::Vec};
use core::{mem, ptr};

use super::pci;
use crate::{
    memory::{
        heap,
        paging::{self, DeviceMemory, virt_to_phys},
    },
    sched::{self, Event},
    storage::block::{self, BlockError, Bus, Found, SECTOR},
    sync::spinlock::SpinLock,
};

const REGISTERS_SIZE: usize = 0x1100;
/// Largest transfer in one command, if the disk uses the memory of the caller.
const MAX_BYTES: usize = 1024 * 1024;
/// The same for other memory, whose contents are copied.
const MAX_COPIED: usize = 64 * 1024;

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
const SATA_CONTROL: usize = 0x2c;
const SATA_ERROR: usize = 0x30;
const COMMAND_ISSUE: usize = 0x38;

const START: u32 = 1 << 0;
const SPIN_UP: u32 = 1 << 1;
const POWER_ON: u32 = 1 << 2;
const FIS_RECEIVE: u32 = 1 << 4;
const FIS_RUNNING: u32 = 1 << 14;
const LIST_RUNNING: u32 = 1 << 15;
/// What the link should be doing.
const LINK_STATE: u32 = 0xf << 28;
const LINK_ACTIVE: u32 = 1 << 28;
/// The disk has answered a command, in one of two ways.
const ANSWERS: u32 = 0b11;
/// Task file error, host bus errors and interface errors.
const ANY_ERROR: u32 = 0x7800_0000;
const BUSY_OR_REQUEST: u32 = 0x88;
/// In the status: whether there is a device, and whether the link to it works.
const DETECTION: u32 = 0xf;
const DEVICE_SILENT: u32 = 1;
const DEVICE_PRESENT: u32 = 3;
/// In the control register: begins to reset the link.
const RESET_LINK: u32 = 1;
/// The link does not save power by itself, because nothing would wake it.
const ALWAYS_AWAKE: u32 = 3 << 8;
const SIGNATURE_DISK: u32 = 0x0000_0101;

const ATA_IDENTIFY: u8 = 0xec;
const ATA_READ: u8 = 0x25;
const ATA_WRITE: u8 = 0x35;
const ATA_FLUSH_CACHE: u8 = 0xea;
const ATA_STANDBY: u8 = 0xe0;
/// Saving a full cache can take the longest.
const COMMAND_TIMEOUT_MS: u64 = 30_000;
/// A hard disk first has to turn.
const SPIN_UP_MS: u64 = 15_000;

/// Memory shared with the controller. Zeroed heap memory is physically
/// contiguous and lies below 4 GiB, which every controller can address.
#[repr(C, align(1024))]
struct PortMemory {
    command_list: [u32; 256],
    received_fis: [u8; 256],
    table: CommandTable,
    data: [u8; MAX_COPIED],
}

#[repr(C, align(128))]
struct CommandTable {
    command_fis: [u8; 64],
    atapi_command: [u8; 16],
    reserved: [u8; 48],
    /// One region: address low, address high, reserved, byte count minus one.
    region: [u32; 4],
}

/// What the interrupts of a port have said since its last command started. The lock also
/// keeps the interrupt of one command away from the next one.
struct Signals {
    /// Virtual addresses of the registers. The first is 0 without interrupts.
    global: usize,
    port: usize,
    status: u32,
}

/// One for each disk, which knows its position.
static SIGNALS: SpinLock<Vec<Signals>> = SpinLock::new(Vec::new());

impl Signals {
    /// Takes over what the port reports.
    fn collect(&mut self) {
        let status = read(self.port + INTERRUPT_STATUS);
        write(self.port + INTERRUPT_STATUS, status);
        self.status |= status;
    }
}

fn interrupt() {
    let mut signals = SIGNALS.lock();
    for signals in signals.iter_mut().filter(|signals| signals.global != 0) {
        signals.collect();
        let bit = 1 << ((signals.port - signals.global - 0x100) / 0x80);
        write(signals.global + GLOBAL_INTERRUPT_STATUS, bit);
    }
    drop(signals);
    sched::notify(Event::Disk);
}

struct Disk {
    /// Virtual address of the port registers.
    port: usize,
    /// The position in `SIGNALS`.
    index: usize,
    memory: Box<PortMemory>,
    device: pci::PciDevice,
    sectors: u64,
    has_interrupts: bool,
    identity: [u8; SECTOR],
}

/// The physical address of memory that a disk can use itself. It wants an even one.
fn address_for_disk(bytes: &[u8]) -> Option<usize> {
    heap::physical_address(bytes).filter(|address| address.is_multiple_of(2))
}

impl block::Driver for Disk {
    fn read(&mut self, sector: u64, output: &mut [u8]) -> Result<(), BlockError> {
        let is_direct = address_for_disk(output).is_some();
        let size = if is_direct { MAX_BYTES } else { MAX_COPIED };
        for (index, chunk) in output.chunks_mut(size).enumerate() {
            let first = sector + (index * size / SECTOR) as u64;
            let own = address_for_disk(chunk);
            self.command(ATA_READ, first, chunk.len(), own, false)?;
            if own.is_none() {
                chunk.copy_from_slice(&self.memory.data[..chunk.len()]);
            }
        }
        Ok(())
    }

    fn write(&mut self, sector: u64, input: &[u8]) -> Result<(), BlockError> {
        let is_direct = address_for_disk(input).is_some();
        let size = if is_direct { MAX_BYTES } else { MAX_COPIED };
        for (index, chunk) in input.chunks(size).enumerate() {
            let first = sector + (index * size / SECTOR) as u64;
            let own = address_for_disk(chunk);
            if own.is_none() {
                self.memory.data[..chunk.len()].copy_from_slice(chunk);
            }
            self.command(ATA_WRITE, first, chunk.len(), own, true)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.command(ATA_FLUSH_CACHE, 0, 0, None, false)
    }

    fn stop(&mut self) {
        // A disk that refuses only counts one more sudden end.
        let _ = self.command(ATA_STANDBY, 0, 0, None, false);
    }
}

/// Starts all disks of a controller, and returns their names.
pub fn start(device: &pci::PciDevice) -> Result<String, &'static str> {
    let physical = device.memory_bar(5).ok_or("it has no memory")?;
    pci::enable_bus_master(device);
    let base = paging::map_device(physical, REGISTERS_SIZE, DeviceMemory::Uncached)
        .map_err(|_| "its memory cannot be mapped")?;
    take_from_firmware(base);
    let control = read(base + GLOBAL_CONTROL);
    write(
        base + GLOBAL_CONTROL,
        (control | AHCI_ENABLE) & !INTERRUPT_ENABLE,
    );

    let implemented = read(base + PORTS_IMPLEMENTED);
    let ports = (0..32).filter(|number| implemented & (1 << number) != 0);
    let ports: Vec<_> = ports
        .map(|number| (base + 0x100 + number * 0x80, number))
        .collect();
    wake(ports.iter().map(|(port, _)| *port));
    let mut disks: Vec<(Disk, String)> = ports
        .iter()
        .filter_map(|(port, number)| Disk::open(device, *port, *number))
        .collect();
    let has_interrupts = !disks.is_empty() && device.enable_messages(interrupt);
    if has_interrupts {
        write(base + GLOBAL_INTERRUPT_STATUS, u32::MAX);
        for (disk, _) in &mut disks {
            SIGNALS.lock()[disk.index].global = base;
            write(disk.port + PORT_INTERRUPT_ENABLE, ANSWERS | ANY_ERROR);
            disk.has_interrupts = true;
        }
        write(
            base + GLOBAL_CONTROL,
            control | AHCI_ENABLE | INTERRUPT_ENABLE,
        );
    }
    crate::println!("SATA: {}.", super::interrupt_name(has_interrupts));
    let add = |(disk, model): (Disk, String)| {
        block::add(Found {
            bus: Bus::Sata,
            sectors: disk.sectors,
            model,
            identity: Some(Box::new(disk.identity)),
            driver: Box::new(disk),
        })
    };
    let names: Vec<String> = disks.into_iter().map(add).collect();
    Ok(names.join(" "))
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

/// Connects the ports that have no link yet. Firmware only does that for the disks that it looks
/// at, which can be none when it starts from a stick.
fn wake(ports: impl Iterator<Item = usize>) {
    /// How soon a device answers to a reset, and how long it can take to connect.
    const ANSWER_MS: u64 = 100;
    const CONNECT_MS: u64 = 2_000;
    let detection = |port: usize| read(port + SATA_STATUS) & DETECTION;
    let ports: Vec<usize> = ports
        .filter(|port| detection(*port) != DEVICE_PRESENT)
        .collect();
    if ports.is_empty() {
        return;
    }
    for port in &ports {
        stop(*port);
        let command = read(port + COMMAND) & !LINK_STATE;
        write(port + COMMAND, command | SPIN_UP | POWER_ON | LINK_ACTIVE);
        write(port + SATA_CONTROL, ALWAYS_AWAKE | RESET_LINK);
    }
    // The controller needs a millisecond to send the reset.
    sched::poll_until(2, || false);
    for port in &ports {
        write(port + SATA_CONTROL, ALWAYS_AWAKE);
    }
    sched::poll_until(ANSWER_MS, || ports.iter().all(|port| detection(*port) != 0));
    sched::poll_until(CONNECT_MS, || {
        !ports.iter().any(|port| detection(*port) == DEVICE_SILENT)
    });
}

/// Makes a port stop using memory.
fn stop(port: usize) -> bool {
    let command = port + COMMAND;
    write(command, read(command) & !START);
    let list_stopped = sched::poll_until(500, || read(command) & LIST_RUNNING == 0);
    write(command, read(command) & !FIS_RECEIVE);
    list_stopped && sched::poll_until(500, || read(command) & FIS_RUNNING == 0)
}

impl Disk {
    /// Starts the disk at a port, and also returns its model.
    fn open(device: &pci::PciDevice, port: usize, number: usize) -> Option<(Self, String)> {
        if read(port + SATA_STATUS) & DETECTION != DEVICE_PRESENT {
            return None;
        }
        let index = {
            let mut signals = SIGNALS.lock();
            signals.push(Signals {
                global: 0,
                port,
                status: 0,
            });
            signals.len() - 1
        };
        let mut disk = Self {
            port,
            index,
            // SAFETY: all of it is numbers, which can be zero.
            memory: unsafe { Box::<PortMemory>::new_zeroed().assume_init() },
            device: *device,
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
        disk.start(SPIN_UP_MS);
        // The device has said by now what it is. Others are drives for discs.
        if read(port + SIGNATURE) != SIGNATURE_DISK {
            disk.give_up();
            return None;
        }
        let Some(model) = disk.identify() else {
            disk.give_up();
            crate::println!("AHCI port {}: unsupported disk.", number);
            return None;
        };
        Some((disk, model))
    }

    fn give_up(self) {
        if !self.stop() {
            // The controller may still write there.
            mem::forget(self.memory);
        }
    }

    /// Reads the size and the model name.
    fn identify(&mut self) -> Option<String> {
        self.command(ATA_IDENTIFY, 0, SECTOR, None, false).ok()?;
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

    /// Runs one command that moves `bytes` between the disk and `memory.data`, or memory of the
    /// caller at a physical address. The disk does not use that any more after this.
    fn command(
        &mut self,
        command: u8,
        sector: u64,
        bytes: usize,
        memory: Option<usize>,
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

        let own = || virt_to_phys(self.memory.data.as_ptr() as usize);
        let data = memory.unwrap_or_else(own);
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
            signals[self.index].status = 0;
        }
        // The controller reads the memory written above after this.
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        write(self.port + COMMAND_ISSUE, 1);
        let status = || {
            let mut signals = SIGNALS.lock();
            signals[self.index].collect();
            signals[self.index].status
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
        stop(self.port)
    }

    /// The disk has some time for the end of what it was doing.
    fn start(&self, patience_ms: u64) {
        let command = self.port + COMMAND;
        write(self.port + SATA_ERROR, u32::MAX);
        write(self.port + INTERRUPT_STATUS, u32::MAX);
        write(command, read(command) | FIS_RECEIVE);
        sched::poll_until(patience_ms, || {
            read(self.port + TASK_FILE) & BUSY_OR_REQUEST == 0
        });
        write(command, read(command) | START);
    }

    fn restart(&self) {
        if !self.stop() {
            // It may still use memory that soon belongs to somebody else.
            crate::println!("A SATA controller does not stop, so it is turned off.");
            pci::disable_bus_master(&self.device);
            return;
        }
        self.start(1_000);
    }
}

fn read(address: usize) -> u32 {
    // SAFETY: the callers have mapped the registers there.
    unsafe { ptr::read_volatile(address as *const u32) }
}

fn write(address: usize, value: u32) {
    // SAFETY: as above.
    unsafe { ptr::write_volatile(address as *mut u32, value) };
}

fn write_address(register: usize, memory: usize) {
    let physical = virt_to_phys(memory);
    write(register, physical as u32);
    write(register + 4, (physical >> 32) as u32);
}
