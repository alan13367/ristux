//! Intel network cards with 1 and 2.5 Gbit/s, after the datasheets of the 82540EM, 82574L,
//! I210, and I225.
//!
//! They come in two generations. Both have the same basic registers, but the newer one has
//! its queues elsewhere, which also have to be turned on, and other descriptors. The latest
//! of those have the registers for interrupts elsewhere, too.

use alloc::boxed::Box;
use core::{
    ptr,
    sync::atomic::{Ordering, compiler_fence},
};

use super::pci;
use crate::{
    arch::x86_64::tsc,
    memory::paging::{self, DeviceMemory, virt_to_phys},
    net::{Card, EthernetFrame, MacAddr},
    sched,
};

pub const VENDOR: u16 = 0x8086;
/// 8254x, 82574, and the ones in chipsets: I217, I218, and I219.
pub const OLD: &[u16] = &[
    0x1004, 0x1008, 0x100e, 0x100f, 0x1010, 0x1011, 0x1012, 0x1015, 0x1016, 0x1017, 0x101e, 0x1026,
    0x1027, 0x1028, 0x1079, 0x107a, 0x107b, 0x107c, 0x108a, 0x1099, 0x10b5, 0x105e, 0x105f, 0x1060,
    0x10a4, 0x10bc, 0x10a5, 0x107d, 0x107e, 0x107f, 0x10b9, 0x108b, 0x108c, 0x109a, 0x10d3, 0x10f6,
    0x150c, 0x153a, 0x153b, 0x1559, 0x155a, 0x15a0, 0x15a1, 0x15a2, 0x15a3, 0x156f, 0x1570, 0x15b7,
    0x15b8, 0x15b9, 0x15d6, 0x15d7, 0x15d8, 0x15e3, 0x15bb, 0x15bc, 0x15bd, 0x15be, 0x15df, 0x15e0,
    0x15e1, 0x15e2, 0x0d4c, 0x0d4d, 0x0d4e, 0x0d4f, 0x0d53, 0x0d55, 0x0dc5, 0x0dc6, 0x0dc7, 0x0dc8,
    0x15f4, 0x15f5, 0x15f9, 0x15fa, 0x15fb, 0x15fc, 0x1a1c, 0x1a1d, 0x1a1e, 0x1a1f, 0x550a, 0x550b,
    0x550c, 0x550d, 0x550e, 0x550f, 0x5510, 0x5511,
];
/// 82575, 82576, 82580, I350, I354, I210, and I211.
pub const NEW: &[u16] = &[
    0x10a7, 0x10a9, 0x10c9, 0x10e6, 0x10e7, 0x10e8, 0x1526, 0x150a, 0x1518, 0x150d, 0x150e, 0x150f,
    0x1510, 0x1511, 0x1516, 0x1521, 0x1522, 0x1523, 0x1524, 0x1533, 0x1536, 0x1537, 0x1538, 0x1539,
    0x157b, 0x157c, 0x1f40, 0x1f41, 0x1f45,
];
/// I225 and I226, with 2.5 Gbit/s.
pub const LATEST: &[u16] = &[
    0x15f2, 0x15f3, 0x15f7, 0x15f8, 0x3100, 0x3101, 0x3102, 0x0d9f, 0x125b, 0x125c, 0x125d, 0x125e,
    0x5502, 0x5503,
];

const REGISTERS_SIZE: usize = 0x2_0000;

const CONTROL: usize = 0x0000;
const STATUS: usize = 0x0008;
const PHY: usize = 0x0020;
const RX_CONTROL: usize = 0x0100;
const TX_CONTROL: usize = 0x0400;
const TX_GAP: usize = 0x0410;
const MULTICAST: usize = 0x5200;
const ADDRESS_LOW: usize = 0x5400;
const ADDRESS_HIGH: usize = 0x5404;

const LINK_WANTED: u32 = 1 << 6;
const DETECT_SPEED: u32 = 1 << 5;
const INVERT_LINK: u32 = 1 << 7;
const FORCE_SPEED: u32 = 0b11 << 11;
const RESET: u32 = 1 << 26;
const PHY_RESET: u32 = 1 << 31;

const LINK_UP: u32 = 1 << 1;

const PHY_WRITE: u32 = 1 << 26;
const PHY_READ: u32 = 2 << 26;
const PHY_READY: u32 = 1 << 28;
const PHY_ERROR: u32 = 1 << 30;
/// The register with the number of its maker.
const PHY_NAME: u32 = 2;
// Bits of register 0.
const PHY_POWER_DOWN: u32 = 1 << 11;
const PHY_NEGOTIATE: u32 = 1 << 12 | 1 << 9;

