//! What the programs of the desktop share.

pub mod applications;
pub mod calculation;
pub mod code;
pub mod kinds;
pub mod notices;
pub mod start;
pub mod status;
pub mod work;

use std::{
    io::{self, Write},
    os::fd::AsRawFd,
};

/// What the desktop does for its own programs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wish {
    Launcher,
    Lock,
    Unlocked,
    LogOut,
    PowerOff,
    Restart,
}

/// Asks the desktop for something. Its socket is the standard input of the programs that it has
/// started itself.
pub fn ask(wish: Wish) -> io::Result<()> {
    let line: &[u8] = match wish {
        Wish::Launcher => b"launcher\n",
        Wish::Lock => b"lock\n",
        Wish::Unlocked => b"unlocked\n",
        Wish::LogOut => b"log-out\n",
        Wish::PowerOff => b"power-off\n",
        Wish::Restart => b"restart\n",
    };
    let fd = io::stdin().as_raw_fd();
    // SAFETY: the bytes are there until the call returns.
    let sent = unsafe { libc::send(fd, line.as_ptr().cast(), line.len(), libc::MSG_NOSIGNAL) };
    match sent {
        ..0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// A mistake that nobody can do anything about while the program runs.
pub fn complain(program: &str, error: &dyn std::fmt::Display) {
    let _ = writeln!(io::stderr(), "{program}: {error}");
}
