//! Realtek RTL8168H gigabit network cards.
//!
//! Realtek does not publish a manual. The start-up values that have no name
//! here are the ones that the Linux driver uses for this chip.

use alloc::{boxed::Box, vec::Vec};
use core::{
    ptr,
    sync::atomic::{Ordering, compiler_fence},
};

use super::pci;
use crate::{
    arch::x86_64::tsc,
    memory::paging::{self, DeviceMemory, virt_to_phys},
    net::{EthernetFrame, MacAddr},
};

const VENDOR: u16 = 0x10ec;
const DEVICE: u16 = 0x8168;
/// The same PCI ID covers many chips. This register field tells them apart.
const VERSION_MASK: u32 = 0x7cf;
const VERSION_8168H: u32 = 0x541;
const REGISTERS_SIZE: usize = 0x100;

const MAC: usize = 0x00;
const MULTICAST: usize = 0x08;
const TX_RING: usize = 0x20;
const COMMAND: usize = 0x37;
const TX_POLL: usize = 0x38;
const INTERRUPT_MASK: usize = 0x3c;
const INTERRUPT_STATUS: usize = 0x3e;
const TX_CONFIG: usize = 0x40;
const RX_CONFIG: usize = 0x44;
const CONFIG_LOCK: usize = 0x50;
const CONFIG_2: usize = 0x53;
const CONFIG_3: usize = 0x54;
const CONFIG_5: usize = 0x56;
const PHY_STATUS: usize = 0x6c;
const EXTENDED_DATA: usize = 0x70;
const EXTENDED_ADDRESS: usize = 0x74;
const PCIE_PHY: usize = 0x80;
const MAC_INTERNAL: usize = 0xb0;
const PHY_INTERNAL: usize = 0xb8;
const POWER: usize = 0xd0;
const MANAGEMENT: usize = 0xd3;
const RX_MAX_SIZE: usize = 0xda;
const MODE: usize = 0xe0;
const INTERRUPT_DELAY: usize = 0xe2;
const RX_RING: usize = 0xe4;
const TX_EARLY_SIZE: usize = 0xec;
const MISC: usize = 0xf0;
const MISC_1: usize = 0xf2;

/// A frame has arrived, whole or not, or there was no room for it, or the link has changed.
const EVENTS: u16 = 0x33;

const RESET: u8 = 1 << 4;
const RX_ENABLE: u8 = 1 << 3;
const TX_ENABLE: u8 = 1 << 2;
const TX_START: u8 = 1 << 6;
const UNLOCK: u8 = 0xc0;
const CLOCK_REQUEST: u8 = 1 << 7;
const LINK_POWER_SAVING: u8 = 1 << 0;
const DEEP_LINK_SLEEP: u8 = 1 << 1;
const NORMAL_MODE: u16 = 1 << 13;
const LINK_UP: u8 = 1 << 1;
const GIGABIT: u8 = 1 << 4;
const MEGABIT_100: u8 = 1 << 3;
/// The management controller, not the driver, owns the card.
const MANAGED: u8 = 1 << 7;
const FIFOS_EMPTY: u8 = 0b11 << 4;
const LISTS_READY: u8 = 1 << 1;
const RX_BLOCKED: u32 = 1 << 19;
const TX_FIFO_EMPTY: u32 = 1 << 11;
/// Shortest gap between frames, unlimited DMA bursts, automatic FIFO.
const TX_SETTINGS: u32 = 3 << 24 | 7 << 8 | 1 << 7;
/// Several descriptors per fetch, unlimited DMA bursts, no early reports.
const RX_SETTINGS: u32 = 1 << 15 | 1 << 14 | 1 << 11 | 7 << 8;
const ACCEPT_BROADCAST: u32 = 1 << 3;
const ACCEPT_OWN: u32 = 1 << 1;
/// Starts an indirect write, or marks an indirect read as finished.
const FLAG: u32 = 1 << 31;
const ALL_BYTES: u32 = 0xf << 12;
const LOW_WORD: u32 = 0x3 << 12;
const LOW_BYTE: u32 = 0x1 << 12;

/// Address of the standard Ethernet PHY registers, two bytes apart.
const PHY_REGISTERS: u32 = 0xa400;
const PHY_CONTROL: u32 = 0;
const PHY_ADVERTISE: u32 = 4;
const PHY_ADVERTISE_GIGABIT: u32 = 9;

const OWNED_BY_CARD: u32 = 1 << 31;
const END_OF_RING: u32 = 1 << 30;
const FIRST_AND_LAST: u32 = 0b11 << 28;
const RX_ERROR: u32 = 1 << 21;
const LENGTH_MASK: u32 = 0x3fff;