const ENABLE: u32 = 1 << 1;
/// All groups, because IPv6 finds its neighbors that way. The network sorts out the rest.
const ACCEPT_MULTICAST: u32 = 1 << 4;
const ACCEPT_BROADCAST: u32 = 1 << 15;
const STRIP_CHECKSUM: u32 = 1 << 26;
const PAD_SHORT: u32 = 1 << 3;
/// How often to try after a collision, and how long that takes.
const COLLISIONS: u32 = 0x0f << 4 | 0x40 << 12;
/// The shortest gap between frames that the standard allows, in three parts.
const GAPS: u32 = 10 | 8 << 10 | 6 << 20;

/// The link has changed, there is little room, there was none, or a frame has arrived.
const EVENTS: u32 = 1 << 2 | 1 << 4 | 1 << 6 | 1 << 7;

// A queue has the same registers for receiving and sending.
const RING_LOW: usize = 0x00;
const RING_HIGH: usize = 0x04;
const RING_BYTES: usize = 0x08;
const BUFFER_KIND: usize = 0x0c;
const HEAD: usize = 0x10;
const TAIL: usize = 0x18;
const QUEUE_CONTROL: usize = 0x28;

const QUEUE_ENABLE: u32 = 1 << 25;
/// Buffers of 2 KiB, one for each frame, and those that find none are dropped.
const ONE_BUFFER: u32 = 2 | 1 << 25 | 1 << 31;

const DONE: u32 = 1 << 0;
const END_OF_FRAME: u32 = 1 << 1;
/// Bits in the command for an old descriptor: the whole frame, with a checksum, and tell
/// when it is done.
const SEND: u32 = 0b1011 << 24;
const NEW_DATA: u32 = 0x3 << 20 | 1 << 29;

/// Without interrupts, the ring must hold what arrives in 10 ms.
const RX_BUFFERS: usize = 256;
const TX_BUFFERS: usize = 64;
const BUFFER_SIZE: usize = 2048;
const MAX_FRAME: usize = 1514;
const HEADER: usize = 14;
/// Without the checksum, which the card adds.
const MIN_FRAME: usize = 60;

/// The address of the data, and two words whose meaning depends on the generation.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Descriptor {
    address: u64,
    low: u32,
    high: u32,
}

/// Memory shared with the card. Zeroed heap memory is physically contiguous.
#[repr(C, align(4096))]
struct Memory {
    rx: [Descriptor; RX_BUFFERS],
    tx: [Descriptor; TX_BUFFERS],
    rx_data: [[u8; BUFFER_SIZE]; RX_BUFFERS],
    tx_data: [[u8; BUFFER_SIZE]; TX_BUFFERS],
}

/// Where the generations differ in their registers.
struct Places {
    rx: usize,
    tx: usize,
    cause: usize,
    allow: usize,
    forbid: usize,
}

const OLD_PLACES: Places = Places {
    rx: 0x2800,
    tx: 0x3800,
    cause: 0x00c0,
    allow: 0x00d0,
    forbid: 0x00d8,
};

const NEW_PLACES: Places = Places {
    rx: 0xc000,
    tx: 0xe000,
    ..OLD_PLACES
};

const LATEST_PLACES: Places = Places {
    rx: 0xc000,
    tx: 0xe000,
    cause: 0x1500,
    allow: 0x1508,
    forbid: 0x150c,
};

pub struct Nic {
    registers: usize,
    places: &'static Places,
    is_new: bool,
    memory: Box<Memory>,
    mac: MacAddr,
    has_interrupts: bool,
    next_rx: usize,
    next_tx: usize,
}

pub fn start(device: &pci::PciDevice) -> Result<Box<dyn Card>, &'static str> {
    let physical = device.memory_bar(0).ok_or("it has no memory")?;
    pci::enable_bus_master(device);
    let registers = paging::map_device(physical, REGISTERS_SIZE, DeviceMemory::Uncached)
        .map_err(|_| "its memory cannot be mapped")?;
    let places = match device.device_id {
        id if NEW.contains(&id) => &NEW_PLACES,
        id if LATEST.contains(&id) => &LATEST_PLACES,
        _ => &OLD_PLACES,
    };
    let mut nic = Nic {
        registers,
        places,
        is_new: places.rx != OLD_PLACES.rx,
        // SAFETY: all fields are integers, for which zero is valid.
        memory: unsafe { Box::<Memory>::new_zeroed().assume_init() },
        mac: MacAddr([0; 6]),
        has_interrupts: false,
        next_rx: 0,
        next_tx: 0,
    };
    // The firmware may have set an address that the card does not know after a reset.
    let before = nic.address();
    nic.reset()?;
    nic.mac = nic
        .address()
        .or(before)
        .ok_or("it has no hardware address")?;
    nic.set_address();
    nic.start_link();
    nic.start_queues()?;
    nic.has_interrupts = device.enable_messages(crate::net::card_interrupt);
    Ok(Box::new(nic))
}

