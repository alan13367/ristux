//! The old controller for a keyboard and a mouse. Laptops still have it, and firmware can make
//! USB keyboards look like this one until a driver takes them over.

use alloc::{string::String, sync::Arc};

use ristux_keyboard::{EXTENDED, FIRST_EXTENDED, KEY_RO, LAST_PLAIN};

use super::input::{self, Identity, Kinds, Source};
use crate::{
    arch::x86_64::{apic, interrupts, port},
    sync::spinlock::SpinLock,
};

const DATA: u16 = 0x60;
const STATUS: u16 = 0x64;
const COMMAND: u16 = 0x64;

const OUTPUT_FULL: u8 = 1 << 0;
const INPUT_FULL: u8 = 1 << 1;
/// What waits comes from the mouse.
const FROM_MOUSE: u8 = 1 << 5;

const READ_CONFIG: u8 = 0x20;
const WRITE_CONFIG: u8 = 0x60;
const ENABLE_MOUSE_PORT: u8 = 0xa8;
const ENABLE_KEYBOARD_PORT: u8 = 0xae;
const TO_MOUSE: u8 = 0xd4;

const KEYBOARD_INTERRUPT: u8 = 1 << 0;
const MOUSE_INTERRUPT: u8 = 1 << 1;
const KEYBOARD_CLOCK_OFF: u8 = 1 << 4;
const MOUSE_CLOCK_OFF: u8 = 1 << 5;
/// Makes the controller deliver scancode set 1, which the kernel decodes.
const TRANSLATE: u8 = 1 << 6;

// Commands to the devices themselves.
const ENABLE: u8 = 0xf4;
const SET_DEFAULTS: u8 = 0xf6;
const SET_RATE: u8 = 0xf3;
const GET_KIND: u8 = 0xf2;
const DONE: u8 = 0xfa;

const MOUSE_IRQ: u8 = 12;
const MAX_POLLS: usize = 100_000;
/// More than that in one interrupt means that nothing is there.
const MOST_BYTES: usize = 64;
/// A packet whose bytes come further apart than this is not one.
const PACKET_MS: u64 = 500;

struct Controller {
    keyboard: Option<Arc<Source>>,
    keys: Decoder,
    mouse: Option<Mouse>,
}

static CONTROLLER: SpinLock<Controller> = SpinLock::new(Controller {
    keyboard: None,
    keys: Decoder {
        is_extended: false,
        to_skip: 0,
    },
    mouse: None,
});

/// Turns scancodes into keys.
struct Decoder {
    is_extended: bool,
    to_skip: u8,
}

/// Keys that come after 0xe0 and mean nothing to the console.
const MEDIA: [(u8, u16); 14] = [
    (0x10, 165),
    (0x19, 163),
    (0x20, 113),
    (0x21, 140),
    (0x22, 164),
    (0x24, 166),
    (0x2e, 114),
    (0x30, 115),
    (0x32, 172),
    (0x5e, input::KEY_POWER),
    (0x5f, input::KEY_SLEEP),
    (0x63, input::KEY_WAKE),
    (0x65, 217),
    (0x6c, 155),
];

impl Decoder {
    /// Returns the key, and whether it is pressed.
    fn scancode(&mut self, byte: u8) -> Option<(u16, bool)> {
        if self.to_skip > 0 {
            self.to_skip -= 1;
            return None;
        }
        match byte {
            0xe0 => {
                self.is_extended = true;
                return None;
            }
            // Pause, which cannot be held: 0xe1 and two more, for pressing and releasing.
            0xe1 => {
                self.to_skip = 2;
                return None;
            }
            // Answers to commands.
            0xfa | 0xfe | 0x00 | 0xff => return None,
            _ => {}
        }
        let is_extended = core::mem::take(&mut self.is_extended);
        let is_pressed = byte & 0x80 == 0;
        let scancode = byte & 0x7f;
        let code = if is_extended {
            match EXTENDED.iter().position(|other| *other == scancode) {
                Some(index) => FIRST_EXTENDED + index as u16,
                None => MEDIA.iter().find(|entry| entry.0 == scancode)?.1,
            }
        } else if scancode == KEY_RO.1 {
            KEY_RO.0
        } else {
            Some(u16::from(scancode)).filter(|code| *code <= LAST_PLAIN)?
        };
        Some((code, is_pressed))
    }
}

struct Mouse {
    source: Arc<Source>,
    has_wheel: bool,
    has_five_buttons: bool,
    packet: [u8; 4],
    len: usize,
    last_ms: u64,
}

