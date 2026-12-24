use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::{config, sync::spinlock::SpinLock};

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
    TIMER_TICKS.fetch_add(1, Ordering::Relaxed);
    crate::sched::handle_timer();
    end_of_interrupt(0);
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
static HANDLERS: SpinLock<[Option<Handler>; DEVICE_VECTOR_COUNT]> =
    SpinLock::new([None; DEVICE_VECTOR_COUNT]);

/// Finds a vector for a device. `handler` then runs for each of its interrupts, with
/// interrupts off. Returns nothing if this computer cannot do that.
pub fn register(handler: Handler) -> Option<u8> {
    if !uses_apic() {
        return None;
    }
    let mut handlers = HANDLERS.lock();
    let index = handlers.iter().position(Option::is_none)?;
    handlers[index] = Some(handler);
    Some(FIRST_DEVICE_VECTOR + index as u8)
}

/// The device will not interrupt after all.
pub fn unregister(vector: u8) {
    HANDLERS.lock()[usize::from(vector - FIRST_DEVICE_VECTOR)] = None;
}

pub fn device_interrupt(index: usize) {
    let handler = HANDLERS.lock().get(index).copied().flatten();
    if let Some(handler) = handler {
        handler();
    }
    apic::end_of_interrupt();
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
