#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use core::ptr;
use ristux_userland::{installer_support as inst, sys};

fn installer_mode() -> bool {
    let Some(cmdline) = inst::read_file(b"/proc/cmdline") else {
        return false;
    };
    cmdline
        .split(|byte| byte.is_ascii_whitespace())
        .any(|part| part == b"ristux.mode=install")
}

/// Opens the console as the standard files. When a session ends, those that were open
/// before are dead.
fn open_console() {
    const O_RDWR: i32 = 2;
    let console = sys::open(b"/dev/console\0".as_ptr(), O_RDWR, 0);
    if console < 0 {
        return;
    }
    let console = console as i32;
    for fd in 0..3 {
        if fd != console {
            let _ = sys::dup2(console, fd);
        }
    }
    if console > 2 {
        let _ = sys::close(console);
    }
}

/// Runs a program in a session of its own that has the console, and returns its status.
/// Ends the processes that nobody else waits for meanwhile.
fn run_session(path: &[u8]) -> Option<i32> {
    const TIOCSCTTY: usize = 0x540e;
    let pid = sys::fork();
    if pid < 0 {
        let _ = sys::write(2, b"init: fork failed\n");
        let _ = sys::nanosleep(&sys::Timespec {
            tv_sec: 1,
            tv_nsec: 0,
        });
        return None;
    }
    if pid == 0 {
        let _ = sys::setsid();
        let _ = sys::ioctl(0, TIOCSCTTY, 0);
        let argv: [*const u8; 2] = [path.as_ptr(), ptr::null()];
        // The console of the kernel knows the sequences of the one of Linux.
        let envp: [*const u8; 2] = [c"TERM=linux".as_ptr().cast(), ptr::null()];
        let _ = sys::execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
        let _ = sys::write(2, b"init: cannot start ");
        let _ = sys::write(2, &path[..path.len() - 1]);
        let _ = sys::write(2, b"\n");
        sys::exit(127);
    }
    let mut status: i32 = 0;
    loop {
        let waited = sys::wait4(-1, &raw mut status, 0, 0);
        if waited == pid || waited < 0 {
            break;
        }
    }
    open_console();
    Some(sys::exit_code(status))
}

fn run_installer() -> bool {
    let _ = sys::write(1, b"init: installer mode; spawning /bin/ristux-install\n");
    if run_session(b"/bin/ristux-install\0") == Some(0) {
        let _ = sys::write(1, b"init: installer completed; spawning /bin/login\n");
        true
    } else {
        let _ = sys::write(1, b"init: installer exited without installing\n");
        false
    }
}

fn rescue_shell_loop() -> ! {
    let _ = sys::write(1, b"init: spawning installer rescue shell (/bin/sh)\n");
    loop {
        let _ = run_session(b"/bin/sh\0");
        let _ = sys::write(1, b"init: rescue shell exited; respawning\n");
    }
}

fn main(_args: &[&[u8]]) -> i32 {
    if installer_mode() && !run_installer() {
        rescue_shell_loop();
    }

    inst::load_console_settings();
    if let Some(name) = inst::read_file(b"/etc/hostname") {
        let name = name.trim_ascii();
        let _ = sys::sethostname(name.as_ptr(), name.len());
    }

    let _ = sys::write(1, b"init: spawning /bin/login\n");

    loop {
        let _ = run_session(b"/bin/login\0");
        let _ = sys::write(1, b"init: /bin/login exited; respawning\n");
    }
}

ristux_userland::program_main!(main);
