//! Terminals, and pairs of them for programs such as `ssh`.

use core::{prelude::rust_2021::*, ptr};

use super::{calls, error_of, fail, finish, process};
use crate::*;

const DEVICES: &[u8] = b"/dev/pts/";

#[unsafe(no_mangle)]
pub unsafe extern "C" fn tcgetattr(fd: c_int, result: *mut termios) -> c_int {
    let mut found: termios = core::mem::zeroed();
    let error = finish(syscall!(SYS_ioctl, fd, TCGETS, ptr::addr_of_mut!(found)));
    if error == 0 {
        // The kernel has the speed only as a flag.
        found.__c_ispeed = found.c_cflag & CBAUD;
        found.__c_ospeed = found.c_cflag & CBAUD;
        result.write(found);
    }
    error as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn tcsetattr(fd: c_int, when: c_int, settings: *const termios) -> c_int {
    let request = match when {
        TCSANOW => TCSETS,
        TCSADRAIN => TCSETSW,
        TCSAFLUSH => TCSETSF,
        _ => return fail(EINVAL),
    };
    finish(syscall!(SYS_ioctl, fd, request, settings)) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cfmakeraw(settings: *mut termios) {
    let settings = &mut *settings;
    settings.c_iflag &= !(IGNBRK | BRKINT | PARMRK | ISTRIP | INLCR | IGNCR | ICRNL | IXON);
    settings.c_oflag &= !OPOST;
    settings.c_lflag &= !(ECHO | ECHONL | ICANON | ISIG | IEXTEN);
    settings.c_cflag &= !(CSIZE | PARENB);
    settings.c_cflag |= CS8;
    settings.c_cc[VMIN] = 1;
    settings.c_cc[VTIME] = 0;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cfgetospeed(settings: *const termios) -> speed_t {
    (*settings).c_cflag & CBAUD
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cfgetispeed(settings: *const termios) -> speed_t {
    cfgetospeed(settings)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cfsetospeed(settings: *mut termios, speed: speed_t) -> c_int {
    if speed & !CBAUD != 0 {
        return fail(EINVAL);
    }
    (*settings).c_cflag = (*settings).c_cflag & !CBAUD | speed;
    (*settings).__c_ospeed = speed;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cfsetispeed(settings: *mut termios, speed: speed_t) -> c_int {
    // 0 means the same as for output.
    if speed == 0 {
        return 0;
    }
    (*settings).__c_ispeed = speed;
    cfsetospeed(settings, speed)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cfsetspeed(settings: *mut termios, speed: speed_t) -> c_int {
    cfsetispeed(settings, speed)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn tcdrain(fd: c_int) -> c_int {
    finish(syscall!(SYS_ioctl, fd, TCSBRK, 1)) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn tcsendbreak(fd: c_int, _duration: c_int) -> c_int {
    finish(syscall!(SYS_ioctl, fd, TCSBRK, 0)) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn tcflush(fd: c_int, what: c_int) -> c_int {
    finish(syscall!(SYS_ioctl, fd, TCFLSH, what)) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn tcgetsid(fd: c_int) -> pid_t {
    let mut session: c_int = 0;
    let request = TIOCGSID;
    match finish(syscall!(SYS_ioctl, fd, request, ptr::addr_of_mut!(session))) {
        0 => session,
        _ => -1,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn tcgetpgrp(fd: c_int) -> pid_t {
    let mut group: c_int = 0;
    let request = TIOCGPGRP;
    match finish(syscall!(SYS_ioctl, fd, request, ptr::addr_of_mut!(group))) {
        0 => group,
        _ => -1,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn tcsetpgrp(fd: c_int, group: pid_t) -> c_int {
    finish(syscall!(SYS_ioctl, fd, TIOCSPGRP, ptr::addr_of!(group))) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn isatty(fd: c_int) -> c_int {
    let mut size: winsize = core::mem::zeroed();
    let result = syscall!(SYS_ioctl, fd, TIOCGWINSZ, ptr::addr_of_mut!(size));
    match error_of(result) {
        None => 1,
        Some(error) => {
            super::set_errno(error);
            0
        }
    }
}

/// Returns the error itself.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ttyname_r(fd: c_int, buffer: *mut c_char, len: size_t) -> c_int {
    if isatty(fd) == 0 {
        return *super::thread::__errno_location();
    }
    let mut path = *b"/proc/self/fd/\0\0\0\0\0\0\0\0\0\0\0";
    let mut rest = fd as c_uint;
    let digits = 1 + rest.checked_ilog10().unwrap_or(0) as usize;
    for place in (14..14 + digits).rev() {
        path[place] = b'0' + (rest % 10) as u8;
        rest /= 10;
    }
    let length = syscall!(SYS_readlink, path.as_ptr(), buffer, len);
    match error_of(length) {
        Some(error) => error,
        None if length as usize == len => ERANGE,
        None => {
            *buffer.add(length as usize) = 0;
            0
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn posix_openpt(flags: c_int) -> c_int {
    calls::open(c"/dev/ptmx".as_ptr(), flags, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getpt() -> c_int {
    posix_openpt(O_RDWR | O_NOCTTY)
}

/// The kernel has given the other side to the user already.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn grantpt(fd: c_int) -> c_int {
    let mut name = [0; 32];
    match ptsname_r(fd, name.as_mut_ptr(), name.len()) {
        0 => 0,
        error => fail(error),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unlockpt(fd: c_int) -> c_int {
    let is_locked: c_int = 0;
    finish(syscall!(
        SYS_ioctl,
        fd,
        TIOCSPTLCK,
        ptr::addr_of!(is_locked)
    )) as c_int
}

/// Returns the error itself.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ptsname_r(fd: c_int, buffer: *mut c_char, len: size_t) -> c_int {
    let mut number: c_uint = 0;
    let result = syscall!(SYS_ioctl, fd, TIOCGPTN, ptr::addr_of_mut!(number));
    if let Some(error) = error_of(result) {
        return error;
    }
    let mut digits = [0u8; 10];
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = b'0' + (number % 10) as u8;
        number /= 10;
        if number == 0 {
            break;
        }
    }
    let digits = &digits[start..];
    if DEVICES.len() + digits.len() >= len {
        return ERANGE;
    }
    let bytes = DEVICES.iter().chain(digits).chain(&[0]);
    for (index, byte) in bytes.enumerate() {
        *buffer.add(index) = *byte as c_char;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ptsname(fd: c_int) -> *mut c_char {
    static mut NAME: [c_char; 32] = [0; 32];
    let name = ptr::addr_of_mut!(NAME).cast();
    match ptsname_r(fd, name, 32) {
        0 => name,
        error => {
            super::set_errno(error);
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn openpty(
    first: *mut c_int,
    second: *mut c_int,
    name: *mut c_char,
    settings: *const termios,
    size: *const winsize,
) -> c_int {
    let own = posix_openpt(O_RDWR | O_NOCTTY);
    if own < 0 {
        return -1;
    }
    let mut path = [0; 32];
    let error = ptsname_r(own, path.as_mut_ptr(), path.len());
    let other = if error == 0 && unlockpt(own) == 0 {
        calls::open(path.as_ptr(), O_RDWR | O_NOCTTY, 0)
    } else {
        -1
    };
    if other < 0 {
        syscall!(SYS_close, own);
        return if error == 0 { -1 } else { fail(error) };
    }
    if !settings.is_null() {
        tcsetattr(other, TCSANOW, settings);
    }
    if !size.is_null() {
        syscall!(SYS_ioctl, other, TIOCSWINSZ, size);
    }
    if !name.is_null() {
        ptr::copy_nonoverlapping(path.as_ptr(), name, path.len());
    }
    *first = own;
    *second = other;
    0
}

/// Makes a terminal the one of a new session, and its standard files.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn login_tty(fd: c_int) -> c_int {
    calls::setsid();
    if finish(syscall!(SYS_ioctl, fd, TIOCSCTTY, 0)) < 0 {
        return -1;
    }
    for standard in 0..3 {
        if calls::dup2(fd, standard) < 0 {
            return -1;
        }
    }
    if fd > 2 {
        calls::close(fd);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn forkpty(
    first: *mut c_int,
    name: *mut c_char,
    settings: *const termios,
    size: *const winsize,
) -> pid_t {
    let (mut own, mut other) = (0, 0);
    if openpty(&mut own, &mut other, name, settings, size) < 0 {
        return -1;
    }
    match process::fork() {
        -1 => {
            syscall!(SYS_close, own);
            syscall!(SYS_close, other);
            -1
        }
        0 => {
            calls::close(own);
            if login_tty(other) < 0 {
                process::_exit(1);
            }
            0
        }
        child => {
            calls::close(other);
            *first = own;
            child
        }
    }
}
