//! Asks people for passphrases.

use std::{
    fs::File,
    io::{self, IsTerminal, Read, Write},
    os::fd::AsRawFd,
};

use super::Secret;

/// The message of the system without its number.
pub fn describe(err: &io::Error) -> String {
    let text = err.to_string();
    match text.find(" (os error ") {
        Some(end) => text[..end].to_owned(),
        None => text,
    }
}

/// No passphrase is longer, as on Linux.
const LONGEST: usize = 512;

/// Asks at the terminal without showing the answer, or takes one line of the input if that is no
/// terminal.
pub fn ask(question: &str) -> io::Result<Secret> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        // Byte by byte, because what follows may be for somebody else.
        return line(|byte| {
            // SAFETY: the buffer is one valid byte.
            let count = unsafe { libc::read(0, byte.as_mut_ptr().cast(), 1) };
            match count {
                0.. => Ok(count as usize),
                _ => Err(io::Error::last_os_error()),
            }
        });
    }
    let mut terminal = File::options().read(true).write(true).open("/dev/tty")?;
    ask_at(&mut terminal, question)
}

/// Asks at a terminal that is open.
pub fn ask_at(terminal: &mut File, question: &str) -> io::Result<Secret> {
    let fd = terminal.as_raw_fd();
    // SAFETY: the structure is plain data, and valid during the call.
    let old = unsafe {
        let mut settings: libc::termios = std::mem::zeroed();
        match libc::tcgetattr(fd, &raw mut settings) {
            0 => settings,
            _ => return Err(io::Error::last_os_error()),
        }
    };
    let mut quiet = old;
    quiet.c_lflag &= !libc::ECHO;
    quiet.c_lflag |= libc::ICANON | libc::ISIG;
    // SAFETY: as above.
    let set = |settings: &libc::termios| unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, settings) };
    set(&quiet);
    terminal.write_all(question.as_bytes())?;
    let answer = line(|byte| terminal.read(byte));
    set(&old);
    terminal.write_all(b"\n")?;
    answer
}

fn line(mut read: impl FnMut(&mut [u8]) -> io::Result<usize>) -> io::Result<Secret> {
    // This never grows, so that no copy stays behind.
    let mut answer = Vec::with_capacity(LONGEST);
    let mut byte = [0];
    loop {
        match read(&mut byte) {
            Ok(0) if answer.is_empty() => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) if answer.len() < LONGEST => answer.push(byte[0]),
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(Secret::from(answer))
}
