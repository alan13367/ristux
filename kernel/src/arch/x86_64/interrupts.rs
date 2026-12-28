use alloc::string::String;
use core::{
    fmt::Write,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use crate::{config, sched::MAX_CPUS, sync::spinlock::SpinLock};

use super::{apic, instructions, port, tsc};

pub const PIC_1_OFFSET: u8 = 32;
pub const TIMER_VECTOR: u8 = PIC_1_OFFSET;
pub const KEYBOARD_VECTOR: u8 = PIC_1_OFFSET + 1;
pub const SERIAL_VECTOR: u8 = PIC_1_OFFSET + 4;

const PIC_1_COMMAND: u16 = 0x20;
const PIC_1_DATA: u16 = 0x21;
const PIC_2_COMMAND: u16 = 0xa0;
const PIC_2_DATA: u16 = 0xa1;
const PIC_EOI: u8 = 0x20;

const PIT_COMMAND: u16 = 0x43;
const PIT_CHANNEL_0: u16 = 0x40;
const PIT_BASE_FREQUENCY: u32 = 1_193_182;

static TIMER_TICKS: AtomicU64 = AtomicU64::new(0);
/// Whether interrupts come through the APICs rather than the old PICs.
static USING_APIC: AtomicBool = AtomicBool::new(false);

pub fn init() {
    instructions::disable_interrupts();
    // Move the PICs away from the CPU exception vectors even if they are not
    // used, because they can still raise spurious interrupts.
    // SAFETY: nobody else uses the controllers, and interrupts are off.
    unsafe {
        remap_pic();
    }
    let clock = tsc::init();
    let local_apic = apic::init_local();
    if clock && local_apic && apic::route_isa_irq(1, KEYBOARD_VECTOR) && apic::measure_timer() {
        apic::init_timer(TIMER_VECTOR);
        apic::set_timer(0);
        USING_APIC.store(true, Ordering::Release);
        apic::route_isa_irq(4, SERIAL_VECTOR);
        crate::println!("Interrupts: APIC timer and keyboard enabled.");
    } else {
        // SAFETY: as above.
        unsafe {
            init_pit(config::PIT_TARGET_HZ);
            unmask_irq(0);
            unmask_irq(1);
            unmask_irq(4);
        }
        crate::println!("PIC remapped; PIT and keyboard interrupts enabled.");
    }
    crate::drivers::ps2::init();
    crate::drivers::serial::start_terminal();
    instructions::enable_interrupts();
}

/// Whether interrupts come through the APICs, so that CPUs can interrupt each other.
pub fn uses_apic() -> bool {
    USING_APIC.load(Ordering::Acquire)
}

/// Interrupts this CPU after so many nanoseconds. The old timer cannot do that, and
/// interrupts all the time instead.
pub fn set_timer(nanos: u64) {
    if uses_apic() {
        apic::set_timer(nanos);
    }
}

pub fn timer_interrupt(is_in_kernel: bool) {
    note(Source::Timer);
    TIMER_TICKS.fetch_add(1, Ordering::Relaxed);
    crate::sched::handle_timer(is_in_kernel);
    end_of_interrupt(0);
}

pub fn keyboard_interrupt() {
    note(Source::Keyboard);
    crate::drivers::ps2::interrupt();
    end_of_interrupt(1);
}

pub fn serial_interrupt() {
    note(Source::Serial);
    let mut buffer = [0; 64];
    // The interrupt comes back only if nothing is left.
    loop {
        let count = crate::drivers::serial::receive(&mut buffer);
        if count == 0 {
            break;
        }
        crate::tty::input_serial(&buffer[..count]);
    }
    end_of_interrupt(4);
}

/// The time since the start, in ticks of 10 ms.
pub fn timer_ticks() -> u64 {
    // Without that clock, the old timer counts them. It is the only one then.
    tsc::elapsed(config::PIT_TARGET_HZ.into())
        .unwrap_or_else(|| TIMER_TICKS.load(Ordering::Relaxed))
}

/// Vectors for devices that send messages instead of using a wire.
pub const FIRST_DEVICE_VECTOR: u8 = 0x40;
pub const DEVICE_VECTOR_COUNT: usize = 16;

type Handler = fn();
/// With whom each is for.
static HANDLERS: SpinLock<[Option<(Handler, Owner)>; DEVICE_VECTOR_COUNT]> =
    SpinLock::new([None; DEVICE_VECTOR_COUNT]);

#[derive(Clone, Copy)]
pub enum Owner {
    /// A device on a PCI bus: its bus, slot, and function.
    Pci(u8, u8, u8),
    Named(&'static str),
}

/// What interrupts a CPU, apart from devices with vectors of their own.
#[derive(Clone, Copy)]
pub enum Source {
    Timer,
    Keyboard,
    Serial,
    /// Another CPU wants this one to choose again who runs.
    Choice,
    /// Another CPU has changed page tables.
    Flush,
}

const SOURCES: usize = 5;

/// How often each happened on one CPU. Only that one writes here.
#[repr(align(64))]
struct Counts([AtomicU64; SOURCES + DEVICE_VECTOR_COUNT]);

static COUNTS: [Counts; MAX_CPUS] =
    [const { Counts([const { AtomicU64::new(0) }; SOURCES + DEVICE_VECTOR_COUNT]) }; MAX_CPUS];

fn add(index: usize) {
    let count = &COUNTS[crate::sched::current_cpu()].0[index];
    // Interrupts are off, so nothing comes in between.
    count.store(count.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
}

pub fn note(source: Source) {
    add(source as usize);
}

/// How many there were from devices and timers.
pub fn count() -> u64 {
    let of_cpu = |counts: &Counts| {
        let counts = counts.0.iter().enumerate();
        let counts = counts
            .filter(|(at, _)| ![Source::Choice as usize, Source::Flush as usize].contains(at));
        counts
            .map(|(_, count)| count.load(Ordering::Relaxed))
            .sum::<u64>()
    };
    COUNTS.iter().map(of_cpu).sum()
}

/// The text of `/proc/interrupts`.
pub fn describe() -> String {
    let cpus = crate::sched::cpu_count();
    let mut text = String::from("     ");
    for cpu in 0..cpus {
        let _ = write!(text, "{:>11}", alloc::format!("CPU{cpu}"));
    }
    text.push('\n');
    let mut line = |name: &str, index: usize, about: &str| {
        let _ = write!(text, "{name:>4}:");
        for counts in &COUNTS[..cpus] {
            let _ = write!(text, " {:>10}", counts.0[index].load(Ordering::Relaxed));
        }
        let _ = writeln!(text, "   {about}");
    };
    line("1", Source::Keyboard as usize, "IO-APIC  keyboard");
    line("4", Source::Serial as usize, "IO-APIC  serial port");
    let owners = HANDLERS
        .lock()
        .map(|handler| handler.map(|(_, owner)| owner));
    for (index, owner) in owners.into_iter().enumerate() {
        let Some(owner) = owner else { continue };
        let about = match owner {
            Owner::Pci(bus, slot, function) => {
                alloc::format!("PCI-MSI  0000:{bus:02x}:{slot:02x}.{function}")
            }
            Owner::Named(name) => alloc::format!("IO-APIC  {name}"),
        };
        let number = usize::from(FIRST_DEVICE_VECTOR) + index;
        line(&alloc::format!("{number}"), SOURCES + index, &about);
    }
    line("LOC", Source::Timer as usize, "Local timer interrupts");
    line("RES", Source::Choice as usize, "Rescheduling interrupts");
    line("TLB", Source::Flush as usize, "TLB shootdowns");
    text
}

/// Finds a vector for a device. `handler` then runs for each of its interrupts, with
/// interrupts off. Returns nothing if this computer cannot do that.
pub fn register(handler: Handler, owner: Owner) -> Option<u8> {
    if !uses_apic() {
        return None;
    }
    let mut handlers = HANDLERS.lock();
    let index = handlers.iter().position(Option::is_none)?;
    handlers[index] = Some((handler, owner));
    Some(FIRST_DEVICE_VECTOR + index as u8)
}

/// The device will not interrupt after all.
pub fn unregister(vector: u8) {
    HANDLERS.lock()[usize::from(vector - FIRST_DEVICE_VECTOR)] = None;
}

pub fn device_interrupt(index: usize) {
    add(SOURCES + index);
    let handler = HANDLERS.lock().get(index).copied().flatten();
    if let Some((handler, _)) = handler {
        handler();
    }
    apic::end_of_interrupt();
}

unsafe fn remap_pic() {
    // SAFETY: the caller has the controllers alone.
    unsafe {
        port::outb(PIC_1_COMMAND, 0x11);
        io_wait();
        port::outb(PIC_2_COMMAND, 0x11);
        io_wait();

        port::outb(PIC_1_DATA, PIC_1_OFFSET);
        io_wait();
        port::outb(PIC_2_DATA, PIC_1_OFFSET + 8);
        io_wait();

        port::outb(PIC_1_DATA, 4);
        io_wait();
        port::outb(PIC_2_DATA, 2);
        io_wait();

        port::outb(PIC_1_DATA, 0x01);
        io_wait();
        port::outb(PIC_2_DATA, 0x01);
        io_wait();

        // Everything stays masked until a line is needed.
        port::outb(PIC_1_DATA, 0xff);
        port::outb(PIC_2_DATA, 0xff);
    }
}

unsafe fn init_pit(hz: u32) {
    let divisor = (PIT_BASE_FREQUENCY / hz) as u16;
    // SAFETY: the caller has the timer alone.
    unsafe {
        port::outb(PIT_COMMAND, 0x36);
        port::outb(PIT_CHANNEL_0, divisor as u8);
        port::outb(PIT_CHANNEL_0, (divisor >> 8) as u8);
    }
}

unsafe fn unmask_irq(irq: u8) {
    let port_addr = if irq < 8 { PIC_1_DATA } else { PIC_2_DATA };
    let irq_line = if irq < 8 { irq } else { irq - 8 };
    // SAFETY: the caller has the controllers alone.
    let mask = unsafe { port::inb(port_addr) } & !(1 << irq_line);
    // SAFETY: as above.
    unsafe {
        port::outb(port_addr, mask);
    }
}

fn end_of_interrupt(irq: u8) {
    if USING_APIC.load(Ordering::Acquire) {
        apic::end_of_interrupt();
        return;
    }
    // SAFETY: only the handler of this interrupt says so.
    unsafe {
        if irq >= 8 {
            port::outb(PIC_2_COMMAND, PIC_EOI);
        }
        port::outb(PIC_1_COMMAND, PIC_EOI);
    }
}

unsafe fn io_wait() {
    // SAFETY: nothing listens at this port.
    unsafe {
        port::outb(0x80, 0);
    }
}