impl Nic {
    /// The hardware address in use, if it is one.
    fn address(&self) -> Option<MacAddr> {
        let [a, b, c, d] = self.read(ADDRESS_LOW).to_le_bytes();
        let [e, f, ..] = self.read(ADDRESS_HIGH).to_le_bytes();
        let mac = [a, b, c, d, e, f];
        // The lowest bit of the first byte is for groups.
        let is_valid = mac != [0; 6] && a & 1 == 0;
        is_valid.then_some(MacAddr(mac))
    }

    fn set_address(&self) {
        const VALID: u32 = 1 << 31;
        let [a, b, c, d, e, f] = self.mac.0;
        self.write(ADDRESS_LOW, u32::from_le_bytes([a, b, c, d]));
        self.write(ADDRESS_HIGH, u32::from_le_bytes([e, f, 0, 0]) | VALID);
    }

    fn quiet(&self) {
        self.write(self.places.forbid, u32::MAX);
        self.write(RX_CONTROL, 0);
        self.write(TX_CONTROL, PAD_SHORT);
        let _ = self.read(STATUS);
    }

    fn reset(&self) -> Result<(), &'static str> {
        if self.read(STATUS) == u32::MAX {
            return Err("it does not answer");
        }
        self.quiet();
        // What is on its way to memory arrives in this time.
        tsc::delay_us(10_000);
        self.write(CONTROL, self.read(CONTROL) | RESET);
        // Some do not answer at all until they are done.
        tsc::delay_us(20_000);
        let is_done = || self.read(CONTROL) & RESET == 0;
        if !sched::poll_until(500, is_done) {
            return Err("it does not reset");
        }
        self.quiet();
        let _ = self.read(self.places.cause);
        Ok(())
    }

    fn start_link(&self) {
        let control = self.read(CONTROL);
        let detects = if self.is_new { 0 } else { DETECT_SPEED };
        let cleared = FORCE_SPEED | INVERT_LINK | PHY_RESET | DETECT_SPEED;
        self.write(CONTROL, control & !cleared | LINK_WANTED | detects);
        self.wake_phy();
    }

    /// Lets the part that drives the cable find out what is at the other end. The firmware
    /// may have turned it off to save power.
    fn wake_phy(&self) {
        // Where it is depends on the chip.
        let is_there = |place: &u32| {
            let name = self.ask_phy(PHY_READ | place << 21 | PHY_NAME << 16);
            name.is_some_and(|name| !matches!(name, 0 | 0xffff))
        };
        let Some(place) = [1, 0, 2].into_iter().find(is_there) else {
            return;
        };
        let Some(control) = self.ask_phy(PHY_READ | place << 21) else {
            return;
        };
        // The older ones do this by themselves after a reset, and some of them share this
        // part with the firmware.
        if self.is_new || control & PHY_POWER_DOWN != 0 {
            let control = control & !PHY_POWER_DOWN | PHY_NEGOTIATE;
            self.ask_phy(PHY_WRITE | place << 21 | control);
        }
    }

    /// Reads or writes a register of the part that drives the cable.
    fn ask_phy(&self, request: u32) -> Option<u32> {
        self.write(PHY, request);
        let is_ready = sched::poll_until(20, || self.read(PHY) & PHY_READY != 0);
        let answer = self.read(PHY);
        (is_ready && answer & PHY_ERROR == 0).then_some(answer & 0xffff)
    }

    fn start_queues(&mut self) -> Result<(), &'static str> {
        for index in 0..128 {
            self.write(MULTICAST + index * 4, 0);
        }
        for index in 0..RX_BUFFERS {
            self.give_rx_buffer(index);
        }
        let Places { rx, tx, .. } = *self.places;
        for (queue, ring, bytes) in [
            (rx, physical(&self.memory.rx), size_of_val(&self.memory.rx)),
            (tx, physical(&self.memory.tx), size_of_val(&self.memory.tx)),
        ] {
            self.write(queue + RING_LOW, ring as u32);
            self.write(queue + RING_HIGH, (ring >> 32) as u32);
            self.write(queue + RING_BYTES, bytes as u32);
            self.write(queue + HEAD, 0);
            self.write(queue + TAIL, 0);
        }
        self.write(TX_GAP, GAPS);
        self.write(TX_CONTROL, ENABLE | PAD_SHORT | COLLISIONS);
        if self.is_new {
            self.write(rx + BUFFER_KIND, ONE_BUFFER);
        }
        let accepted = ACCEPT_BROADCAST | ACCEPT_MULTICAST;
        self.write(RX_CONTROL, ENABLE | accepted | STRIP_CHECKSUM);
        if self.is_new {
            for queue in [rx, tx] {
                let control = self.read(queue + QUEUE_CONTROL);
                self.write(queue + QUEUE_CONTROL, control | QUEUE_ENABLE);
                let is_on = || self.read(queue + QUEUE_CONTROL) & QUEUE_ENABLE != 0;
                if !sched::poll_until(20, is_on) {
                    return Err("its queues do not start");
                }
            }
        }
        self.write(rx + TAIL, RX_BUFFERS as u32 - 1);
        Ok(())
    }

    /// Prepares a descriptor. The card gets it when the tail moves behind it.
    fn give_rx_buffer(&mut self, index: usize) {
        let descriptor = Descriptor {
            address: physical(&self.memory.rx_data[index]),
            low: 0,
            high: 0,
        };
        // SAFETY: a valid descriptor that the driver owns.
        unsafe { ptr::write_volatile(&mut self.memory.rx[index], descriptor) };
        compiler_fence(Ordering::Release);
    }

    /// The state and the length of what has arrived in a buffer.
    fn arrived(&self, index: usize) -> Option<(u32, usize)> {
        // SAFETY: a valid descriptor that the card may change at any time.
        let Descriptor { low, high, .. } = unsafe { ptr::read_volatile(&self.memory.rx[index]) };
        let (state, length) = if self.is_new {
            (low, high)
        } else {
            (high, low)
        };
        compiler_fence(Ordering::Acquire);
        (state & DONE != 0).then_some((state, (length & 0xffff) as usize))
    }

    fn read(&self, register: usize) -> u32 {
        // SAFETY: `start` mapped the registers, and `register` is one of them.
        unsafe { ptr::read_volatile((self.registers + register) as *const u32) }
    }

    fn write(&self, register: usize, value: u32) {
        // SAFETY: as in `read`.
        unsafe { ptr::write_volatile((self.registers + register) as *mut u32, value) }
    }
}

