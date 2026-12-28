#![no_std]

extern crate alloc;

use core::sync::atomic::{AtomicPtr, Ordering};

pub mod accounts;
pub mod alloc_impl;
pub mod checks;
pub mod disk_install;
pub mod installer_support;
pub mod net;
pub mod password;
pub mod sys;

/// Slice over a NUL-terminated argv array.
///
/// `argv` is a pointer to an array of `*const u8` C-strings, terminated by a
/// NULL pointer. `argc` is the count (excluding the trailing NULL).
///
/// # Safety
///
/// These have to be the values that the program was started with.
pub unsafe fn argv_slice(argc: usize, argv: *const *const u8) -> alloc::vec::Vec<&'static [u8]> {
    // SAFETY: the caller says so.
    let mut arguments = unsafe { envp_slice(argv) };
    arguments.truncate(argc);
    arguments
}

/// The strings of a list that ends with a null pointer, such as the environment
/// that a program gets when it starts.
///
/// # Safety
///
/// The list has to be from the kernel, or a null pointer.
pub unsafe fn envp_slice(list: *const *const u8) -> alloc::vec::Vec<&'static [u8]> {
    let mut strings = alloc::vec::Vec::new();
    if list.is_null() {
        return strings;
    }
    // SAFETY: the kernel ends the list with a null pointer and each string with a
    // zero byte, and both stay on the stack as long as the program runs.
    unsafe {
        while let Some(string) = (*list.add(strings.len())).as_ref() {
            strings.push(core::ffi::CStr::from_ptr(core::ptr::from_ref(string).cast()).to_bytes());
        }
    }
    strings
}

static START_STACK: AtomicPtr<*const u8> = AtomicPtr::new(core::ptr::null_mut());

/// Remembers where the kernel put the environment, after the arguments.
///
/// # Safety
///
/// These have to be the values that the program was started with.
pub unsafe fn keep_environment(argc: usize, argv: *const *const u8) {
    // SAFETY: The caller says so, and the kernel ends the arguments with a null pointer.
    let environment = unsafe { argv.add(argc + 1) };
    START_STACK.store(environment.cast_mut(), Ordering::Relaxed);
}

/// The environment of a program that was defined with `program_main`.
pub fn environment() -> alloc::vec::Vec<&'static [u8]> {
    // SAFETY: this comes from the start of the program, or is a null pointer.
    unsafe { envp_slice(START_STACK.load(Ordering::Relaxed)) }
}

/// Defines `_start` for a binary, wiring it to a user-provided `main` returning
/// `i32`. Use as `ristux_userland::program_main!(my_main);` at the bottom of a
/// bin file, where `fn my_main(args: &[&[u8]]) -> i32`.
#[macro_export]
macro_rules! program_main {
    ($main:ident) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn _start(argc: i64, argv: *const *const u8) -> ! {
            let argc = if argc < 0 { 0 } else { argc as usize };
            // SAFETY: These come from the kernel.
            let args = unsafe {
                $crate::keep_environment(argc, argv);
                $crate::argv_slice(argc, argv)
            };
            let arg_refs: alloc::vec::Vec<&[u8]> = args.iter().map(|s| *s).collect();
            let status = $main(&arg_refs);
            $crate::sys::exit(status);
        }
    };
}

use core::panic::PanicInfo;

#[panic_handler]
fn on_panic(info: &PanicInfo) -> ! {
    let _ = sys::write(2, b"userland panic: ");
    if let Some(s) = info.message().as_str() {
        let _ = sys::write(2, s.as_bytes());
    } else {
        let _ = sys::write(2, b"<panic>");
    }
    let _ = sys::write(2, b"\n");
    sys::exit(127);
}
