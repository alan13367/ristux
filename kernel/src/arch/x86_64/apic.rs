//! Local APIC and I/O APIC: the interrupt controllers of every modern PC.

use core::{
    ptr,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use super::tsc;
use crate::{
    acpi,
    memory::paging::{self, DeviceMemory},
};

const IA32_APIC_BASE: u32 = 0x1b;
const APIC_ENABLE: u64 = 1 << 11;
const X2APIC_ENABLE: u64 = 1 << 10;
const APIC_BASE_MASK: u64 = 0x000f_ffff_ffff_f000;

const ID: usize = 0x20;
const TASK_PRIORITY: usize = 0x80;
const END_OF_INTERRUPT: usize = 0xb0;
const SPURIOUS: usize = 0xf0;
pub const ICR_LOW: usize = 0x300;
pub const ICR_HIGH: usize = 0x310;
const LVT_TIMER: usize = 0x320;
const LVT_LINT0: usize = 0x350;
const TIMER_INITIAL: usize = 0x380;
const TIMER_CURRENT: usize = 0x390;
const TIMER_DIVIDE: usize = 0x3e0;

const SOFTWARE_ENABLE: u32 = 1 << 8;
pub const SPURIOUS_VECTOR: u8 = 0xff;
const MASKED: u32 = 1 << 16;
const DIVIDE_BY_16: u32 = 0b0011;

const MADT_IO_APIC: u8 = 1;
const MADT_OVERRIDE: u8 = 2;
const MADT_UNMASKABLE: u8 = 4;
const IO_APIC_VERSION: u32 = 1;
const IO_APIC_REDIRECTION: u32 = 0x10;

/// Virtual address of the registers. Each CPU sees its own at this address.
static LOCAL: AtomicUsize = AtomicUsize::new(0);

/// Reads a local APIC register. Only 32-bit accesses are defined.
pub fn read(register: usize) -> u32 {
    match LOCAL.load(Ordering::Acquire) {
        0 => 0,
        // SAFETY: the registers are mapped there.
        base => unsafe { ptr::read_volatile((base + register) as *const u32) },
    }
}

pub fn write(register: usize, value: u32) {
    let base = LOCAL.load(Ordering::Acquire);
    if base != 0 {
        // SAFETY: the registers are mapped there.
        unsafe { ptr::write_volatile((base + register) as *mut u32, value) };
    }
}

pub fn is_mapped() -> bool {
    LOCAL.load(Ordering::Acquire) != 0
}

pub fn id() -> u32 {
    read(ID) >> 24
}

pub fn end_of_interrupt() {
    write(END_OF_INTERRUPT, 0);
}

/// Maps and enables this CPU's local APIC.
pub fn init_local() -> bool {
    let physical = enable();
    match paging::map_device(physical, 4096, DeviceMemory::Uncached) {
        Ok(base) => LOCAL.store(base, Ordering::Release),
        Err(err) => {
            crate::println!("Local APIC mapping failed: {}", err);
            return false;
        }
    }
    accept_interrupts();
    accept_unmaskable();
    true
}

/// Enables the local APIC of an application processor.
pub fn init_ap() {
    enable();
    accept_interrupts();
}

fn accept_interrupts() {
    write(TASK_PRIORITY, 0);
    write(SPURIOUS, SOFTWARE_ENABLE | u32::from(SPURIOUS_VECTOR));
}

/// The first CPU gets the interrupts that cannot be turned off, at the input of its APIC
/// that the firmware names.
fn accept_unmaskable() {
    for (kind, entry) in acpi::madt_entries() {
        if kind != MADT_UNMASKABLE || entry.len() < 6 {
            continue;
        }
        let flags = acpi::read_u16(entry, 3).unwrap_or(0);
        let active_low = u32::from(flags & 0b11 == 0b11) << 13;
        let input = usize::from(entry[5] & 1);
        write(LVT_LINT0 + 0x10 * input, DELIVERY_UNMASKABLE | active_low);
        return;
    }
}

/// Turns the local APIC on in memory-mapped mode and returns its address.
fn enable() -> usize {
    let mut value = paging::read_msr(IA32_APIC_BASE);
    if value & X2APIC_ENABLE != 0 {
        // Firmware may hand over in x2APIC mode, which can only be left by
        // turning the APIC off first.
        value &= !(APIC_ENABLE | X2APIC_ENABLE);
        paging::write_msr(IA32_APIC_BASE, value);
    }
    paging::write_msr(IA32_APIC_BASE, value | APIC_ENABLE);
    (value & APIC_BASE_MASK) as usize
}

const DELIVERY_PENDING: u32 = 1 << 12;
const LEVEL_ASSERT: u32 = 1 << 14;
const TRIGGER_LEVEL: u32 = 1 << 15;
const DELIVERY_UNMASKABLE: u32 = 0b100 << 8;
const DELIVERY_INIT: u32 = 0b101 << 8;
const DELIVERY_STARTUP: u32 = 0b110 << 8;

/// Interrupts another CPU. Interrupts must be off here, because sending takes two steps.
pub fn send_interrupt(apic_id: u32, vector: u8) {
    send(apic_id, LEVEL_ASSERT | u32::from(vector));
}

/// Interrupts another CPU even if it has turned interrupts off.
pub fn send_unmaskable(apic_id: u32) {
    send(apic_id, DELIVERY_UNMASKABLE | LEVEL_ASSERT);
}

/// Interrupts this CPU, soon after interrupts are on. In contrast to `send_interrupt`, this
/// may come between the two steps of another one.
pub fn interrupt_self(vector: u8) {
    const TO_SELF: u32 = 0b01 << 18;
    write(ICR_LOW, TO_SELF | LEVEL_ASSERT | u32::from(vector));
}

/// Resets another CPU.
pub fn send_init(apic_id: u32) {
    send(apic_id, DELIVERY_INIT | LEVEL_ASSERT | TRIGGER_LEVEL);
}

/// Lets a CPU that was reset run the code in this page of memory.
pub fn send_startup(apic_id: u32, page: u8) {
    send(apic_id, DELIVERY_STARTUP | u32::from(page));
}

fn send(apic_id: u32, command: u32) {
    // The previous one could still be on its way.
    while read(ICR_LOW) & DELIVERY_PENDING != 0 {
        core::hint::spin_loop();
    }
    write(ICR_HIGH, apic_id << 24);
    write(ICR_LOW, command);
}

/// How fast the timers count, in Hz. It is the same for all CPUs.
static TIMER_RATE: AtomicU64 = AtomicU64::new(0);

/// Measures how fast the timer counts. Needs a running TSC clock.
pub fn measure_timer() -> bool {
    write(TIMER_DIVIDE, DIVIDE_BY_16);
    write(LVT_TIMER, MASKED);
    write(TIMER_INITIAL, u32::MAX);
    tsc::delay_us(10_000);
    let rate = u64::from(u32::MAX - read(TIMER_CURRENT)) * 100;
    write(TIMER_INITIAL, 0);
    TIMER_RATE.store(rate, Ordering::Relaxed);
    crate::println!("Local APIC timer: {} kHz.", rate / 1000);
    rate >= 100_000
}

/// Prepares the timer of this CPU for `set_timer`.
pub fn init_timer(vector: u8) {
    write(TIMER_DIVIDE, DIVIDE_BY_16);
    write(LVT_TIMER, u32::from(vector));
}

/// Interrupts this CPU once, after so many nanoseconds or somewhat earlier if that is
/// long. Replaces what was set before.
pub fn set_timer(nanos: u64) {
    const LONGEST: u64 = 1_000_000_000;
    let rate = TIMER_RATE.load(Ordering::Relaxed);
    let count = nanos.min(LONGEST) * rate / LONGEST + 1;
    write(TIMER_INITIAL, count.min(u32::MAX.into()) as u32);
}

/// Where an interrupt enters an I/O APIC.
#[derive(Clone, Copy)]
pub struct Input {
    base: usize,
    register: u32,
}

impl Input {
    pub fn mask(self) {
        io_write(self.base, self.register, MASKED);
    }
}

/// Sends a legacy ISA interrupt to this CPU through the I/O APIC.
pub fn route_isa_irq(irq: u8, vector: u8) -> bool {
    route(irq, vector, 0).is_some()
}

/// Sends the interrupt for power events to this CPU. Several devices can share it, so its
/// line stays low as long as one of them wants something.
pub fn route_power_irq(irq: u8, vector: u8) -> Option<Input> {
    route(irq, vector, 0b1111)
}

/// `usual` has the flags for what the firmware leaves open.
fn route(irq: u8, vector: u8, usual: u16) -> Option<Input> {
    // Interrupts keep their number unless the firmware says otherwise.
    let (gsi, flags) = acpi::madt_entries()
        .filter(|(kind, entry)| *kind == MADT_OVERRIDE && entry.len() >= 10 && entry[3] == irq)
        .find_map(|(_, entry)| Some((acpi::read_u32(entry, 4)?, acpi::read_u16(entry, 8)?)))
        .unwrap_or((u32::from(irq), 0));
    let is_set = |mask: u16| match flags & mask {
        0 => usual & mask != 0,
        flags => flags == mask,
    };
    let (active_low, level) = (is_set(0b11), is_set(0b1100));

    for (kind, entry) in acpi::madt_entries() {
        let (Some(address), Some(first)) = (acpi::read_u32(entry, 4), acpi::read_u32(entry, 8))
        else {
            continue;
        };
        if kind != MADT_IO_APIC || gsi < first {
            continue;
        }
        let Ok(base) = paging::map_device(address as usize, 4096, DeviceMemory::Uncached) else {
            continue;
        };
        let last_pin = io_read(base, IO_APIC_VERSION) >> 16 & 0xff;
        let pin = gsi - first;
        if pin > last_pin {
            continue;
        }
        let low = u32::from(vector) | u32::from(active_low) << 13 | u32::from(level) << 15;
        let register = IO_APIC_REDIRECTION + pin * 2;
        io_write(base, register, MASKED);
        io_write(base, register + 1, id() << 24);
        io_write(base, register, low);
        // The old interrupt controllers are no longer used.
        write(LVT_LINT0, MASKED);
        crate::println!("IRQ {} routed through the I/O APIC, input {}.", irq, gsi);
        return Some(Input { base, register });
    }
    None
}

fn io_read(base: usize, register: u32) -> u32 {
    // SAFETY: the callers have mapped the registers there.
    unsafe {
        ptr::write_volatile(base as *mut u32, register);
        ptr::read_volatile((base + 0x10) as *const u32)
    }
}

fn io_write(base: usize, register: u32, value: u32) {
    // SAFETY: as above.
    unsafe {
        ptr::write_volatile(base as *mut u32, register);
        ptr::write_volatile((base + 0x10) as *mut u32, value);
    }
}
