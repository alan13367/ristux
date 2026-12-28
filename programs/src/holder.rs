//! Processes that stay in the background and hold something, until another program has ended.

use std::{fs::File, io, os::fd::AsRawFd};

use crate::processes::Process;

/// A process, which stays the same one when the number is used again.
pub struct Owner {
    pid: String,
    pub started: u64,
}

impl Owner {
    pub fn find(pid: u32) -> Option<Self> {
        let pid = pid.to_string();
        let process = Process::read(&pid).filter(|process| process.state != 'Z')?;
        Some(Self {
            pid,
            started: process.started,
        })
    }

    /// The command line.
    pub fn title(&self) -> String {
        Process::read(&self.pid).map_or_else(String::new, |process| process.command_line())
    }

    /// Returns when it has ended.
    pub fn wait(&self) {
        const PIDFD_OPEN: libc::c_long = 434;
        const PAUSE: libc::c_int = 1000;
        let pid: libc::c_long = self.pid.parse().unwrap_or(0);
        // SAFETY: These are plain numbers.
        let handle = unsafe { libc::syscall(PIDFD_OPEN as _, pid, 0) };
        let mut wanted = libc::pollfd {
            fd: handle as libc::c_int,
            events: libc::POLLIN,
            revents: 0,
        };
        // Without a handle, this only waits a moment.
        while self.is_there() {
            // SAFETY: There is one of these, and it stays until the call is over.
            unsafe { libc::poll(&raw mut wanted, 1, PAUSE) };
        }
    }

    pub fn is_there(&self) -> bool {
        Process::read(&self.pid)
            .is_some_and(|process| process.state != 'Z' && process.started == self.started)
    }
}

pub enum Side {
    Holder,
    Command,
}

/// The holder must be no child of the command, which could wait for it. The caller has only one thread.
pub fn fork_twice() -> io::Result<Side> {
    // SAFETY: The caller has one thread, so its copies can go on like it.
    unsafe {
        match libc::fork() {
            -1 => Err(io::Error::last_os_error()),
            0 => {
                libc::setsid();
                match libc::fork() {
                    0 => Ok(Side::Holder),
                    result => libc::_exit(i32::from(result < 0)),
                }
            }
            child => {
                let mut status = 0;
                while libc::waitpid(child, &raw mut status, 0) < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::Interrupted {
                        return Err(err);
                    }
                }
                match status {
                    0 => Ok(Side::Command),
                    _ => Err(io::Error::other("no process for the holder")),
                }
            }
        }
    }
}

/// Lets the holder be independent of the terminal and the command that has started it.
pub fn be_alone() {
    // Whoever reads the output of the command waits until nobody has it any more.
    if let Ok(null) = File::options().read(true).write(true).open("/dev/null") {
        for number in 0..3 {
            // SAFETY: These are plain system calls.
            unsafe { libc::dup2(null.as_raw_fd(), number) };
        }
    }
    // Signals for the program that starts commands are not for this one.
    for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP, libc::SIGTERM] {
        // SAFETY: As above.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
    let _ = std::env::set_current_dir("/");
}
