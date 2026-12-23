use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::config;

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
static TIMER_INTERRUPTS: AtomicU64 = AtomicU64::new(0);
/// Whether interrupts come through the APICs rather than the old PICs.
static USING_APIC: AtomicBool = AtomicBool::new(false);

pub fn init() {
    instructions::disable_interrupts();
    // Move the PICs away from the CPU exception vectors even if they are not
    // used, because they can still raise spurious interrupts.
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
        unsafe {
            init_pit(config::PIT_TARGET_HZ);
            unmask_irq(0);
            unmask_irq(1);
            unmask_irq(4);
        }
        crate::println!("PIC remapped; PIT and keyboard interrupts enabled.");
    }
    crate::drivers::keyboard::init_controller();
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

pub fn timer_interrupt() {
    crate::sched::handle_timer(drive_devices);
    end_of_interrupt(0);
}

/// What the first CPU does regularly for the whole system.
fn drive_devices() {
    // The TSC clock stays correct when interrupts are delayed or lost.
    match tsc::elapsed(config::PIT_TARGET_HZ.into()) {
        Some(now) => TIMER_TICKS.fetch_max(now, Ordering::Relaxed),
        None => TIMER_TICKS.fetch_add(1, Ordering::Relaxed),
    };
    crate::tty::poll_key_repeats();
    crate::net::poll_devices();
    crate::drivers::usb::poll();
    let count = TIMER_INTERRUPTS.fetch_add(1, Ordering::Relaxed) + 1;
    if count == 1
        || (config::LOG_TIMER_EVERY_TICKS != 0 && count % config::LOG_TIMER_EVERY_TICKS == 0)
    {
        crate::serial_println!("timer tick {}", count);
    }
}

pub fn keyboard_interrupt() {
    let scancode = unsafe { port::inb(0x60) };
    crate::drivers::keyboard::receive(scancode);
    end_of_interrupt(1);
}

pub fn serial_interrupt() {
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

pub fn timer_ticks() -> u64 {
    TIMER_TICKS.load(Ordering::Relaxed)
}

unsafe fn remap_pic() {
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
    unsafe {
        port::outb(PIT_COMMAND, 0x36);
        port::outb(PIT_CHANNEL_0, divisor as u8);
        port::outb(PIT_CHANNEL_0, (divisor >> 8) as u8);
    }
}

unsafe fn unmask_irq(irq: u8) {
    let port_addr = if irq < 8 { PIC_1_DATA } else { PIC_2_DATA };
    let irq_line = if irq < 8 { irq } else { irq - 8 };
    let mask = unsafe { port::inb(port_addr) } & !(1 << irq_line);
    unsafe {
        port::outb(port_addr, mask);
    }
}

fn end_of_interrupt(irq: u8) {
    if USING_APIC.load(Ordering::Acquire) {
        apic::end_of_interrupt();
        return;
    }
    unsafe {
        if irq >= 8 {
            port::outb(PIC_2_COMMAND, PIC_EOI);
        }
        port::outb(PIC_1_COMMAND, PIC_EOI);
    }
}

unsafe fn io_wait() {
    unsafe {
        port::outb(0x80, 0);
    }
}
