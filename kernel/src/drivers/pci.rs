use alloc::vec::Vec;

use crate::sync::spinlock::SpinLock;

const CONFIG_ADDRESS: u16 = 0xcf8;
const CONFIG_DATA: u16 = 0xcfc;

const COMMAND: u8 = 0x04;
const COMMAND_IO: u16 = 1 << 0;
const COMMAND_MEMORY: u16 = 1 << 1;
const COMMAND_BUS_MASTER: u16 = 1 << 2;
const BAR0: u8 = 0x10;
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

pub fn find_device(vendor_id: u16, device_id: u16) -> Option<PciDevice> {
    scan_all()
        .into_iter()
        .find(|dev| dev.vendor_id == vendor_id && dev.device_id == device_id)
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

fn read_config32(bus: u8, slot: u8, func: u8, offset: u8) -> u32 {
    u32::from(read_config(bus, slot, func, offset))
        | u32::from(read_config(bus, slot, func, offset + 2)) << 16
}

fn read_config(bus: u8, slot: u8, func: u8, offset: u8) -> u16 {
    let address = 0x8000_0000u32
        | u32::from(bus) << 16
        | u32::from(slot) << 11
        | u32::from(func) << 8
        | u32::from(offset & 0xfc);
    unsafe {
        crate::arch::x86_64::port::outl(CONFIG_ADDRESS, address);
        (crate::arch::x86_64::port::inl(CONFIG_DATA) >> ((offset & 2) * 8)) as u16
    }
}

fn write_config(bus: u8, slot: u8, func: u8, offset: u8, value: u16) {
    let shift = (offset & 2) * 8;
    let address = 0x8000_0000u32
        | u32::from(bus) << 16
        | u32::from(slot) << 11
        | u32::from(func) << 8
        | u32::from(offset & 0xfc);
    unsafe {
        crate::arch::x86_64::port::outl(CONFIG_ADDRESS, address);
        let current = crate::arch::x86_64::port::inl(CONFIG_DATA);
        let mask = !(0xffffu32 << shift);
        let merged = (current & mask) | (u32::from(value) << shift);
        crate::arch::x86_64::port::outl(CONFIG_ADDRESS, address);
        crate::arch::x86_64::port::outl(CONFIG_DATA, merged);
    }
}
