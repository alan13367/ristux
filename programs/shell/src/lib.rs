//! What the programs of the desktop share.

pub mod agenda;
pub mod alarms;
pub mod applications;
pub mod asking;
pub mod calculation;
pub mod choosing;
pub mod code;
pub mod errand;
pub mod kinds;
pub mod notices;
pub mod parts;
pub mod reminders;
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
    send(line)
}

/// Lets a model do something on the screen.
pub fn start_task(task: &str) -> io::Result<()> {
    const MOST_LETTERS: usize = 1000;
    let words: Vec<&str> = task.split_whitespace().collect();
    let task: String = words.join(" ").chars().take(MOST_LETTERS).collect();
    send(format!("task {task}\n").as_bytes())
}

fn send(line: &[u8]) -> io::Result<()> {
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