impl Card for Nic {
    fn mac(&self) -> MacAddr {
        self.mac
    }

    fn has_link(&self) -> bool {
        self.read(STATUS) & LINK_UP != 0
    }

    fn transmit(&mut self, frame: &EthernetFrame) -> bool {
        let length = HEADER + frame.payload.len();
        let index = self.next_tx;
        if length > MAX_FRAME {
            return true;
        }
        // SAFETY: a valid descriptor that the card may change at any time.
        let old = unsafe { ptr::read_volatile(&self.memory.tx[index]) };
        // An address means that it was in use before.
        if old.address != 0 && old.high & DONE == 0 {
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
        let address = physical(data);

        let (kind, total) = match self.is_new {
            true => (NEW_DATA, (sent as u32) << 14),
            false => (0, 0),
        };
        let descriptor = Descriptor {
            address,
            low: SEND | kind | sent as u32,
            high: total,
        };
        // SAFETY: a valid descriptor that the driver owns until the tail moves.
        unsafe { ptr::write_volatile(&mut self.memory.tx[index], descriptor) };
        self.next_tx = (index + 1) % TX_BUFFERS;
        compiler_fence(Ordering::Release);
        self.write(self.places.tx + TAIL, self.next_tx as u32);
        true
    }

    fn receive(&mut self) -> Option<EthernetFrame> {
        // At most one round, so that a flood of bad frames cannot keep us here.
        for _ in 0..RX_BUFFERS {
            let index = self.next_rx;
            let (state, length) = self.arrived(index)?;
            let errors = if self.is_new {
                // Only the one of the frame itself. The others are about its contents.
                state >> 31 != 0
            } else {
                // The checksum, a symbol, the sequence, or the data itself.
                state >> 8 & 0x97 != 0
            };
            let is_valid =
                state & END_OF_FRAME != 0 && !errors && (HEADER..=BUFFER_SIZE).contains(&length);
            let frame = is_valid
                .then(|| EthernetFrame::parse(&self.memory.rx_data[index][..length]))
                .flatten();
            self.give_rx_buffer(index);
            self.write(self.places.rx + TAIL, index as u32);
            self.next_rx = (index + 1) % RX_BUFFERS;
            if frame.is_some() {
                return frame;
            }
        }
        None
    }

    fn has_interrupts(&self) -> bool {
        self.has_interrupts
    }

    fn listen(&mut self, is_wanted: bool) -> bool {
        if is_wanted && self.has_interrupts {
            // Reading forgets what has happened. All after this counts as new.
            let _ = self.read(self.places.cause);
            self.write(self.places.allow, EVENTS);
        } else {
            self.write(self.places.forbid, u32::MAX);
        }
        self.arrived(self.next_rx).is_some()
    }
}

impl Drop for Nic {
    /// The card must not write to the memory once it is freed.
    fn drop(&mut self) {
        self.quiet();
        tsc::delay_us(10_000);
        self.write(CONTROL, self.read(CONTROL) | RESET);
        tsc::delay_us(20_000);
    }
}

fn physical<T>(value: &T) -> u64 {
    virt_to_phys(ptr::from_ref(value) as usize) as u64
}
