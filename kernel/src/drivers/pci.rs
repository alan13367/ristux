use alloc::vec::Vec;

use crate::{
    arch::x86_64::{apic, interrupts, port},
    memory::paging::{self, DeviceMemory},
    sync::spinlock::SpinLock,
};

const CONFIG_ADDRESS: u16 = 0xcf8;
const CONFIG_DATA: u16 = 0xcfc;

const COMMAND: u8 = 0x04;
const COMMAND_IO: u16 = 1 << 0;
const COMMAND_MEMORY: u16 = 1 << 1;
const COMMAND_BUS_MASTER: u16 = 1 << 2;
const COMMAND_NO_WIRE: u16 = 1 << 10;
const STATUS: u8 = 0x06;
const STATUS_CAPABILITIES: u16 = 1 << 4;
const CAPABILITIES: u8 = 0x34;
const REVISION: u8 = 0x08;
const BAR0: u8 = 0x10;
const SUBSYSTEM: u8 = 0x2c;
const HEADER_TYPE: u8 = 0x0e;
const MULTIFUNCTION: u16 = 1 << 7;
const HEADER_BRIDGE: u16 = 1;
const SECONDARY_BUS: u8 = 0x19;

/// Devices found at boot. Ristux does not support hot-plugged PCI devices.
static DEVICES: SpinLock<Option<Vec<PciDevice>>> = SpinLock::new(None);

#[derive(Clone, Copy, Debug)]
pub struct PciDevice {
    pub bus: u8,
    pub slot: u8,
    pub func: u8,
    pub vendor_id: u16,
    pub device_id: u16,
    /// Class, subclass and programming interface, as in `0x010601` for AHCI.
    pub class: u32,
    pub bar0: u32,
}

impl PciDevice {
    /// Physical address of a memory BAR, if the firmware assigned one.
    pub fn memory_bar(&self, index: u8) -> Option<usize> {
        let offset = BAR0 + index * 4;
        let low = read_config32(self.bus, self.slot, self.func, offset);
        if low & 1 != 0 {
            return None;
        }
        let mut address = u64::from(low & !0xf);
        if low >> 1 & 0b11 == 0b10 {
            address |= u64::from(read_config32(self.bus, self.slot, self.func, offset + 4)) << 32;
        }
        (address != 0).then_some(address as usize)
    }

    /// For a controller for cards: the first BAR of its slots, which have one each, and how many
    /// there are.
    pub fn card_slots(&self) -> (u8, usize) {
        const SLOTS: u8 = 0x40;
        let slots = self.read(SLOTS);
        ((slots & 0b111) as u8, usize::from(slots >> 4 & 0b111) + 1)
    }

    pub fn revision(&self) -> u8 {
        self.read(REVISION) as u8
    }

    /// The maker of the card or computer that the device is part of, and its number there.
    pub fn subsystem(&self) -> [u16; 2] {
        match self.read(HEADER_TYPE) & 0x7f {
            0 => [self.read(SUBSYSTEM), self.read(SUBSYSTEM + 2)],
            _ => [0, 0],
        }
    }

    pub fn read(&self, offset: u8) -> u16 {
        read_config(self.bus, self.slot, self.func, offset)
    }

    pub fn read32(&self, offset: u8) -> u32 {
        read_config32(self.bus, self.slot, self.func, offset)
    }

    fn write(&self, offset: u8, value: u16) {
        write_config(self.bus, self.slot, self.func, offset, value);
    }

    pub fn write32(&self, offset: u8, value: u32) {
        self.write(offset, value as u16);
        self.write(offset + 2, (value >> 16) as u16);
    }

    /// Makes the device look into the caches of the CPUs when it uses memory, also if the
    /// firmware has allowed it not to.
    pub fn keep_caches_in_step(&self) {
        const PCI_EXPRESS: u8 = 0x10;
        const NO_SNOOP: u16 = 1 << 11;
        if let Some(at) = self.capability(PCI_EXPRESS) {
            self.write(at + 8, self.read(at + 8) & !NO_SNOOP);
        }
    }

    /// Where the description of something optional is.
    fn capability(&self, wanted: u8) -> Option<u8> {
        if self.read(STATUS) & STATUS_CAPABILITIES == 0 {
            return None;
        }
        let mut offset = self.read(CAPABILITIES) as u8 & !0b11;
        // A broken list could be a circle.
        for _ in 0..48 {
            if offset == 0 {
                return None;
            }
            let [kind, next] = self.read(offset).to_le_bytes();
            if kind == wanted {
                return Some(offset);
            }
            offset = next & !0b11;
        }
        None
    }

    /// Lets the device interrupt the first CPU with messages, which then runs `handler`.
    /// If it can send several ones, it sends the first. Returns false if it cannot do
    /// this, or the computer cannot.
    pub fn enable_messages(&self, handler: fn()) -> bool {
        let Some(vector) = interrupts::register(
            handler,
            interrupts::Owner::Pci(self.bus, self.slot, self.func),
        ) else {
            return false;
        };
        let is_enabled = self.enable_message(vector) || self.enable_message_table(vector);
        if is_enabled {
            self.write(COMMAND, self.read(COMMAND) | COMMAND_NO_WIRE);
        } else {
            interrupts::unregister(vector);
        }
        is_enabled
    }

