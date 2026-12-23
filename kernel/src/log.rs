use core::fmt;

use crate::{arch::x86_64::instructions, drivers, sync::spinlock::SpinLock};

/// The first bytes of a character of which the rest is still to come.
static UNFINISHED: SpinLock<Unfinished> = SpinLock::new(Unfinished {
    bytes: [0; 4],
    len: 0,
});

struct Unfinished {
    bytes: [u8; 4],
    len: usize,
}

pub fn init() {
    drivers::init();
}

pub fn _print(args: fmt::Arguments<'_>) {
    instructions::without_interrupts(|| {
        let _ = drivers::serial::write_fmt(args);
        let _ = drivers::vga::write_fmt(args);
    });
}

pub fn serial_print(args: fmt::Arguments<'_>) {
    instructions::without_interrupts(|| {
        let _ = drivers::serial::write_fmt(args);
    });
}

pub fn write_str(text: &str) {
    instructions::without_interrupts(|| {
        let _ = drivers::serial::write_str(text);
        let _ = drivers::vga::write_str(text);
    });
}

/// Shows what a program writes. It may write a character in several parts.
pub fn write_bytes(bytes: &[u8]) {
    let mut unfinished = UNFINISHED.lock();
    let mut rest = bytes;
    while unfinished.len > 0
        && let Some((byte, after)) = rest.split_first()
    {
        let len = unfinished.len;
        unfinished.bytes[len] = *byte;
        match core::str::from_utf8(&unfinished.bytes[..=len]) {
            Ok(text) => write_str(text),
            Err(err) if err.error_len().is_none() => {
                unfinished.len += 1;
                rest = after;
                continue;
            }
            Err(_) => {
                // This byte starts something new.
                write_str("\u{fffd}");
                unfinished.len = 0;
                break;
            }
        }
        unfinished.len = 0;
        rest = after;
    }
    let mut left = rest.len();
    for chunk in rest.utf8_chunks() {
        write_str(chunk.valid());
        let invalid = chunk.invalid();
        left -= chunk.valid().len() + invalid.len();
        let may_go_on = core::str::from_utf8(invalid).is_err_and(|err| err.error_len().is_none());
        if left == 0 && may_go_on {
            unfinished.bytes[..invalid.len()].copy_from_slice(invalid);
            unfinished.len = invalid.len();
        } else if !invalid.is_empty() {
            write_str("\u{fffd}");
        }
    }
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
