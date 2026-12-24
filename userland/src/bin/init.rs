#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use core::{ffi::CStr, ptr};
use ristux_userland::{installer_support as inst, sys};

/// Whether the system runs from the installer, in memory.
fn is_live() -> bool {
    let Some(cmdline) = inst::read_file(b"/proc/cmdline") else {
        return false;
    };
    cmdline
        .split(|byte| byte.is_ascii_whitespace())
        .any(|part| part == b"ristux.mode=live")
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
const SIG_SETMASK: i32 = 2;
/// All that the first program listens to. They stay blocked, and `rt_sigtimedwait` takes them.
const SIGNALS: u64 = {
    let mut set = 0;
    let numbers = [
        sys::SIGCHLD,
        sys::SIGTERM,
        sys::SIGUSR1,
        sys::SIGUSR2,
        sys::SIGPWR,
    ];
    let mut index = 0;
    while index < numbers.len() {
        set |= 1 << (numbers[index] - 1);
        index += 1;
    }
    set
};

/// Takes the results of programs that have ended, also of those whose parents are gone.
/// Returns whether there are others, and the status of `wanted` if it has ended.
fn reap(wanted: isize) -> (bool, Option<i32>) {
    const WNOHANG: i32 = 1;
    let mut result = None;
    loop {
        let mut status = 0;
        match sys::wait4(-1, &raw mut status, WNOHANG, 0) {
            0 => return (true, result),
            pid if pid < 0 => return (false, result),
            pid if pid == wanted => result = Some(status),
            _ => {}
        }
    }
}

/// Waits for a program, and meanwhile for the wish to turn the computer off.
fn wait_for(pid: isize) -> i32 {
    loop {
        if let (_, Some(status)) = reap(pid) {
            return status;
        }
        match u8::try_from(sys::rt_sigtimedwait(&SIGNALS, None)).unwrap_or(0) {
            sys::SIGTERM => shut_down(sys::LINUX_REBOOT_CMD_RESTART),
            sys::SIGUSR1 => shut_down(sys::LINUX_REBOOT_CMD_HALT),
            sys::SIGUSR2 | sys::SIGPWR => shut_down(sys::LINUX_REBOOT_CMD_POWER_OFF),
            _ => {}
        }
    }
}

/// Ends all programs, and then the system. They get some time to save what they do.
fn shut_down(command: usize) {
    const STEPS: [(u8, u64); 3] = [
        (sys::SIGTERM, 300),
        // Shells only end with this one.
        (sys::SIGHUP, 5000),
        (sys::SIGKILL, 1000),
    ];
    let _ = sys::write(1, b"\ninit: ending all programs\n");
    for (signal, millis) in STEPS {
        let _ = sys::kill(-1, signal);
        let _ = sys::kill(-1, sys::SIGCONT);
        if all_end_within(millis) {
            break;
        }
    }
    let _ = sys::reboot(command);
    let _ = sys::write(2, b"init: the kernel did not turn the computer off\n");
}

fn uptime_millis() -> u64 {
    const CLOCK_MONOTONIC: i32 = 1;
    let mut time = sys::Timespec::default();
    let _ = sys::clock_gettime(CLOCK_MONOTONIC, &mut time);
    (time.tv_sec * 1000 + time.tv_nsec / 1_000_000) as u64
}

fn all_end_within(millis: u64) -> bool {
    let end = uptime_millis() + millis;
    loop {
        if !reap(0).0 {
            return true;
        }
        let left = end.saturating_sub(uptime_millis());
        if left == 0 {
            return false;
        }
        let timeout = sys::Timespec {
            tv_sec: (left / 1000) as i64,
            tv_nsec: (left % 1000 * 1_000_000) as i64,
        };
        let _ = sys::rt_sigtimedwait(&(1 << (sys::SIGCHLD - 1)), Some(&timeout));
    }
}

/// At most three words.
fn run_session(command: &[&CStr]) -> Option<i32> {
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
        let _ = sys::rt_sigprocmask(SIG_SETMASK, &0, ptr::null_mut(), 8);
        let _ = sys::setsid();
        let _ = sys::ioctl(0, TIOCSCTTY, 0);
        let path = command[0].as_ptr().cast();
        let mut argv = [ptr::null(); 4];
        for (place, word) in argv.iter_mut().zip(command) {
            *place = word.as_ptr().cast();
        }
        let envp: [*const u8; 3] = [
            c"TERM=xterm-256color".as_ptr().cast(),
            c"COLORTERM=truecolor".as_ptr().cast(),
            ptr::null(),
        ];
        let _ = sys::execve(path, argv.as_ptr(), envp.as_ptr());
        let _ = sys::write(2, b"init: cannot start ");
        let _ = sys::write(2, command[0].to_bytes());
        let _ = sys::write(2, b"\n");
        sys::exit(127);
    }
    let status = wait_for(pid);
    open_console();
    Some(sys::exit_code(status))
}

/// Offers to install the system or to try it, again and again.
fn run_live() -> ! {
    /// What `ristux-setup` returns if the user wants to try the system.
    const TRY: i32 = 10;
    loop {
        let status = run_session(&[c"/bin/ristux-setup"]);
        if status != Some(TRY) && status != Some(0) {
            let _ = sys::write(
                1,
                b"init: the setup ended; log out of this shell to start it again\n",
            );
        }
        // The sample user has no password.
        let _ = run_session(&[c"/bin/login", c"-f", c"alice"]);
    }
}

fn main(_args: &[&[u8]]) -> i32 {
    let _ = sys::rt_sigprocmask(SIG_SETMASK, &SIGNALS, ptr::null_mut(), 8);
    inst::load_console_settings();
    if let Some(name) = inst::read_file(b"/etc/hostname") {
        let name = name.trim_ascii();
        let _ = sys::sethostname(name.as_ptr(), name.len());
    }

    if is_live() {
        run_live();
    }

    let _ = sys::write(1, b"init: spawning /bin/login\n");

    loop {
        let _ = run_session(&[c"/bin/login"]);
        let _ = sys::write(1, b"init: /bin/login exited; respawning\n");
    }
}

ristux_userland::program_main!(main);
