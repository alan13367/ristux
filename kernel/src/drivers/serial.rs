use core::fmt::{self, Write};

use crate::{arch::x86_64::port, sync::spinlock::SpinLock};

const COM1: u16 = 0x3f8;

static SERIAL1: SpinLock<SerialPort> = SpinLock::new(SerialPort::new(COM1));

/// Longest wait for the transmitter. At 38400 baud a byte takes 0.26 ms, and
/// each poll of the port takes about 1 us on a PC.
const TRANSMIT_POLLS: usize = 100_000;

pub struct SerialPort {
    base: u16,
    present: bool,
    /// Sends a carriage return before each newline, as terminals need it.
    is_terminal: bool,
}

impl SerialPort {
    pub const fn new(base: u16) -> Self {
        Self {
            base,
            present: false,
            is_terminal: false,
        }
    }

    pub fn init(&mut self) {
        // SAFETY: these are the registers of the port, if there is one, and the caller has it alone.
        unsafe {
            port::outb(self.base + 1, 0x00);
            port::outb(self.base + 3, 0x80);
            port::outb(self.base, 0x03);
            port::outb(self.base + 1, 0x00);
            port::outb(self.base + 3, 0x03);
            port::outb(self.base + 2, 0xc7);
            port::outb(self.base + 4, 0x0b);
        }
        self.present = self.loopback_works();
    }

    /// Most PCs have no serial port. Reads then return a fixed value, so check
    /// that bytes sent in loopback mode come back.
    fn loopback_works(&mut self) -> bool {
        // SAFETY: as above.
        unsafe {
            port::outb(self.base + 4, 0x1e);
            let works = [0xae, 0x51].iter().all(|byte| {
                port::outb(self.base, *byte);
                (0..TRANSMIT_POLLS).any(|_| port::inb(self.base + 5) & 0x01 != 0)
                    && port::inb(self.base) == *byte
            });
            port::outb(self.base + 4, 0x0b);
            works
        }
    }

    fn transmit_empty(&self) -> bool {
        // SAFETY: reading this register changes nothing.
        unsafe { port::inb(self.base + 5) & 0x20 != 0 }
    }

    fn write_byte(&mut self, byte: u8) {
        if !self.present {
            return;
        }
        if !(0..TRANSMIT_POLLS).any(|_| self.transmit_empty()) {
            // The port stopped responding. Never let logging hang the kernel.
            self.present = false;
            return;
        }
        // SAFETY: the port is there, and the caller has it alone.
        unsafe {
            port::outb(self.base, byte);
        }
    }
}

impl Write for SerialPort {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            if byte == b'\n' && self.is_terminal {
                self.write_byte(b'\r');
            }
            self.write_byte(byte);
        }
        Ok(())
    }
}

pub fn init() {
    SERIAL1.lock().init();
}

/// Lets somebody use the port as a terminal. Tests only read it, as plain text.
pub fn start_terminal() {
    let mut port = SERIAL1.lock();
    port.is_terminal = !crate::tty::logs_input();
    if port.present {
        // SAFETY: as above.
        unsafe {
            port::outb(port.base + 1, 0x01);
        }
    }
}

/// Takes what arrived, and returns how much of the buffer it fills.
pub fn receive(buffer: &mut [u8]) -> usize {
    let port = SERIAL1.lock();
    if !port.present {
        return 0;
    }
    let mut count = 0;
    while count < buffer.len() {
        // SAFETY: these are the status and data registers of the port.
        unsafe {
            if port::inb(port.base + 5) & 0x01 == 0 {
                break;
            }
            buffer[count] = port::inb(port.base);
        }
        count += 1;
    }
    count
}

pub fn is_present() -> bool {
    SERIAL1.lock().present
}

pub fn write_fmt(args: fmt::Arguments<'_>) -> fmt::Result {
    SERIAL1.lock().write_fmt(args)
}

/// For messages that must get out in any state of the kernel. They can mix with others.
pub fn write_without_lock(args: fmt::Arguments<'_>) {
    let mut port = SerialPort::new(COM1);
    port.present = true;
    let _ = port.write_fmt(args);
}

pub fn write_str(s: &str) -> fmt::Result {
    SERIAL1.lock().write_str(s)
}
