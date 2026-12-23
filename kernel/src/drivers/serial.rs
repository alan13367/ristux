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
}

impl SerialPort {
    pub const fn new(base: u16) -> Self {
        Self {
            base,
            present: false,
        }
    }

    pub fn init(&mut self) {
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
        unsafe {
            port::outb(self.base, byte);
        }
    }
}

impl Write for SerialPort {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            self.write_byte(byte);
        }
        Ok(())
    }
}

pub fn init() {
    SERIAL1.lock().init();
}

pub fn is_present() -> bool {
    SERIAL1.lock().present
}

pub fn write_fmt(args: fmt::Arguments<'_>) -> fmt::Result {
    SERIAL1.lock().write_fmt(args)
}

pub fn write_str(s: &str) -> fmt::Result {
    use core::fmt::Write;
    SERIAL1.lock().write_str(s)
}
