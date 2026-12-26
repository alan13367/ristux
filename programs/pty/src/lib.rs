//! A program in a pseudo terminal, for those that show terminals.

use std::{
    collections::VecDeque,
    ffi::{CStr, OsString},
    fs::File,
    io::{self, ErrorKind, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd},
        unix::{
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::{Command, Stdio},
    thread,
};

pub struct Shell {
    terminal: File,
    /// Can be read when the program has ended, and then has its status.
    end: UnixStream,
    process: u32,
    path: String,
    /// What the program has not taken yet.
    input: VecDeque<u8>,
}

/// More than this waits only for a program that does not read, and is lost.
const MOST_INPUT: usize = 32 << 20;

fn checked(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

/// Both ends of a new pseudo terminal, and the path of the one for programs.
pub fn open() -> io::Result<(File, File, String)> {
    let mut path = [0; 64];
    // SAFETY: the number is that of a new file, and the path has a zero at the end if there is no
    // error.
    let (ours, path) = unsafe {
        let ours = checked(libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY))?;
        let ours = File::from_raw_fd(ours);
        let fd = ours.as_raw_fd();
        checked(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC))?;
        checked(libc::grantpt(fd))?;
        checked(libc::unlockpt(fd))?;
        #[cfg(target_os = "linux")]
        match libc::ptsname_r(fd, path.as_mut_ptr(), path.len()) {
            0 => {}
            error => return Err(io::Error::from_raw_os_error(error)),
        }
        // Only the tests run elsewhere, one after the other.
        #[cfg(not(target_os = "linux"))]
        libc::strncpy(path.as_mut_ptr(), libc::ptsname(fd), 63);
        let path = CStr::from_ptr(path.as_ptr()).to_string_lossy().into_owned();
        checked(libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK))?;
        (ours, path)
    };
    let mut options = File::options();
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOCTTY);
    let theirs = options.read(true).write(true).open(&path)?;
    Ok((ours, theirs, path))
}

/// A command with its arguments, in a directory if it matters.
pub fn command(words: &[OsString], directory: Option<&Path>) -> Command {
    let mut command = Command::new(&words[0]);
    command.args(&words[1..]);
    if let Some(directory) = directory {
        command.current_dir(directory);
    }
    command
}

/// Characters whose bytes come in several parts.
#[derive(Default)]
pub struct Decoder {
    rest: Vec<u8>,
}

impl Decoder {
    pub fn decode(&mut self, bytes: &[u8], mut write: impl FnMut(char)) {
        self.rest.extend(bytes);
        let bytes = std::mem::take(&mut self.rest);
        let mut chunks = bytes.utf8_chunks().peekable();
        while let Some(chunk) = chunks.next() {
            chunk.valid().chars().for_each(&mut write);
            let invalid = chunk.invalid();
            let is_unfinished = std::str::from_utf8(invalid)
                .err()
                .is_some_and(|error| error.error_len().is_none());
            if chunks.peek().is_none() && is_unfinished {
                self.rest = invalid.to_vec();
            } else if !invalid.is_empty() {
                write(char::REPLACEMENT_CHARACTER);
            }
        }
    }
}

impl Shell {
    /// Starts a program in a terminal with this number of rows and columns.
    pub fn start(mut program: Command, size: (usize, usize)) -> io::Result<Self> {
        program
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor");
        Self::start_as_is(program, size)
    }

    /// The same for a program that finds the kind of terminal in its environment already.
    pub fn start_as_is(mut program: Command, size: (usize, usize)) -> io::Result<Self> {
        let (terminal, theirs, path) = open()?;
        let (end, mut other_end) = UnixStream::pair()?;
        program
            .stdin(Stdio::from(theirs.try_clone()?))
            .stdout(Stdio::from(theirs.try_clone()?))
            .stderr(Stdio::from(theirs));
        // SAFETY: both calls are allowed between `fork` and `exec`. The terminal is standard input
        // there.
        unsafe {
            program.pre_exec(|| {
                // What this program ignores is not for the other one, which has to end with
                // its terminal.
                for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM] {
                    libc::signal(signal, libc::SIG_DFL);
                }
                checked(libc::setsid())?;
                checked(libc::ioctl(0, libc::TIOCSCTTY as _, 0)).map(|_| ())
            });
        }
        let mut shell = Self {
            terminal,
            path,
            end,
            process: 0,
            input: VecDeque::new(),
        };
        shell.set_size(size)?;
        let mut child = program.spawn()?;
        shell.process = child.id();
        // It still has the other end of the terminal, which would never close.
        drop(program);
        thread::spawn(move || {
            let status = child.wait().ok();
            let code = status.and_then(|status| {
                let signal = status.signal().map(|signal| 128 + signal);
                status.code().or(signal)
            });
            let _ = other_end.write_all(&[code.unwrap_or(1) as u8]);
        });
        Ok(shell)
    }

    /// The path of the terminal that the program sees.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The number of the program that was started.
    pub fn process(&self) -> u32 {
        self.process
    }

    pub fn terminal(&self) -> BorrowedFd<'_> {
        self.terminal.as_fd()
    }

    pub fn end(&self) -> BorrowedFd<'_> {
        self.end.as_fd()
    }

    /// The status of the program, after its end.
    pub fn status(&mut self) -> u8 {
        let mut status = [1];
        let _ = self.end.read_exact(&mut status);
        status[0]
    }

    /// With the number of rows and columns.
    pub fn set_size(&self, (rows, columns): (usize, usize)) -> io::Result<()> {
        let size = libc::winsize {
            ws_row: rows as u16,
            ws_col: columns as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let fd = self.terminal.as_raw_fd();
        // SAFETY: the kernel only reads the structure.
        checked(unsafe { libc::ioctl(fd, libc::TIOCSWINSZ as _, &raw const size) }).map(|_| ())
    }

    /// Reads what the program has written. Returns how much it was, and `None` if nothing can come
    /// any more.
    pub fn read(&mut self, bytes: &mut [u8]) -> Option<usize> {
        loop {
            match self.terminal.read(bytes) {
                Ok(0) => return None,
                Ok(len) => return Some(len),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Some(0),
                Err(_) => return None,
            }
        }
    }

    pub fn type_text(&mut self, bytes: &[u8]) {
        if self.input.len() + bytes.len() <= MOST_INPUT {
            self.input.extend(bytes);
        }
        self.write();
    }

    pub fn has_input(&self) -> bool {
        !self.input.is_empty()
    }

    /// Gives the program as much as it takes now.
    pub fn write(&mut self) {
        while !self.input.is_empty() {
            match self.terminal.write(self.input.as_slices().0) {
                Ok(len) => drop(self.input.drain(..len)),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => {
                    if error.kind() != ErrorKind::WouldBlock {
                        self.input.clear();
                    }
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_talks_through_a_terminal() {
        let script = "stty size; read line; echo \"<$line>\"; exit 3";
        let words = ["/bin/sh", "-c", script].map(OsString::from);
        let mut shell = Shell::start(command(&words, None), (7, 31)).unwrap();
        shell.type_text(b"hello\r");
        let mut text = String::new();
        let mut bytes = [0; 256];
        for _ in 0..1000 {
            let len = shell.read(&mut bytes).unwrap_or(0);
            text.push_str(&String::from_utf8_lossy(&bytes[..len]));
            if text.contains("<hello>") {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(text.contains("7 31") && text.contains("<hello>"), "{text}");
        assert_eq!(shell.status(), 3);
    }
}