/// Without interrupts, the ring must hold what arrives in 10 ms.
const RX_BUFFERS: usize = 256;
const TX_BUFFERS: usize = 64;
const BUFFER_SIZE: usize = 2048;
const MAX_FRAME: usize = 1536;
const HEADER: usize = 14;
const CHECKSUM: usize = 4;
/// Without the checksum, which the card adds.
const MIN_FRAME: usize = 60;
const LINK_TIMEOUT_MS: u64 = 5_000;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Descriptor {
    status: u32,
    options: u32,
    address: u64,
}

#[repr(C, align(256))]
struct Ring<const N: usize> {
    descriptors: [Descriptor; N],
}

/// Memory shared with the card. Zeroed heap memory is physically contiguous.
#[repr(C)]
struct Memory {
    rx: Ring<RX_BUFFERS>,
    tx: Ring<TX_BUFFERS>,
    rx_data: [[u8; BUFFER_SIZE]; RX_BUFFERS],
    tx_data: [[u8; BUFFER_SIZE]; TX_BUFFERS],
}

pub struct Nic {
    registers: usize,
    memory: Box<Memory>,
    mac: MacAddr,
    device: pci::PciDevice,
    has_interrupts: bool,
    next_rx: usize,
    next_tx: usize,
}

/// Starts all supported cards and keeps the first one that has a cable, or
/// else the first one.
pub fn probe() -> Option<Nic> {
    let mut nics: Vec<Nic> = pci::scan_all()
        .iter()
        .filter(|device| device.vendor_id == VENDOR && device.device_id == DEVICE)
        .filter_map(Nic::new)
        .collect();
    if nics.is_empty() {
        return None;
    }
    wait_ms(LINK_TIMEOUT_MS, || nics.iter().any(Nic::has_link));
    let index = nics.iter().position(Nic::has_link).unwrap_or(0);
    let mut nic = nics.swap_remove(index);
    nic.has_interrupts = nic.device.enable_messages(crate::net::card_interrupt);
    crate::println!(
        "Realtek RTL8168H network card {}: {}, {}.",
        nic.mac,
        nic.link_name(),
        super::interrupt_name(nic.has_interrupts)
    );
    Some(nic)
}

impl Nic {
    fn new(device: &pci::PciDevice) -> Option<Self> {
        // The registers are in BAR 2; BAR 0 has them as I/O ports.
        let physical = device.memory_bar(2)?;
        pci::enable_bus_master(device);
        let registers =
            paging::map_device(physical, REGISTERS_SIZE, DeviceMemory::Uncached).ok()?;
        let version = read32(registers + TX_CONFIG) >> 20 & VERSION_MASK;
        if version != VERSION_8168H {
            crate::println!(
                "Realtek network card: chip version {:#x} is not supported.",
                version
            );
            return None;
        }

        let mut mac = [0; 6];
        for (index, byte) in mac.iter_mut().enumerate() {
            *byte = read8(registers + MAC + index);
        }
        let mut nic = Self {
            registers,
            // SAFETY: all fields are integers, for which zero is valid.
            memory: unsafe { Box::<Memory>::new_zeroed().assume_init() },
            mac: MacAddr(mac),
            device: *device,
            has_interrupts: false,
            next_rx: 0,
            next_tx: 0,
        };
        if !nic.take_control() {
            crate::println!("Realtek network card: reset failed.");
            return None;
        }
        nic.fill_rings();
        nic.configure();
        nic.start_link();
        Some(nic)
    }

    pub fn mac(&self) -> MacAddr {
        self.mac
    }

    pub fn has_link(&self) -> bool {
        self.read8(PHY_STATUS) & LINK_UP != 0
    }

