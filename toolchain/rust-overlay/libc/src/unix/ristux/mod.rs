//! The C library of Ristux, as far as Rust programs need one.
//!
//! The definitions of types and constants are those of `libc` for Linux with musl,
//! because the kernel has the same interface. Here are the functions behind them. Only the
//! copy of `libc` in `std` contains them, so that a program has them once. Other copies
//! refer to those.
//!
//! What does not exist is left out, and gives an error when a program is linked.
//! Functions that only pretend to work are worse than none.

use core::prelude::rust_2021::*;

use crate::c_int;

/// Where the kernel puts code into every program that compilers without an assembler
/// cannot make themselves. See `docs/abi.md`.
const KERNEL_CODE: usize = 0x4000_0000;

const fn kernel_code(number: usize) -> *const () {
    (KERNEL_CODE + 0x20 * number) as *const ()
}

/// Makes a system call. Errors are negative numbers.
macro_rules! syscall {
    (@word $arg:expr) => { usize };
    ($number:expr $(, $arg:expr)*) => {{
        // SAFETY: the kernel puts a function with this type there.
        let function: unsafe extern "C" fn(usize $(, syscall!(@word $arg))*) -> isize =
            core::mem::transmute(super::kernel_code(0 $(+ syscall!(@one $arg))*));
        function($number as usize $(, $arg as usize)*)
    }};
    (@one $arg:expr) => { 1 };
}

/// Gives a value to several calls that return it, or -1 and an error in `errno`.
macro_rules! calls {
    ($($name:ident($($arg:ident: $type:ty),*) -> $result:ty = $number:ident $(+ $more:expr)*;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($($arg: $type),*) -> $result {
            super::finish(syscall!(crate::$number $(, $arg)* $(, $more)*)) as $result
        }
    )*};
}

mod alloc;
mod attributes;
mod bytes;
mod calls;
mod clock;
mod dates;
mod dylib;
mod environment;
mod files;
mod locale;
mod math;
mod names;
mod net;
mod process;
mod signals;
mod sync;
mod terminals;
mod text;
mod thread;
#[cfg(panic = "abort")]
mod unwind;
mod users;
mod zones;

/// The error in the result of a system call.
fn error_of(result: isize) -> Option<c_int> {
    (-4095..0).contains(&result).then(|| -result as c_int)
}

unsafe fn set_errno(error: c_int) {
    (*thread::current()).errno = error;
}

/// Puts an error into `errno`, as C functions do.
unsafe fn finish(result: isize) -> isize {
    match error_of(result) {
        Some(error) => {
            set_errno(error);
            -1
        }
        None => result,
    }
}

/// Sets `errno`, and returns what most functions return then.
unsafe fn fail(error: c_int) -> c_int {
    set_errno(error);
    -1
}

/// The bytes of a C string, without the zero.
unsafe fn bytes_of<'a>(text: *const crate::c_char) -> &'a [u8] {
    core::slice::from_raw_parts(text.cast(), text::strlen(text))
}
