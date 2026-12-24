//! VirtIO network cards with the old interface, as QEMU offers them.

use alloc::{boxed::Box, vec::Vec};
use core::{
    ptr,
    sync::atomic::{Ordering, compiler_fence, fence},
};

use super::pci;
use crate::{
    arch::x86_64::port,
    memory::paging::virt_to_phys,
    net::{EthernetFrame, MacAddr},
};

const VENDOR: u16 = 0x1af4;
const DEVICE: u16 = 0x1000;

// I/O ports of the card
const GUEST_FEATURES: u16 = 0x04;
const QUEUE_ADDRESS: u16 = 0x08;
const QUEUE_SIZE: u16 = 0x0c;
const QUEUE_SELECT: u16 = 0x0e;
const QUEUE_NOTIFY: u16 = 0x10;
const STATUS: u16 = 0x12;
const MAC: u16 = 0x14;
/// Only while the card sends messages: which one is for the selected queue. This moves
/// `MAC`.
const QUEUE_MESSAGE: u16 = 0x16;
const NO_MESSAGE: u16 = 0xffff;

const ACKNOWLEDGE: u8 = 1;
const DRIVER: u8 = 2;
const DRIVER_OK: u8 = 4;

const RX: u16 = 0;
const TX: u16 = 1;

const CARD_WRITES: u16 = 2;
/// The queue goes on with another descriptor.
const NEXT: u16 = 1;
/// In a queue: this end does not want to be told.
const QUIET: u16 = 1;

/// The only size that QEMU uses. The layout of a queue depends on it.
const SIZE: usize = 256;
/// Without interrupts, the queue must hold what arrives in 10 ms.
const RX_BUFFERS: usize = SIZE;
/// A frame takes two descriptors: one for the header of VirtIO, one for itself.
const TX_BUFFERS: usize = SIZE / 2;
const BUFFER_SIZE: usize = 2048;
const VIRTIO_HEADER: usize = 10;
const HEADER: usize = 14;

#[repr(C)]
#[derive(Clone, Copy)]
struct Descriptor {
    address: u64,
    len: u32,
    flags: u16,
    next: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Used {
    id: u32,
    len: u32,
}

/// The layout that the old interface requires.
#[repr(C, align(4096))]
struct Queue {
    descriptors: [Descriptor; SIZE],
    /// What this end offers: chains of descriptors, by their first one.
    offered_flags: u16,
    offered_count: u16,
    offered: [u16; SIZE],
    used: UsedRing,
}

#[repr(C, align(4096))]
struct UsedRing {
    /// What the card has finished.
    flags: u16,
    count: u16,
    entries: [Used; SIZE],
}

/// Memory shared with the card. Zeroed heap memory is physically contiguous.
#[repr(C)]
struct Memory {
    rx: Queue,
    tx: Queue,
    rx_data: [[u8; BUFFER_SIZE]; RX_BUFFERS],
    tx_data: [[u8; BUFFER_SIZE]; TX_BUFFERS],
    /// Always zero: the card has nothing to do besides sending.
    tx_header: [u8; VIRTIO_HEADER],
}

impl Queue {
    fn offer(&mut self, head: usize) {
        let count = self.offered_count;
        self.offered[usize::from(count) % SIZE] = head as u16;
        // The card must see the entry before the count. x86 keeps the order of writes.
        compiler_fence(Ordering::Release);
        // SAFETY: a valid field, which the card may read at any time.
        unsafe { ptr::write_volatile(&mut self.offered_count, count.wrapping_add(1)) };
    }

    /// Whether the card wants to be told about new entries.
    fn wants_notice(&self) -> bool {
        // The new count must be visible before this looks at the flags.
        fence(Ordering::SeqCst);
        // SAFETY: a valid field, which the card may change at any time.
        unsafe { ptr::read_volatile(&self.used.flags) & QUIET == 0 }
    }

