use alloc::vec::Vec;
use core::fmt;

use crate::{arch::x86_64::instructions, console, drivers, sync::spinlock::SpinLock};

/// For each console the first bytes of a character of which the rest is still to come.
static UNFINISHED: [SpinLock<Unfinished>; console::COUNT] = [const {
    SpinLock::new(Unfinished {
        bytes: [0; 4],
        len: 0,
    })
}; console::COUNT];

struct Unfinished {
    bytes: [u8; 4],
    len: usize,
}

pub fn init() {
    drivers::init();
}

pub fn _print(args: fmt::Arguments<'_>) {
    instructions::without_interrupts(|| {
        crate::messages::keep(args);
        let _ = drivers::serial::write_fmt(args);
        console::write_fmt(args);
    });
}

pub fn serial_print(args: fmt::Arguments<'_>) {
    instructions::without_interrupts(|| {
        let _ = drivers::serial::write_fmt(args);
    });
}

/// Shows what a program writes to a console, which may be parts of characters. Returns what the
/// terminal answers. `returns` is whether a new line also starts at the left.
pub fn write_bytes(number: usize, bytes: &[u8], returns: bool) -> Vec<u8> {
    let mut replies = Vec::new();
    let mut show = |text: &str| {
        instructions::without_interrupts(|| {
            // The serial port shows the first console.
            if number == console::FIRST {
                let _ = drivers::serial::write_str(text);
            }
            replies.extend(console::write_text(number, text, returns));
        });
    };
    let mut unfinished = UNFINISHED[number].lock();
    let mut rest = bytes;
    while unfinished.len > 0
        && let Some((byte, after)) = rest.split_first()
    {
        let len = unfinished.len;
        unfinished.bytes[len] = *byte;
        match str::from_utf8(&unfinished.bytes[..=len]) {
            Ok(text) => show(text),
            Err(err) if err.error_len().is_none() => {
                unfinished.len += 1;
                rest = after;
                continue;
            }
            Err(_) => {
                // This byte starts something new.
                show("\u{fffd}");
                unfinished.len = 0;
                break;
            }
        }
        unfinished.len = 0;
        rest = after;
    }
    let mut left = rest.len();
    for chunk in rest.utf8_chunks() {
        if !chunk.valid().is_empty() {
            show(chunk.valid());
        }
        let invalid = chunk.invalid();
        left -= chunk.valid().len() + invalid.len();
        let may_go_on = str::from_utf8(invalid).is_err_and(|err| err.error_len().is_none());
        if left == 0 && may_go_on {
            unfinished.bytes[..invalid.len()].copy_from_slice(invalid);
            unfinished.len = invalid.len();
        } else if !invalid.is_empty() {
            show("\u{fffd}");
        }
    }
    drop(unfinished);
    console::wake();
    replies
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::log::_print(format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! println {
    () => {
        $crate::print!("\n")
    };
    ($fmt:expr) => {
        $crate::print!(concat!($fmt, "\n"))
    };
    ($fmt:expr, $($arg:tt)*) => {
        $crate::print!(concat!($fmt, "\n"), $($arg)*)
    };
}

#[macro_export]
macro_rules! serial_println {
    () => {
        $crate::log::serial_print(format_args!("\n"))
    };
    ($fmt:expr) => {
        $crate::log::serial_print(format_args!(concat!($fmt, "\n")))
    };
    ($fmt:expr, $($arg:tt)*) => {
        $crate::log::serial_print(format_args!(concat!($fmt, "\n"), $($arg)*))
    };
}
