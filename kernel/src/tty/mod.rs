//! The consoles: their keyboard, and the terminals that programs see.

mod discipline;

use alloc::vec::Vec;
use core::{
    str,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

pub use discipline::{Discipline, Input, OLD_TERMIOS_SIZE, ReadOutcome, TERMIOS_SIZE, WINDOW_SIZE};
pub use ristux_keyboard::Layout;
use ristux_keyboard::{Keyboard, Typed};

use crate::{
    console::{self, COUNT, FIRST},
    process::Pid,
    sched::{self, Event},
    sync::spinlock::SpinLock,
};

static CONSOLES: [SpinLock<Option<Discipline>>; COUNT] = [const { SpinLock::new(None) }; COUNT];
/// How many sessions on each console have ended.
static HANGUPS: [AtomicU32; COUNT] = [const { AtomicU32::new(0) }; COUNT];
/// Whether somebody uses a terminal on the serial port, which gives the answers itself.
static HAS_OTHER_TERMINAL: AtomicBool = AtomicBool::new(false);
static KEYBOARD: SpinLock<Keyboard> = SpinLock::new(Keyboard::new());
static ARROW_REPEAT: SpinLock<ArrowRepeat> = SpinLock::new(ArrowRepeat::new());

const LEFT_ARROW: &[u8] = b"\x1b[D";
const RIGHT_ARROW: &[u8] = b"\x1b[C";
/// Set in a scancode when the key was released.
const RELEASED: u8 = 0x80;
const ARROW_REPEAT_INITIAL_DELAY_MS: u64 = 180;
const ARROW_REPEAT_INTERVAL_MS: u64 = 45;

/// An arrow key that is held, which repeats faster and faster.
struct ArrowRepeat {
    /// Scancode of the key, or 0 for none.
    scancode: u8,
    typed: Option<Typed>,
    repeats: u8,
    next_ms: u64,
}

impl ArrowRepeat {
    const fn new() -> Self {
        Self {
            scancode: 0,
            typed: None,
            repeats: 0,
            next_ms: 0,
        }
    }
}

pub fn init() {
    let [rows, columns, width, height] = console::size();
    for console in &CONSOLES {
        let mut discipline = Discipline::new(rows, columns);
        discipline.set_pixels(width, height);
        *console.lock() = Some(discipline);
    }
    self_test();
}

/// Tells the programs on all consoles that the screen has another size.
pub fn resize() {
    let [rows, columns, width, height] = console::size();
    for console in &CONSOLES {
        let foreground = {
            let mut console = console.lock();
            let Some(discipline) = console.as_mut() else {
                continue;
            };
            discipline.set_size(rows, columns);
            discipline.set_pixels(width, height);
            discipline.foreground
        };
        if let Some(group) = foreground {
            crate::process::send_signal_to_group(group, crate::signal::Signal::Winch);
        }
    }
}

/// Uses the terminal of a console. `f` runs with interrupts off.
pub fn with_console<T>(number: usize, f: impl FnOnce(&mut Discipline) -> T) -> T {
    f(CONSOLES[number]
        .lock()
        .as_mut()
        .expect("the console is used before it is set up"))
}

/// Files of a console that were opened when this was another number are dead, so that
/// no program that somebody left behind can read what the next user types.
pub fn hangups(number: usize) -> u32 {
    HANGUPS[number].load(Ordering::Acquire)
}

/// Ends the use of a console by a session. Returns the group in the foreground.
pub fn disconnect(number: usize, session: Pid) -> Option<Pid> {
    let foreground = with_console(number, |console| {
        if console.session != Some(session) {
            return None;
        }
        HANGUPS[number].fetch_add(1, Ordering::Release);
        console.end_session()
    });
    sched::notify(Event::Terminal);
    foreground
}

/// Brings a console to the front, and gives it the keyboard. An interrupt may do this.
pub fn show(number: usize) {
    let before = console::front();
    if console::show(number) {
        leave(before);
    }
}

/// The same for a program that has no other right to it than that its own console is in front.
/// Otherwise it could get what somebody types on another one, such as a password. Returns whether
/// it was in front.
pub fn show_instead_of(own: usize, number: usize) -> bool {
    let is_done = console::show_instead_of(own, number).is_ok();
    if is_done && own != number {
        leave(own);
    }
    is_done
}

fn leave(before: usize) {
    crate::drivers::input::leave(before);
    // The key that is held was meant for the other one.
    *ARROW_REPEAT.lock() = ArrowRepeat::new();
    sched::notify(Event::Terminal);
}

pub fn input_scancode(scancode: u8) {
    let layout = Layout::current();
    let typed = KEYBOARD.lock().scancode(scancode, layout);
    if scancode & RELEASED != 0 {
        let mut repeat = ARROW_REPEAT.lock();
        if repeat.scancode == scancode & !RELEASED {
            *repeat = ArrowRepeat::new();
        }
    }
    let Some(typed) = typed else {
        return;
    };
    let front = console::front();
    if front == FIRST {
        HAS_OTHER_TERMINAL.store(false, Ordering::Relaxed);
    }
    let typed = typed.for_application(console::has_application_keys(front));
    if start_repeat(scancode, typed, crate::time::uptime_millis()) {
        input_bytes(front, typed.as_bytes());
    }
    if ARROW_REPEAT.lock().typed.is_some() {
        crate::drivers::input::wake();
    }
}

/// Shows what a program writes to a console.
pub fn write(number: usize, bytes: &[u8]) {
    let returns = with_console(number, |console| console.adds_returns());
    let replies = crate::log::write_bytes(number, bytes, returns);
    let has_other = number == FIRST && HAS_OTHER_TERMINAL.load(Ordering::Relaxed);
    if !replies.is_empty() && !has_other {
        input_bytes(number, &replies);
    }
}

/// Input from a terminal on the serial port, which belongs to the first console.
pub fn input_serial(bytes: &[u8]) {
    HAS_OTHER_TERMINAL.store(true, Ordering::Relaxed);
    input_bytes(FIRST, bytes);
}

/// Types keys that are held again when it is time. Returns whether there are any.
pub fn poll_key_repeats() -> bool {
    let front = console::front();
    let raw_mode = with_console(front, |console| !console.has_lines());
    if let Some((typed, repeat)) = arrow_repeat_due(crate::time::uptime_millis(), raw_mode) {
        for _ in 0..repeat {
            input_bytes(front, typed.as_bytes());
        }
    }
    ARROW_REPEAT.lock().typed.is_some()
}

fn input_bytes(number: usize, bytes: &[u8]) {
    for &byte in bytes {
        input_byte(number, byte);
    }
}

fn input_byte(number: usize, byte: u8) {
    let (input, foreground) = with_console(number, |console| {
        let returns = console.adds_returns();
        let input = console.input(byte, |echo| {
            crate::log::write_bytes(number, echo, returns);
        });
        // What is typed without an echo is secret.
        let ends_line = matches!(byte, b'\r' | b'\n') && console.has_lines();
        if ends_line && input == Input::Taken && console.echoes() && logs_input() {
            let line: Vec<u8> = console.last_line().collect();
            let line = line.strip_suffix(b"\n").unwrap_or(&line);
            let text = str::from_utf8(line).unwrap_or("<binary>");
            crate::serial_println!("TTY canonical line ready: {}", text);
        }
        (input, console.foreground)
    });
    if let Input::Signal(signal) = input
        && let Some(group) = foreground
    {
        crate::serial_println!(
            "TTY delivered signal {} to foreground pgrp {}.",
            signal.number(),
            group
        );
        crate::process::send_signal_to_group(group, signal);
    }
    sched::notify(Event::Terminal);
}

/// Whether to copy all input to the serial log, for tests that need to see it.
pub fn logs_input() -> bool {
    crate::boot_config::value("log") == Some("input")
}

/// `kbd=` or `keyboard=` on the kernel command line choose the first layout.
pub fn configure_keyboard_layout() {
    let name = crate::boot_config::value("kbd").or_else(|| crate::boot_config::value("keyboard"));
    match name.map(|name| (name, Layout::from_name(name))) {
        Some((_, Some(layout))) => layout.select(),
        Some((name, None)) => crate::println!("WARNING: unknown keyboard layout {}.", name),
        None => {}
    }
    crate::println!("Keyboard layout: {}.", Layout::current().name());
}

/// Remembers an arrow key to repeat it. Returns false if it is held already, so
/// that the repetition of the keyboard itself is not added.
fn start_repeat(scancode: u8, typed: Typed, now_ms: u64) -> bool {
    let mut state = ARROW_REPEAT.lock();
    if !matches!(
        typed.as_bytes(),
        LEFT_ARROW | RIGHT_ARROW | b"\x1bOD" | b"\x1bOC"
    ) {
        *state = ArrowRepeat::new();
        return true;
    }
    if state.typed == Some(typed) {
        return false;
    }
    *state = ArrowRepeat {
        scancode,
        typed: Some(typed),
        repeats: 0,
        next_ms: now_ms.saturating_add(ARROW_REPEAT_INITIAL_DELAY_MS),
    };
    true
}

fn arrow_repeat_due(now_ms: u64, raw_mode: bool) -> Option<(Typed, usize)> {
    if !raw_mode {
        return None;
    }
    let mut state = ARROW_REPEAT.lock();
    let typed = state.typed.filter(|_| now_ms >= state.next_ms)?;
    state.repeats = state.repeats.saturating_add(1).min(20);
    state.next_ms = now_ms.saturating_add(ARROW_REPEAT_INTERVAL_MS);
    let repeat = match state.repeats {
        0..=2 => 1,
        3..=5 => 2,
        6..=9 => 3,
        _ => 4,
    };
    Some((typed, repeat))
}

fn self_test() {
    assert!(
        discipline::self_test(),
        "the line discipline self-test failed"
    );
    if !ristux_keyboard::self_test() {
        panic!("tty keymap self-test failed");
    }
    let mut keyboard = Keyboard::new();
    keyboard.scancode(0xe0, Layout::US);
    let arrow = keyboard.scancode(0x4b, Layout::US);
    let Some(arrow) = arrow.filter(|arrow| start_repeat(0x4b, *arrow, 1000)) else {
        panic!("tty arrow self-test failed");
    };
    let due = 1000 + ARROW_REPEAT_INITIAL_DELAY_MS;
    let is_steady = !start_repeat(0x4b, arrow, 1001)
        && arrow_repeat_due(due - 1, true).is_none()
        && arrow_repeat_due(due, true) == Some((arrow, 1));
    let faster = (1..6).filter_map(|count| {
        arrow_repeat_due(due + count * ARROW_REPEAT_INTERVAL_MS, true).map(|due| due.1)
    });
    if !is_steady || faster.max() < Some(2) {
        panic!("tty arrow repeat self-test failed");
    }
    *ARROW_REPEAT.lock() = ArrowRepeat::new();
    crate::println!("TTY self-test passed.");
}