    fn link_name(&self) -> &'static str {
        match self.read8(PHY_STATUS) {
            status if status & LINK_UP == 0 => "no cable",
            status if status & GIGABIT != 0 => "1000 Mbit/s",
            status if status & MEGABIT_100 != 0 => "100 Mbit/s",
            _ => "10 Mbit/s",
        }
    }

    /// Queues a frame. Returns false if the queue is full. A frame that is too long is
    /// lost.
    pub fn transmit(&mut self, frame: &EthernetFrame) -> bool {
        let length = HEADER + frame.payload.len();
        let index = self.next_tx;
        if length > MAX_FRAME {
            return true;
        }
        if self.tx_status(index) & OWNED_BY_CARD != 0 {
            return false;
        }
        let data = &mut self.memory.tx_data[index];
        data[..6].copy_from_slice(&frame.dst.0);
        data[6..12].copy_from_slice(&frame.src.0);
        data[12..HEADER].copy_from_slice(&frame.ethertype.to_be_bytes());
        data[HEADER..length].copy_from_slice(&frame.payload);
        // Old contents must not leave the computer as padding.
        let sent = length.max(MIN_FRAME);
        data[length..sent].fill(0);

        let status = OWNED_BY_CARD | FIRST_AND_LAST | end_of_ring(index, TX_BUFFERS) | sent as u32;
        // The frame must be in memory before the card may read it. x86 keeps
        // the order of writes, so only the compiler has to be told.
        compiler_fence(Ordering::Release);
        // SAFETY: a valid descriptor that the driver owns until this write.
        unsafe { ptr::write_volatile(&mut self.memory.tx.descriptors[index].status, status) };
        self.next_tx = (index + 1) % TX_BUFFERS;
        self.write8(TX_POLL, TX_START);
        true
    }

    pub fn receive(&mut self) -> Option<EthernetFrame> {
        // At most one round, so that a flood of bad frames cannot keep us here.
        for _ in 0..RX_BUFFERS {
            let index = self.next_rx;
            // SAFETY: a valid descriptor that the card may change at any time.
            let status = unsafe { ptr::read_volatile(&self.memory.rx.descriptors[index].status) };
            if status & OWNED_BY_CARD != 0 {
                return None;
            }
            compiler_fence(Ordering::Acquire);
            let length = (status & LENGTH_MASK) as usize;
            let complete = status & FIRST_AND_LAST == FIRST_AND_LAST && status & RX_ERROR == 0;
            let valid = complete && (HEADER + CHECKSUM..=BUFFER_SIZE).contains(&length);
            let frame = valid
                .then(|| EthernetFrame::parse(&self.memory.rx_data[index][..length - CHECKSUM]))
                .flatten();
            self.give_rx_buffer(index);
            self.next_rx = (index + 1) % RX_BUFFERS;
            if frame.is_some() {
                return frame;
            }
        }
        None
    }

    pub fn has_interrupts(&self) -> bool {
        self.has_interrupts
    }

    /// Asks for an interrupt when the next frame arrives, or for none. Returns whether one
    /// is there already.
    pub fn listen(&mut self, is_wanted: bool) -> bool {
        if is_wanted && self.has_interrupts {
            // Whatever happens after this counts as new, and interrupts as soon as it is
            // allowed to.
            self.write16(INTERRUPT_STATUS, 0xffff);
            self.write16(INTERRUPT_MASK, EVENTS);
        } else {
            self.write16(INTERRUPT_MASK, 0);
        }
        // SAFETY: a valid descriptor that the card may change at any time.
        let status =
            unsafe { ptr::read_volatile(&self.memory.rx.descriptors[self.next_rx].status) };
        status & OWNED_BY_CARD == 0
    }

    fn tx_status(&self, index: usize) -> u32 {
        // SAFETY: a valid descriptor that the card may change at any time.
        unsafe { ptr::read_volatile(&self.memory.tx.descriptors[index].status) }
    }

    fn give_rx_buffer(&mut self, index: usize) {
        let status = OWNED_BY_CARD | end_of_ring(index, RX_BUFFERS) | BUFFER_SIZE as u32;
        compiler_fence(Ordering::Release);
        // SAFETY: a valid descriptor that the driver owns until this write.
        unsafe { ptr::write_volatile(&mut self.memory.rx.descriptors[index].status, status) };
    }

    fn fill_rings(&mut self) {
        for index in 0..RX_BUFFERS {
            let address = physical(&self.memory.rx_data[index]);
            self.memory.rx.descriptors[index].address = address;
            self.give_rx_buffer(index);
        }
        for index in 0..TX_BUFFERS {
            let address = physical(&self.memory.tx_data[index]);
            self.memory.tx.descriptors[index] = Descriptor {
                status: end_of_ring(index, TX_BUFFERS),
                options: 0,
                address,
            };
        }
    }

    /// Stops the card, takes it from the management controller and resets it.
    fn take_control(&self) -> bool {
        self.write16(INTERRUPT_MASK, 0);
        let filter = self.read32(RX_CONFIG);
        self.write32(RX_CONFIG, filter & !0x3f);
        self.write32(MISC, self.read32(MISC) | RX_BLOCKED);
        tsc::delay_us(2_000);
        wait_ms(5, || self.read32(TX_CONFIG) & TX_FIFO_EMPTY != 0);
        wait_ms(5, || self.read8(MANAGEMENT) & FIFOS_EMPTY == FIFOS_EMPTY);

        let command = self.read8(COMMAND);
        self.write8(COMMAND, command & !(TX_ENABLE | RX_ENABLE));
        tsc::delay_us(1_000);
        self.write8(MANAGEMENT, self.read8(MANAGEMENT) & !MANAGED);
        self.change_mac_internal(0xe8de, 1 << 14, 0);
        wait_ms(5, || self.read8(MANAGEMENT) & LISTS_READY != 0);
        self.change_mac_internal(0xe8de, 0, 1 << 15);
        wait_ms(5, || self.read8(MANAGEMENT) & LISTS_READY != 0);

        self.write8(COMMAND, RESET);
        let reset = wait_ms(100, || self.read8(COMMAND) & RESET == 0);
        self.write16(INTERRUPT_STATUS, 0xffff);
        reset
    }

    fn configure(&mut self) {
        self.write8(CONFIG_LOCK, UNLOCK);
        self.write8(CONFIG_2, self.read8(CONFIG_2) & !CLOCK_REQUEST);
        self.write8(CONFIG_5, self.read8(CONFIG_5) & !LINK_POWER_SAVING);
        self.write8(CONFIG_3, self.read8(CONFIG_3) & !DEEP_LINK_SLEEP);
        // No checksum or VLAN offload.
        self.write16(MODE, self.read16(MODE) & NORMAL_MODE);
        self.write8(TX_EARLY_SIZE, 0x27);
        self.tune();
        self.write16(INTERRUPT_DELAY, 0);
        // No limit. A frame that needs several buffers is dropped later.
        self.write16(RX_MAX_SIZE, 0x4000);
        // The high half first: writing the low half can start the update.
        for (register, ring) in [
            (TX_RING, physical(&self.memory.tx)),
            (RX_RING, physical(&self.memory.rx)),
        ] {
            self.write32(register + 4, (ring >> 32) as u32);
            self.write32(register, ring as u32);
        }
        self.write8(CONFIG_LOCK, 0);
        let _ = self.read8(COMMAND);

        self.write8(COMMAND, TX_ENABLE | RX_ENABLE);
        self.write32(TX_CONFIG, TX_SETTINGS);
        self.write32(MULTICAST, 0);
        self.write32(MULTICAST + 4, 0);
        self.write32(RX_CONFIG, RX_SETTINGS | ACCEPT_BROADCAST | ACCEPT_OWN);
    }

    /// Settings for this chip version, from the Linux driver.
    fn tune(&self) {
        for (register, clear, set) in [
            (0x1e, 0x0800, 0x0001),
            (0x1d, 0x0000, 0x0800),
            (0x05, 0xffff, 0x2089),
            (0x06, 0xffff, 0x5881),
            (0x04, 0xffff, 0x854a),
            (0x01, 0xffff, 0x068b),
        ] {
            self.change_pcie_phy(register, clear, set);
        }

        // FIFO sizes and the levels at which the card asks for a pause.
        self.write_extended(0xc8, ALL_BYTES, 0x08 << 16 | 0x02);
        self.write_extended(0xe8, ALL_BYTES, 0x10 << 16 | 0x06);
        self.write_extended(0xcc, LOW_BYTE, 0x38);
        self.write_extended(0xd0, LOW_BYTE, 0x48);
        // Reset the packet filter.
        self.change_extended(0xdc, 1, 0);
        self.change_extended(0xdc, 0, 1);
        self.change_extended(0xdc, 0, 0x001c);
        self.write_extended(0x5f0, LOW_WORD, 0x4f87);

        self.write32(MISC, self.read32(MISC) & !RX_BLOCKED);
        self.write_extended(0xc0, LOW_WORD, 0);
        self.write_extended(0xb8, LOW_WORD, 0);
        self.write8(POWER, self.read8(POWER) & !(0b11 << 6));
        self.write8(MISC_1, self.read8(MISC_1) & !(1 << 6));
        self.change_extended(0x1b0, 1 << 12, 0);

        // Which events wake the PCIe link, and no deep sleep.
        self.change_mac_internal(0xc0ac, 0x0000, 0x1f80);
        self.change_mac_internal(0xe092, 0x00ff, 0x0000);
        self.change_mac_internal(0xe056, 0x00f0, 0x0000);
        self.change_mac_internal(0xe052, 0x6000, 0x8008);
        self.change_mac_internal(0xe0d6, 0x01ff, 0x017f);
        self.change_mac_internal(0xd420, 0x0fff, 0x047f);
        self.write_mac_internal(0xe63e, 0x0001);
        self.write_mac_internal(0xe63e, 0x0000);
        self.write_mac_internal(0xc094, 0x0000);
        self.write_mac_internal(0xc09e, 0x0000);
    }

    /// Offers all speeds and negotiates again, which takes a few seconds.
    fn start_link(&self) {
        // 10 and 100 Mbit/s, half and full duplex, then 1000 Mbit/s full duplex.
        self.write_phy(PHY_ADVERTISE, 0x01e1);
        self.write_phy(PHY_ADVERTISE_GIGABIT, 0x0200);
        // Negotiate automatically, and start now. Clears "power down".
        self.write_phy(PHY_CONTROL, 0x1200);
    }

    fn write_phy(&self, register: u32, value: u32) {
        let address = PHY_REGISTERS + register * 2;
        self.write32(PHY_INTERNAL, FLAG | address << 15 | value);
        wait_ms(1, || self.read32(PHY_INTERNAL) & FLAG == 0);
    }

    fn change_pcie_phy(&self, register: u32, clear: u32, set: u32) {
        self.write32(PCIE_PHY, register << 16);
        wait_ms(2, || self.read32(PCIE_PHY) & FLAG != 0);
        let value = self.read32(PCIE_PHY) & 0xffff & !clear | set;
        self.write32(PCIE_PHY, FLAG | register << 16 | value);
        wait_ms(2, || self.read32(PCIE_PHY) & FLAG == 0);
        tsc::delay_us(10);
    }

    fn write_mac_internal(&self, address: u32, value: u32) {
        self.write32(MAC_INTERNAL, FLAG | address << 15 | value);
    }

    fn change_mac_internal(&self, address: u32, clear: u32, set: u32) {
        self.write32(MAC_INTERNAL, address << 15);
        let value = self.read32(MAC_INTERNAL) & 0xffff;
        self.write_mac_internal(address, value & !clear | set);
    }

    fn write_extended(&self, address: u32, bytes: u32, value: u32) {
        self.write32(EXTENDED_DATA, value);
        self.write32(EXTENDED_ADDRESS, FLAG | bytes | address);
        wait_ms(10, || self.read32(EXTENDED_ADDRESS) & FLAG == 0);
    }

    fn change_extended(&self, address: u32, clear: u32, set: u32) {
        self.write32(EXTENDED_ADDRESS, ALL_BYTES | address);
        if wait_ms(10, || self.read32(EXTENDED_ADDRESS) & FLAG != 0) {
            let value = self.read32(EXTENDED_DATA);
            self.write_extended(address, ALL_BYTES, value & !clear | set);
        }
    }

    fn read8(&self, register: usize) -> u8 {
        read8(self.registers + register)
    }

    fn read16(&self, register: usize) -> u16 {
        // SAFETY: as in `write8`.
        unsafe { ptr::read_volatile((self.registers + register) as *const u16) }
    }

    fn read32(&self, register: usize) -> u32 {
        read32(self.registers + register)
    }

    fn write8(&self, register: usize, value: u8) {
        // SAFETY: `new` mapped the registers, and `register` is one of them.
        unsafe { ptr::write_volatile((self.registers + register) as *mut u8, value) }
    }

    fn write16(&self, register: usize, value: u16) {
        // SAFETY: as in `write8`.
        unsafe { ptr::write_volatile((self.registers + register) as *mut u16, value) }
    }

    fn write32(&self, register: usize, value: u32) {
        // SAFETY: as in `write8`.
        unsafe { ptr::write_volatile((self.registers + register) as *mut u32, value) }
    }
}

impl Drop for Nic {
    /// The card must not write to the memory once it is freed.
    fn drop(&mut self) {
        self.write8(COMMAND, RESET);
        wait_ms(100, || self.read8(COMMAND) & RESET == 0);
    }
}

const fn end_of_ring(index: usize, count: usize) -> u32 {
    if index + 1 == count { END_OF_RING } else { 0 }
}

fn physical<T>(value: &T) -> u64 {
    virt_to_phys(ptr::from_ref(value) as usize) as u64
}

fn wait_ms(limit: u64, mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..limit * 100 {
        if done() {
            return true;
        }
        tsc::delay_us(10);
    }
    done()
}

fn read8(address: usize) -> u8 {
    // SAFETY: only used for addresses in the registers that `Nic::new` mapped.
    unsafe { ptr::read_volatile(address as *const u8) }
}

fn read32(address: usize) -> u32 {
    // SAFETY: as in `read8`.
    unsafe { ptr::read_volatile(address as *const u32) }
}
