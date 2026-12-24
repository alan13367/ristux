//! Strings and messages.

use core::{prelude::rust_2021::*, ptr};

use crate::*;

/// `compiler_builtins` has one for programs.
pub unsafe fn strlen(text: *const c_char) -> size_t {
    let mut len = 0;
    while *text.add(len) != 0 {
        len += 1;
    }
    len
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strnlen(text: *const c_char, limit: size_t) -> size_t {
    let mut len = 0;
    while len < limit && *text.add(len) != 0 {
        len += 1;
    }
    len
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memchr(data: *const c_void, byte: c_int, len: size_t) -> *mut c_void {
    let bytes = core::slice::from_raw_parts(data.cast::<u8>(), len);
    match bytes.iter().position(|found| *found == byte as u8) {
        Some(index) => data.cast::<u8>().add(index).cast_mut().cast(),
        None => ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memrchr(data: *const c_void, byte: c_int, len: size_t) -> *mut c_void {
    let bytes = core::slice::from_raw_parts(data.cast::<u8>(), len);
    match bytes.iter().rposition(|found| *found == byte as u8) {
        Some(index) => data.cast::<u8>().add(index).cast_mut().cast(),
        None => ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strcmp(a: *const c_char, b: *const c_char) -> c_int {
    strncmp(a, b, usize::MAX)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strncmp(a: *const c_char, b: *const c_char, limit: size_t) -> c_int {
    for index in 0..limit {
        let (a, b) = (*a.add(index) as u8, *b.add(index) as u8);
        if a != b || a == 0 {
            return c_int::from(a) - c_int::from(b);
        }
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn tolower(byte: c_int) -> c_int {
    match byte {
        0x41..=0x5a => byte + 0x20,
        _ => byte,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn toupper(byte: c_int) -> c_int {
    match byte {
        0x61..=0x7a => byte - 0x20,
        _ => byte,
    }
}

/// The texts of Linux for the numbers of errors.
static ERRORS: [&core::ffi::CStr; 134] = [
    c"Success",
    c"Operation not permitted",
    c"No such file or directory",
    c"No such process",
    c"Interrupted system call",
    c"Input/output error",
    c"No such device or address",
    c"Argument list too long",
    c"Exec format error",
    c"Bad file descriptor",
    c"No child processes",
    c"Resource temporarily unavailable",
    c"Cannot allocate memory",
    c"Permission denied",
    c"Bad address",
    c"Block device required",
    c"Device or resource busy",
    c"File exists",
    c"Invalid cross-device link",
    c"No such device",
    c"Not a directory",
    c"Is a directory",
    c"Invalid argument",
    c"Too many open files in system",
    c"Too many open files",
    c"Inappropriate ioctl for device",
    c"Text file busy",
    c"File too large",
    c"No space left on device",
    c"Illegal seek",
    c"Read-only file system",
    c"Too many links",
    c"Broken pipe",
    c"Numerical argument out of domain",
    c"Numerical result out of range",
    c"Resource deadlock avoided",
    c"File name too long",
    c"No locks available",
    c"Function not implemented",
    c"Directory not empty",
    c"Too many levels of symbolic links",
    c"",
    c"No message of desired type",
    c"Identifier removed",
    c"Channel number out of range",
    c"Level 2 not synchronized",
    c"Level 3 halted",
    c"Level 3 reset",
    c"Link number out of range",
    c"Protocol driver not attached",
    c"No CSI structure available",
    c"Level 2 halted",
    c"Invalid exchange",
    c"Invalid request descriptor",
    c"Exchange full",
    c"No anode",
    c"Invalid request code",
    c"Invalid slot",
    c"",
    c"Bad font file format",
    c"Device not a stream",
    c"No data available",
    c"Timer expired",
    c"Out of streams resources",
    c"Machine is not on the network",
    c"Package not installed",
    c"Object is remote",
    c"Link has been severed",
    c"Advertise error",
    c"Srmount error",
    c"Communication error on send",
    c"Protocol error",
    c"Multihop attempted",
    c"RFS specific error",
    c"Bad message",
    c"Value too large for defined data type",
    c"Name not unique on network",
    c"File descriptor in bad state",
    c"Remote address changed",
    c"Can not access a needed shared library",
    c"Accessing a corrupted shared library",
    c".lib section in a.out corrupted",
    c"Attempting to link in too many shared libraries",
    c"Cannot exec a shared library directly",
    c"Invalid or incomplete multibyte or wide character",
    c"Interrupted system call should be restarted",
    c"Streams pipe error",
    c"Too many users",
    c"Socket operation on non-socket",
    c"Destination address required",
    c"Message too long",
    c"Protocol wrong type for socket",
    c"Protocol not available",
    c"Protocol not supported",
    c"Socket type not supported",
    c"Operation not supported",
    c"Protocol family not supported",
    c"Address family not supported by protocol",
    c"Address already in use",
    c"Cannot assign requested address",
    c"Network is down",
    c"Network is unreachable",
    c"Network dropped connection on reset",
    c"Software caused connection abort",
    c"Connection reset by peer",
    c"No buffer space available",
    c"Transport endpoint is already connected",
    c"Transport endpoint is not connected",
    c"Cannot send after transport endpoint shutdown",
    c"Too many references: cannot splice",
    c"Connection timed out",
    c"Connection refused",
    c"Host is down",
    c"No route to host",
    c"Operation already in progress",
    c"Operation now in progress",
    c"Stale file handle",
    c"Structure needs cleaning",
    c"Not a XENIX named type file",
    c"No XENIX semaphores available",
    c"Is a named type file",
    c"Remote I/O error",
    c"Disk quota exceeded",
    c"No medium found",
    c"Wrong medium type",
    c"Operation canceled",
    c"Required key not available",
    c"Key has expired",
    c"Key has been revoked",
    c"Key was rejected by service",
    c"Owner died",
    c"State not recoverable",
    c"Operation not possible due to RF-kill",
    c"Memory page has hardware error",
];

static SIGNALS: [&core::ffi::CStr; 32] = [
    c"Unknown signal",
    c"Hangup",
    c"Interrupt",
    c"Quit",
    c"Illegal instruction",
    c"Trace/breakpoint trap",
    c"Aborted",
    c"Bus error",
    c"Floating point exception",
    c"Killed",
    c"User defined signal 1",
    c"Segmentation fault",
    c"User defined signal 2",
    c"Broken pipe",
    c"Alarm clock",
    c"Terminated",
    c"Stack fault",
    c"Child exited",
    c"Continued",
    c"Stopped (signal)",
    c"Stopped",
    c"Stopped (tty input)",
    c"Stopped (tty output)",
    c"Urgent I/O condition",
    c"CPU time limit exceeded",
    c"File size limit exceeded",
    c"Virtual timer expired",
    c"Profiling timer expired",
    c"Window changed",
    c"I/O possible",
    c"Power failure",
    c"Bad system call",
];

fn choose(
    list: &'static [&'static core::ffi::CStr],
    number: c_int,
) -> Option<&'static core::ffi::CStr> {
    let text = list.get(usize::try_from(number).ok()?)?;
    (!text.is_empty()).then_some(*text)
}

#[unsafe(no_mangle)]
pub extern "C" fn strerror(number: c_int) -> *mut c_char {
    choose(&ERRORS, number)
        .unwrap_or(c"Unknown error")
        .as_ptr()
        .cast_mut()
}

/// Returns 0 or an error, as POSIX says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn strerror_r(number: c_int, buffer: *mut c_char, len: size_t) -> c_int {
    let text = strerror(number);
    let text = super::bytes_of(text);
    if len == 0 {
        return ERANGE;
    }
    let count = text.len().min(len - 1);
    ptr::copy_nonoverlapping(text.as_ptr().cast(), buffer, count);
    *buffer.add(count) = 0;
    if count < text.len() {
        ERANGE
    } else if choose(&ERRORS, number).is_none() {
        EINVAL
    } else {
        0
    }
}

/// The name that `libc` uses on some targets for the same function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __xpg_strerror_r(
    number: c_int,
    buffer: *mut c_char,
    len: size_t,
) -> c_int {
    strerror_r(number, buffer, len)
}

#[unsafe(no_mangle)]
pub extern "C" fn strsignal(number: c_int) -> *mut c_char {
    choose(&SIGNALS, number)
        .unwrap_or(SIGNALS[0])
        .as_ptr()
        .cast_mut()
}

#[unsafe(no_mangle)]
pub extern "C" fn gai_strerror(error: c_int) -> *const c_char {
    let text = match error {
        0 => c"Success",
        EAI_BADFLAGS => c"Bad value for the flags",
        EAI_NONAME => c"Name or service not known",
        EAI_AGAIN => c"Temporary failure in name resolution",
        EAI_FAIL => c"Non-recoverable failure in name resolution",
        EAI_FAMILY => c"Address family not supported",
        EAI_SOCKTYPE => c"Socket type not supported",
        EAI_SERVICE => c"Service not supported for this socket type",
        EAI_MEMORY => c"Memory allocation failure",
        EAI_SYSTEM => c"System error",
        EAI_OVERFLOW => c"Argument buffer overflow",
        _ => c"Unknown error",
    };
    text.as_ptr()
}