    /// MSI: the message is in the configuration of the device.
    fn enable_message(&self, vector: u8) -> bool {
        const ID: u8 = 0x05;
        const ENABLE: u16 = 1 << 0;
        const COUNT: u16 = 0b111 << 4;
        const HAS_LONG_ADDRESS: u16 = 1 << 7;
        const HAS_MASK: u16 = 1 << 8;
        let Some(at) = self.capability(ID) else {
            return false;
        };
        let control = self.read(at + 2) & !(ENABLE | COUNT);
        self.write(at + 2, control);
        self.write32(at + 4, message_address());
        let mut next = at + 8;
        if control & HAS_LONG_ADDRESS != 0 {
            self.write32(next, 0);
            next += 4;
        }
        self.write(next, vector.into());
        if control & HAS_MASK != 0 {
            self.write32(next + 4, 0);
        }
        self.write(at + 2, control | ENABLE);
        true
    }

    /// MSI-X: the messages are in a table in the memory of the device.
    fn enable_message_table(&self, vector: u8) -> bool {
        const ID: u8 = 0x11;
        const ENABLE: u16 = 1 << 15;
        const MASK_ALL: u16 = 1 << 14;
        let Some(at) = self.capability(ID) else {
            return false;
        };
        let place = read_config32(self.bus, self.slot, self.func, at + 4);
        let (bar, offset) = (place as u8 & 0b111, (place & !0b111) as usize);
        let Some(physical) = self.memory_bar(bar).map(|start| start + offset) else {
            return false;
        };
        let Ok(entry) = paging::map_device(physical, 16, DeviceMemory::Uncached) else {
            return false;
        };
        self.write(COMMAND, self.read(COMMAND) | COMMAND_MEMORY);
        let control = self.read(at + 2);
        self.write(at + 2, control | ENABLE | MASK_ALL);
        // Address, its upper half, data, and whether it is masked. The others are masked
        // since the last reset.
        for (index, word) in [message_address(), 0, vector.into(), 0]
            .into_iter()
            .enumerate()
        {
            // SAFETY: the table has at least one entry, which is mapped.
            unsafe { ((entry + 4 * index) as *mut u32).write_volatile(word) };
        }
        self.write(at + 2, (control | ENABLE) & !MASK_ALL);
        true
    }
}

/// Writing there interrupts the CPU that runs this.
fn message_address() -> u32 {
    0xfee0_0000 | apic::id() << 12
}

/// All devices, including those behind bridges.
pub fn scan_all() -> Vec<PciDevice> {
    DEVICES
        .lock()
        .get_or_insert_with(|| {
            let mut devices = Vec::new();
            scan_bus(0, &mut devices);
            devices
        })
        .clone()
}

fn scan_bus(bus: u8, devices: &mut Vec<PciDevice>) {
    for slot in 0..32 {
        if read_config(bus, slot, 0, 0) == 0xffff {
            continue;
        }
        let multifunction = read_config(bus, slot, 0, HEADER_TYPE) & MULTIFUNCTION != 0;
        for func in 0..if multifunction { 8 } else { 1 } {
            let vendor_id = read_config(bus, slot, func, 0);
            if vendor_id == 0xffff {
                continue;
            }
            devices.push(PciDevice {
                bus,
                slot,
                func,
                vendor_id,
                device_id: read_config(bus, slot, func, 2),
                class: read_config32(bus, slot, func, 0x08) >> 8,
                bar0: read_config32(bus, slot, func, BAR0),
            });
            if read_config(bus, slot, func, HEADER_TYPE) & 0x7f == HEADER_BRIDGE {
                // Firmware numbers buses upwards, which also rules out loops.
                let secondary = (read_config(bus, slot, func, SECONDARY_BUS) >> 8) as u8;
                if secondary > bus {
                    scan_bus(secondary, devices);
                }
            }
        }
    }
}

pub fn enable_bus_master(device: &PciDevice) {
    let command = read_config(device.bus, device.slot, device.func, COMMAND);
    write_config(
        device.bus,
        device.slot,
        device.func,
        COMMAND,
        command | COMMAND_BUS_MASTER | COMMAND_MEMORY | COMMAND_IO,
    );
}

/// Makes a device stop using memory, whatever it was doing.
pub fn disable_bus_master(device: &PciDevice) {
    let command = read_config(device.bus, device.slot, device.func, COMMAND);
    let command = command & !COMMAND_BUS_MASTER;
    write_config(device.bus, device.slot, device.func, COMMAND, command);
}

fn read_config32(bus: u8, slot: u8, func: u8, offset: u8) -> u32 {
    u32::from(read_config(bus, slot, func, offset))
        | u32::from(read_config(bus, slot, func, offset + 2)) << 16
}

/// The address of a register belongs to what is read or written after it, on all CPUs together.
static PORTS: SpinLock<()> = SpinLock::new(());

fn config_address(bus: u8, slot: u8, func: u8, offset: u8) -> u32 {
    0x8000_0000
        | u32::from(bus) << 16
        | u32::from(slot) << 11
        | u32::from(func) << 8
        | u32::from(offset & 0xfc)
}

fn read_config(bus: u8, slot: u8, func: u8, offset: u8) -> u16 {
    let _ports = PORTS.lock();
    // SAFETY: these ports are only for this, and nobody else uses them now.
    unsafe {
        port::outl(CONFIG_ADDRESS, config_address(bus, slot, func, offset));
        port::inw(CONFIG_DATA + u16::from(offset & 2))
    }
}

/// Leaves the other half of the register alone, where writing can clear something.
fn write_config(bus: u8, slot: u8, func: u8, offset: u8, value: u16) {
    let _ports = PORTS.lock();
    // SAFETY: as above, and the callers know the register.
    unsafe {
        port::outl(CONFIG_ADDRESS, config_address(bus, slot, func, offset));
        port::outw(CONFIG_DATA + u16::from(offset & 2), value);
    }
}