    /// The next finished chain after the first `seen`, and how much the card wrote.
    fn finished(&self, seen: u16) -> Option<(usize, usize)> {
        // SAFETY: a valid field, which the card may change at any time.
        let count = unsafe { ptr::read_volatile(&self.used.count) };
        if count == seen {
            return None;
        }
        compiler_fence(Ordering::Acquire);
        let entry = &self.used.entries[usize::from(seen) % SIZE];
        // SAFETY: the card has finished this entry.
        let entry = unsafe { ptr::read_volatile(entry) };
        Some((entry.id as usize, entry.len as usize))
    }
}

pub struct Nic {
    ports: u16,
    mac: MacAddr,
    memory: Box<Memory>,
    has_interrupts: bool,
    rx_seen: u16,
    tx_seen: u16,
    /// Buffers that are not on their way.
    free: Vec<usize>,
}

pub fn probe() -> Option<Nic> {
    let device = pci::find_device(VENDOR, DEVICE)?;
    if device.bar0 & 1 == 0 {
        return None;
    }
    pci::enable_bus_master(&device);
    let ports = (device.bar0 & !3) as u16;
    // SAFETY: these ports belong to the card, and nobody else uses it.
    let nic = unsafe { Nic::new(ports, &device) }?;
    crate::println!(
        "VirtIO network card {}, {}.",
        nic.mac,
        super::interrupt_name(nic.has_interrupts)
    );
    Some(nic)
}

impl Nic {
    /// # Safety
    /// The ports must belong to a VirtIO network card that nothing else uses.
    unsafe fn new(ports: u16, device: &pci::PciDevice) -> Option<Self> {
        // SAFETY: all fields are integers, for which zero is valid.
        let mut memory = unsafe { Box::<Memory>::new_zeroed().assume_init() };
        let mut mac = [0; 6];
        let mut has_interrupts;
        // SAFETY: as the caller promises.
        unsafe {
            port::outb(ports + STATUS, 0);
            port::outb(ports + STATUS, ACKNOWLEDGE);
            port::outb(ports + STATUS, ACKNOWLEDGE | DRIVER);
            port::outl(ports + GUEST_FEATURES, 0);
            for (offset, byte) in (0..).zip(&mut mac) {
                *byte = port::inb(ports + MAC + offset);
            }
            has_interrupts = device.enable_messages(crate::net::card_interrupt);
            for (queue, address) in [
                (RX, virt_to_phys(&raw const memory.rx as usize)),
                (TX, virt_to_phys(&raw const memory.tx as usize)),
            ] {
                port::outw(ports + QUEUE_SELECT, queue);
                if usize::from(port::inw(ports + QUEUE_SIZE)) != SIZE {
                    crate::println!("VirtIO network card: unknown size of a queue.");
                    port::outb(ports + STATUS, 0);
                    return None;
                }
                port::outl(ports + QUEUE_ADDRESS, (address / 4096) as u32);
                if has_interrupts {
                    let message = if queue == RX { 0 } else { NO_MESSAGE };
                    port::outw(ports + QUEUE_MESSAGE, message);
                    has_interrupts = port::inw(ports + QUEUE_MESSAGE) == message;
                }
            }
        }
        memory.rx.offered_flags = QUIET;
        memory.tx.offered_flags = QUIET;
        for index in 0..RX_BUFFERS {
            memory.rx.descriptors[index] = Descriptor {
                address: virt_to_phys(memory.rx_data[index].as_ptr() as usize) as u64,
                len: BUFFER_SIZE as u32,
                flags: CARD_WRITES,
                next: 0,
            };
            memory.rx.offer(index);
        }
        let header = virt_to_phys(memory.tx_header.as_ptr() as usize) as u64;
        for index in 0..TX_BUFFERS {
            memory.tx.descriptors[2 * index] = Descriptor {
                address: header,
                len: VIRTIO_HEADER as u32,
                flags: NEXT,
                next: (2 * index + 1) as u16,
            };
            memory.tx.descriptors[2 * index + 1].address =
                virt_to_phys(memory.tx_data[index].as_ptr() as usize) as u64;
        }
        // SAFETY: as the caller promises. The queues are ready.
        unsafe {
            port::outb(ports + STATUS, ACKNOWLEDGE | DRIVER | DRIVER_OK);
            port::outw(ports + QUEUE_NOTIFY, RX);
        }
        Some(Self {
            ports,
            mac: MacAddr(mac),
            memory,
            has_interrupts,
            rx_seen: 0,
            tx_seen: 0,
            free: (0..TX_BUFFERS).collect(),
        })
    }

    pub fn mac(&self) -> MacAddr {
        self.mac
    }

    /// Queues a frame. Returns false if the queue is full. A frame that is too long is
    /// lost.
    pub fn transmit(&mut self, frame: &EthernetFrame) -> bool {
        let len = HEADER + frame.payload.len();
        if len > BUFFER_SIZE {
            return true;
        }
        while let Some((head, _)) = self.memory.tx.finished(self.tx_seen) {
            self.tx_seen = self.tx_seen.wrapping_add(1);
            if head / 2 < TX_BUFFERS {
                self.free.push(head / 2);
            }
        }
        let Some(index) = self.free.pop() else {
            return false;
        };
        let data = &mut self.memory.tx_data[index];
        data[..6].copy_from_slice(&frame.dst.0);
        data[6..12].copy_from_slice(&frame.src.0);
        data[12..HEADER].copy_from_slice(&frame.ethertype.to_be_bytes());
        data[HEADER..len].copy_from_slice(&frame.payload);
        self.memory.tx.descriptors[2 * index + 1].len = len as u32;
        self.memory.tx.offer(2 * index);
        self.notify(TX);
        true
    }

    pub fn receive(&mut self) -> Option<EthernetFrame> {
        // At most one round, so that a flood of bad frames cannot keep us here.
        for _ in 0..RX_BUFFERS {
            let (index, len) = self.memory.rx.finished(self.rx_seen)?;
            self.rx_seen = self.rx_seen.wrapping_add(1);
            let Some(buffer) = self.memory.rx_data.get(index) else {
                continue;
            };
            let frame = buffer
                .get(VIRTIO_HEADER..len)
                .and_then(EthernetFrame::parse);
            self.memory.rx.offer(index);
            self.notify(RX);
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
        let flags = if is_wanted && self.has_interrupts {
            0
        } else {
            QUIET
        };
        // SAFETY: a valid field, which the card may read at any time.
        unsafe { ptr::write_volatile(&mut self.memory.rx.offered_flags, flags) };
        // The card must see this before this end looks for the last time.
        fence(Ordering::SeqCst);
        self.memory.rx.finished(self.rx_seen).is_some()
    }

    fn notify(&self, queue: u16) {
        let memory = if queue == RX {
            &self.memory.rx
        } else {
            &self.memory.tx
        };
        if memory.wants_notice() {
            // SAFETY: the port belongs to the card.
            unsafe { port::outw(self.ports + QUEUE_NOTIFY, queue) };
        }
    }
}
