//! What the console gets from all keyboards: scancodes as the first PCs had them.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::sync::spinlock::SpinLock;

const BUFFER_LEN: usize = 64;

static SCANCODES: SpinLock<ScancodeBuffer> = SpinLock::new(ScancodeBuffer::new());

struct ScancodeBuffer {
    bytes: [u8; BUFFER_LEN],
    read: usize,
    write: usize,
    len: usize,
}

impl ScancodeBuffer {
    const fn new() -> Self {
        Self {
            bytes: [0; BUFFER_LEN],
            read: 0,
            write: 0,
            len: 0,
        }
    }

    fn push(&mut self, scancode: u8) {
        if self.len == BUFFER_LEN {
            self.read = (self.read + 1) % BUFFER_LEN;
            self.len -= 1;
        }

        self.bytes[self.write] = scancode;
        self.write = (self.write + 1) % BUFFER_LEN;
        self.len += 1;
    }

    #[allow(dead_code)]
    fn pop(&mut self) -> Option<u8> {
        if self.len == 0 {
            return None;
        }

        let scancode = self.bytes[self.read];
        self.read = (self.read + 1) % BUFFER_LEN;
        self.len -= 1;
        Some(scancode)
    }
}

pub fn push_scancode(scancode: u8) {
    SCANCODES.lock().push(scancode);
}

/// Ctrl and Scroll Lock show what all threads do, as on Linux, also if nothing else
/// reacts any more.
fn look_for_report(scancode: u8) {
    const CTRL: u8 = 0x1d;
    const SCROLL_LOCK: u8 = 0x46;
    const RELEASED: u8 = 0x80;
    static HAS_CTRL: AtomicBool = AtomicBool::new(false);
    match scancode {
        CTRL => HAS_CTRL.store(true, Ordering::Relaxed),
        scancode if scancode == CTRL | RELEASED => HAS_CTRL.store(false, Ordering::Relaxed),
        SCROLL_LOCK if HAS_CTRL.load(Ordering::Relaxed) => {
            crate::sched::report();
            crate::console::draw_now();
        }
        _ => {}
    }
}

/// Handles a scancode from any keyboard.
pub fn receive(scancode: u8) {
    look_for_report(scancode);
    crate::entropy::mix_interrupt_sample(scancode.into());
    push_scancode(scancode);
    crate::tty::input_scancode(scancode);
    crate::sched::notify(crate::sched::Event::Terminal);
    if crate::tty::logs_input() {
        crate::serial_println!("keyboard scancode {:#04x}", scancode);
    }
}

#[allow(dead_code)]
pub fn pop_scancode() -> Option<u8> {
    SCANCODES.lock().pop()
}