impl Mouse {
    fn byte(&mut self, byte: u8, now_ms: u64) {
        const ALWAYS: u8 = 1 << 3;
        if now_ms.saturating_sub(self.last_ms) > PACKET_MS {
            self.len = 0;
        }
        self.last_ms = now_ms;
        // Finds the start again after something got lost.
        if self.len == 0 && byte & ALWAYS == 0 {
            return;
        }
        self.packet[self.len] = byte;
        self.len += 1;
        if self.len < if self.has_wheel { 4 } else { 3 } {
            return;
        }
        self.len = 0;
        let [state, x, y, extra] = self.packet;
        let source = &self.source;
        for button in 0..3 {
            source.key(input::BUTTON_LEFT + button, state & 1 << button != 0);
        }
        // The ninth bits are in the first byte. Overflows say nothing useful.
        if state & 0xc0 == 0 {
            let sideways = i32::from(x) - (i32::from(state) << 4 & 0x100);
            let up = i32::from(y) - (i32::from(state) << 3 & 0x100);
            source.relative(0, sideways);
            source.relative(1, -up);
        }
        if self.has_five_buttons {
            source.key(input::BUTTON_LEFT + 3, extra & 1 << 4 != 0);
            source.key(input::BUTTON_LEFT + 4, extra & 1 << 5 != 0);
        }
        if self.has_wheel {
            let wheel = i32::from((extra << 4) as i8 >> 4);
            source.relative(input::RELATIVE_WHEEL, -wheel);
        }
        source.end_report();
    }
}

/// Handles everything that waits, from both devices.
pub fn interrupt() {
    for _ in 0..MOST_BYTES {
        let mut controller = CONTROLLER.lock();
        let status = status();
        if status & OUTPUT_FULL == 0 {
            return;
        }
        let byte = data();
        if status & FROM_MOUSE != 0 {
            if let Some(mouse) = &mut controller.mouse {
                mouse.byte(byte, crate::time::uptime_millis());
            }
            continue;
        }
        let key = controller.keys.scancode(byte);
        let keyboard = controller.keyboard.clone();
        drop(controller);
        if let (Some((code, is_pressed)), Some(keyboard)) = (key, keyboard) {
            keyboard.key(code, is_pressed);
            keyboard.end_report();
        }
    }
}

/// Finds the devices. UEFI firmware may leave the controller unconfigured. Must run with
/// interrupts disabled.
pub fn init() {
    // An absent controller reads as all ones.
    if status() == 0xff {
        crate::println!("No PS/2 controller.");
        return;
    }
    drain();
    let configured = command(ENABLE_MOUSE_PORT)
        && command(READ_CONFIG)
        && read_data().is_some_and(|config| {
            // The mouse gets its interrupt once there is one.
            let config = (config | KEYBOARD_INTERRUPT | TRANSLATE)
                & !(KEYBOARD_CLOCK_OFF | MOUSE_CLOCK_OFF | MOUSE_INTERRUPT);
            command(WRITE_CONFIG) && send_data(config) && command(ENABLE_KEYBOARD_PORT)
        });
    if !configured {
        crate::println!("PS/2 controller does not respond.");
        return;
    }
    let mouse = find_mouse();
    let has_mouse = mouse.is_some_and(|mouse| start_mouse(mouse).is_some());
    // Without a keyboard there is no answer. One that comes later works all the same.
    let has_keyboard = send_data(ENABLE) && read_data() == Some(DONE);
    drain();
    CONTROLLER.lock().keyboard = Some(input::add(keyboard_identity()));
    crate::println!(
        "PS/2 controller: {}, {}.",
        if has_keyboard {
            "a keyboard"
        } else {
            "no keyboard yet"
        },
        if has_mouse { "a mouse" } else { "no mouse" }
    );
}

fn keyboard_identity() -> Identity {
    let mut kinds = Kinds::default();
    (1..=LAST_PLAIN).for_each(|code| kinds.add_key(code));
    kinds.add_key(KEY_RO.0);
    for (code, scancode) in (FIRST_EXTENDED..).zip(EXTENDED) {
        if scancode != 0 {
            kinds.add_key(code);
        }
    }
    MEDIA.iter().for_each(|entry| kinds.add_key(entry.1));
    Identity {
        name: String::from("AT Translated Set 2 keyboard"),
        place: String::from("isa0060/serio0/input0"),
        serial: String::new(),
        bus: input::BUS_PS2,
        vendor: 1,
        product: 1,
        version: 0xab41,
        kinds,
        repeats_itself: true,
    }
}

