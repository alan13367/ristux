//! The terminal that a program shows its output on.

use std::{
    io::{self, Write},
    mem,
    os::fd::RawFd,
    process::{Command, Stdio},
};

/// Rows and columns, unless the file is no terminal, or does not know.
pub fn size(file: RawFd) -> Option<(usize, usize)> {
    // SAFETY: The structure has room for the answer.
    let size = unsafe {
        let mut size: libc::winsize = mem::zeroed();
        libc::ioctl(file, libc::TIOCGWINSZ, &mut size);
        size
    };
    let is_known = size.ws_row > 0 && size.ws_col > 0;
    is_known.then(|| (size.ws_row.into(), size.ws_col.into()))
}

/// How wide output can be: as `COLUMNS` says, or like the terminal, or 80.
pub fn width() -> usize {
    let wanted = std::env::var("COLUMNS").ok();
    let wanted = wanted.and_then(|text| text.parse().ok());
    wanted.unwrap_or_else(|| size(1).map_or(80, |(_, columns)| columns))
}

/// Shows text with the program that `PAGER` names, or with `less`, which ends at once if the
/// text fits on the screen.
pub fn page(text: &str) -> io::Result<()> {
    let wanted = std::env::var("PAGER")
        .ok()
        .filter(|name| !name.trim().is_empty());
    let mut child = Command::new("sh")
        .args(["-c", wanted.as_deref().unwrap_or("less -FRX")])
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut input) = child.stdin.take() {
        match input.write_all(text.as_bytes()) {
            // Whoever has read enough leaves.
            Err(err) if err.kind() != io::ErrorKind::BrokenPipe => return Err(err),
            _ => {}
        }
    }
    child.wait().map(drop)
}

/// Standard input without lines and echo, until this is dropped.
pub struct Keys(libc::termios);

impl Keys {
    pub fn new() -> io::Result<Self> {
        // SAFETY: The structures are valid during the calls.
        unsafe {
            let mut old: libc::termios = mem::zeroed();
            if libc::tcgetattr(0, &mut old) < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut new = old;
            new.c_lflag &= !(libc::ICANON | libc::ECHO);
            new.c_cc[libc::VMIN] = 1;
            new.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(0, libc::TCSANOW, &new) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(old))
        }
    }

    /// The next byte, if one comes within this time.
    pub fn next(&self, milliseconds: u64) -> Option<u8> {
        wait_for_input(0, milliseconds).then(|| {
            let mut byte = 0u8;
            // SAFETY: There is room for one byte.
            let count = unsafe { libc::read(0, (&raw mut byte).cast(), 1) };
            (count == 1).then_some(byte)
        })?
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        // SAFETY: The structure is valid.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.0) };
    }
}

/// Whether there is something to read, or the end, within this time.
pub fn wait_for_input(file: RawFd, milliseconds: u64) -> bool {
    let mut wanted = libc::pollfd {
        fd: file,
        events: libc::POLLIN,
        revents: 0,
    };
    let milliseconds = milliseconds.min(i32::MAX as u64) as i32;
    // SAFETY: The structure is valid during the call.
    unsafe { libc::poll(&mut wanted, 1, milliseconds) > 0 }
}
