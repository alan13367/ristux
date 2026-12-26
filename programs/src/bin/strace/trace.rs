//! `ptrace`, with which the kernel lets one program watch another one.

use std::{io, ptr};

use libc::{c_int, c_ulong, pid_t};

use crate::arguments::Args;

pub const OPTIONS: c_int = libc::PTRACE_O_TRACESYSGOOD | libc::PTRACE_O_TRACEEXEC;
/// The same, with new threads and processes.
pub const FOLLOW: c_int =
    libc::PTRACE_O_TRACEFORK | libc::PTRACE_O_TRACEVFORK | libc::PTRACE_O_TRACECLONE;

/// Where a thread has stopped.
pub struct Stop {
    pub kind: StopKind,
    /// Where the program is.
    pub place: u64,
    pub stack: u64,
}

pub enum StopKind {
    Begin { number: u64, args: Args },
    End { value: i64, is_error: bool },
    Other,
}

fn done(result: libc::c_long) -> io::Result<()> {
    match result {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

pub fn seize(pid: pid_t, options: c_int) -> io::Result<()> {
    // SAFETY: these calls only take numbers.
    unsafe {
        done(libc::ptrace(
            libc::PTRACE_SEIZE,
            pid,
            0 as c_ulong,
            options as c_ulong,
        ))?;
        done(libc::ptrace(
            libc::PTRACE_INTERRUPT,
            pid,
            0 as c_ulong,
            0 as c_ulong,
        ))
    }
}

/// Lets a thread go on until its next call or signal.
pub fn go_on(pid: pid_t, signal: c_int) {
    // SAFETY: as above. The thread can have ended meanwhile, which the next `wait4` says.
    unsafe { libc::ptrace(libc::PTRACE_SYSCALL, pid, 0 as c_ulong, signal as c_ulong) };
}

/// Leaves a thread stopped together with its process.
pub fn listen(pid: pid_t) {
    // SAFETY: as above.
    unsafe { libc::ptrace(libc::PTRACE_LISTEN, pid, 0 as c_ulong, 0 as c_ulong) };
}

pub fn detach(pid: pid_t) {
    // SAFETY: as above.
    unsafe { libc::ptrace(libc::PTRACE_DETACH, pid, 0 as c_ulong, 0 as c_ulong) };
}

/// More about an event, such as the number of a new process.
pub fn message(pid: pid_t) -> pid_t {
    let mut message: c_ulong = 0;
    // SAFETY: the kernel writes one number.
    unsafe {
        libc::ptrace(
            libc::PTRACE_GETEVENTMSG,
            pid,
            0 as c_ulong,
            &raw mut message,
        );
    }
    message as pid_t
}

pub fn signal(pid: pid_t) -> Option<[u8; 128]> {
    let mut info = [0u8; 128];
    // SAFETY: `siginfo_t` has this length.
    let result = unsafe {
        libc::ptrace(
            libc::PTRACE_GETSIGINFO,
            pid,
            0 as c_ulong,
            info.as_mut_ptr(),
        )
    };
    (result == 0).then_some(info)
}

pub fn stop(pid: pid_t) -> Option<Stop> {
    const GET_SYSCALL_INFO: c_int = 0x420e;
    let mut words = [0u64; 11];
    // SAFETY: the kernel gets the length of the place.
    let result = unsafe {
        libc::ptrace(
            GET_SYSCALL_INFO as _,
            pid,
            size_of_val(&words),
            words.as_mut_ptr(),
        )
    };
    if result < 0 {
        return None;
    }
    let kind = match words[0] as u8 {
        1 => StopKind::Begin {
            number: words[3],
            args: [words[4], words[5], words[6], words[7], words[8], words[9]],
        },
        2 => StopKind::End {
            value: words[3] as i64,
            is_error: words[4] as u8 != 0,
        },
        _ => StopKind::Other,
    };
    Some(Stop {
        kind,
        place: words[1],
        stack: words[2],
    })
}

/// Leaves a call out that begins, or gives it another result when it ends.
#[cfg(target_arch = "x86_64")]
pub fn change(pid: pid_t, number: Option<u64>, result: Option<i64>) {
    let mut registers = std::mem::MaybeUninit::<libc::user_regs_struct>::uninit();
    // SAFETY: the kernel fills all registers if it says so, and reads them again.
    unsafe {
        let place = registers.as_mut_ptr();
        if libc::ptrace(libc::PTRACE_GETREGS, pid, 0 as c_ulong, place) != 0 {
            return;
        }
        let mut registers = registers.assume_init();
        if let Some(number) = number {
            registers.orig_rax = number;
        }
        if let Some(result) = result {
            registers.rax = result as u64;
        }
        libc::ptrace(libc::PTRACE_SETREGS, pid, 0 as c_ulong, &raw mut registers);
    }
}

/// Only for comparing this program with the original one elsewhere.
#[cfg(not(target_arch = "x86_64"))]
pub fn change(pid: pid_t, number: Option<u64>, result: Option<i64>) {
    const GENERAL: usize = 1;
    const CALL: usize = 0x404;
    let set = |request: c_int, set: usize, place: *mut u8, len: usize| {
        let mut part = libc::iovec {
            iov_base: place.cast(),
            iov_len: len,
        };
        // SAFETY: the place has this length.
        unsafe { libc::ptrace(request as _, pid, set, &raw mut part) }
    };
    if let Some(number) = number {
        let mut number = number as u32;
        set(0x4205, CALL, (&raw mut number).cast(), 4);
    }
    if let Some(result) = result {
        let mut registers = [0u64; 34];
        let len = size_of_val(&registers);
        set(0x4204, GENERAL, registers.as_mut_ptr().cast(), len);
        registers[0] = result as u64;
        set(0x4205, GENERAL, registers.as_mut_ptr().cast(), len);
    }
}

/// How a thread has changed.
pub struct Change {
    pub pid: pid_t,
    pub status: c_int,
    /// Time on a CPU so far, in microseconds.
    pub used: u64,
}

/// Waits for the next change of anything that is watched.
pub fn wait() -> io::Result<Change> {
    let mut status = 0;
    // SAFETY: only numbers are in it.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: the kernel writes to these two.
    let pid = unsafe { libc::wait4(-1, &mut status, libc::__WALL, &mut usage) };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    let micros = |time: libc::timeval| time.tv_sec as u64 * 1_000_000 + time.tv_usec as u64;
    // Ristux counts all time as that of the program.
    let used = match cfg!(target_arch = "x86_64") {
        true => micros(usage.ru_utime) + micros(usage.ru_stime),
        false => micros(usage.ru_stime),
    };
    Ok(Change { pid, status, used })
}

/// Lets the signals that end a program only interrupt `wait`.
pub fn catch_signals(handler: extern "C" fn(c_int)) {
    for signal in [
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGPIPE,
        libc::SIGTERM,
    ] {
        // SAFETY: the handler only stores a number.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler as *const () as usize;
            libc::sigaction(signal, &action, ptr::null_mut());
        }
    }
}

/// Keeps those signals away.
pub fn block_signals() {
    // SAFETY: this only changes the mask of this program.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGPIPE,
            libc::SIGTERM,
        ] {
            libc::sigaddset(&mut set, signal);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &set, ptr::null_mut());
    }
}

/// Ends this program by a signal, as the one that it has watched.
pub fn end_by(signal: c_int) {
    // SAFETY: the first two only change what the signal does.
    unsafe {
        let no_file = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        libc::setrlimit(libc::RLIMIT_CORE, &no_file);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::signal(signal, libc::SIG_DFL);
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, signal);
        libc::sigprocmask(libc::SIG_UNBLOCK, &set, ptr::null_mut());
        libc::raise(signal);
    }
}