/// Returns the kind of the mouse: 0 without a wheel, 3 with one, 4 also with five buttons.
fn find_mouse() -> Option<u8> {
    if !tell_mouse(SET_DEFAULTS) {
        return None;
    }
    // Only a mouse that knows these says that it is another kind afterwards.
    for rates in [[200, 100, 80], [200, 200, 80]] {
        for rate in rates {
            if !tell_mouse(SET_RATE) || !tell_mouse(rate) {
                return None;
            }
        }
    }
    let kind = tell_mouse(GET_KIND).then(read_data).flatten()?;
    let is_ready = tell_mouse(SET_RATE) && tell_mouse(100) && tell_mouse(ENABLE);
    is_ready.then_some(kind)
}

fn start_mouse(kind: u8) -> Option<()> {
    let vector = interrupts::register(interrupt, interrupts::Owner::Named("mouse"))?;
    if !apic::route_isa_irq(MOUSE_IRQ, vector) {
        interrupts::unregister(vector);
        return None;
    }
    let config = command(READ_CONFIG).then(read_data).flatten()?;
    if !command(WRITE_CONFIG) || !send_data(config | MOUSE_INTERRUPT) {
        return None;
    }
    let (has_wheel, has_five_buttons) = (kind == 3 || kind == 4, kind == 4);
    let mut kinds = Kinds::default();
    let buttons = if has_five_buttons { 5 } else { 3 };
    (0..buttons).for_each(|button| kinds.add_key(input::BUTTON_LEFT + button));
    kinds.add_relative(0);
    kinds.add_relative(1);
    if has_wheel {
        kinds.add_relative(input::RELATIVE_WHEEL);
    }
    let name = match kind {
        4 => "ImExPS/2 Generic Explorer Mouse",
        3 => "ImPS/2 Generic Wheel Mouse",
        _ => "PS/2 Generic Mouse",
    };
    let source = input::add(Identity {
        name: String::from(name),
        place: String::from("isa0060/serio1/input0"),
        serial: String::new(),
        bus: input::BUS_PS2,
        vendor: 2,
        product: if has_wheel { kind.into() } else { 1 },
        version: 0,
        kinds,
        repeats_itself: true,
    });
    CONTROLLER.lock().mouse = Some(Mouse {
        source,
        has_wheel,
        has_five_buttons,
        packet: [0; 4],
        len: 0,
        last_ms: 0,
    });
    Some(())
}

fn status() -> u8 {
    // SAFETY: reading it changes nothing.
    unsafe { port::inb(STATUS) }
}

/// Takes the next byte.
fn data() -> u8 {
    // SAFETY: only this driver uses the controller.
    unsafe { port::inb(DATA) }
}

fn wait_status(mask: u8, value: u8) -> bool {
    (0..MAX_POLLS).any(|_| status() & mask == value)
}

fn command(value: u8) -> bool {
    let ready = wait_status(INPUT_FULL, 0);
    if ready {
        // SAFETY: as above, and the controller is ready.
        unsafe { port::outb(COMMAND, value) };
    }
    ready
}

fn send_data(value: u8) -> bool {
    let ready = wait_status(INPUT_FULL, 0);
    if ready {
        // SAFETY: as above, and the controller is ready.
        unsafe { port::outb(DATA, value) };
    }
    ready
}

fn tell_mouse(value: u8) -> bool {
    command(TO_MOUSE) && send_data(value) && read_data() == Some(DONE)
}

fn read_data() -> Option<u8> {
    wait_status(OUTPUT_FULL, OUTPUT_FULL).then(data)
}

fn drain() {
    for _ in 0..MOST_BYTES {
        if status() & OUTPUT_FULL == 0 {
            break;
        }
        data();
    }
}

pub fn self_test() -> bool {
    let mut keys = Decoder {
        is_extended: false,
        to_skip: 0,
    };
    let mut decode = |bytes: &[u8]| {
        let found = bytes.iter().filter_map(|byte| keys.scancode(*byte));
        found.collect::<alloc::vec::Vec<_>>()
    };
    decode(&[0x1e, 0x9e]) == [(30, true), (30, false)]
        && decode(&[0xe0, 0x48, 0xe0, 0xc8]) == [(103, true), (103, false)]
        && decode(&[0xe1, 0x1d, 0x45, 0xe1, 0x9d, 0xc5]).is_empty()
        && decode(&[0xe0, 0x2a, 0xe0, 0x30]) == [(115, true)]
}
