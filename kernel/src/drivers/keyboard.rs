use core::sync::atomic::{AtomicBool, Ordering};

use crate::{arch::x86_64::port, sync::spinlock::SpinLock};

const BUFFER_LEN: usize = 64;

const DATA: u16 = 0x60;
const STATUS: u16 = 0x64;
const COMMAND: u16 = 0x64;
const OUTPUT_FULL: u8 = 1 << 0;
const INPUT_FULL: u8 = 1 << 1;
const READ_CONFIG: u8 = 0x20;
const WRITE_CONFIG: u8 = 0x60;
const ENABLE_KEYBOARD_PORT: u8 = 0xae;
const KEYBOARD_INTERRUPT: u8 = 1 << 0;
const KEYBOARD_CLOCK_OFF: u8 = 1 << 4;
/// Makes the controller deliver scancode set 1, which the kernel decodes.
const TRANSLATE: u8 = 1 << 6;
const ENABLE_SCANNING: u8 = 0xf4;
const MAX_POLLS: usize = 100_000;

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
        SCROLL_LOCK if HAS_CTRL.load(Ordering::Relaxed) => crate::sched::report(),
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

/// Sets up the PS/2 keyboard controller, which UEFI firmware may leave
/// unconfigured. Must run with interrupts disabled.
pub fn init_controller() {
    // An absent controller reads as all ones.
    if unsafe { port::inb(STATUS) } == 0xff {
        crate::println!("No PS/2 keyboard controller.");
        return;
    }
    drain();
    let config = command(READ_CONFIG).then(read_data).flatten();
    let configured = config.is_some_and(|config| {
        let config = (config | KEYBOARD_INTERRUPT | TRANSLATE) & !KEYBOARD_CLOCK_OFF;
        command(WRITE_CONFIG) && send_data(config) && command(ENABLE_KEYBOARD_PORT)
    });
    if !configured {
        crate::println!("PS/2 keyboard controller does not respond.");
        return;
    }
    // The answer is only an acknowledgement; without a keyboard there is none.
    if send_data(ENABLE_SCANNING) {
        let _ = read_data();
    }
    drain();
    crate::println!("PS/2 keyboard controller ready.");
}

fn wait_status(mask: u8, value: u8) -> bool {
    (0..MAX_POLLS).any(|_| unsafe { port::inb(STATUS) } & mask == value)
}

fn command(value: u8) -> bool {
    let ready = wait_status(INPUT_FULL, 0);
    if ready {
        unsafe { port::outb(COMMAND, value) };
    }
    ready
}

fn send_data(value: u8) -> bool {
    let ready = wait_status(INPUT_FULL, 0);
    if ready {
        unsafe { port::outb(DATA, value) };
    }
    ready
}

fn read_data() -> Option<u8> {
    wait_status(OUTPUT_FULL, OUTPUT_FULL).then(|| unsafe { port::inb(DATA) })
}

fn drain() {
    for _ in 0..32 {
        if unsafe { port::inb(STATUS) } & OUTPUT_FULL == 0 {
            break;
        }
        unsafe { port::inb(DATA) };
    }
}
