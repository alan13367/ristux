//! Asks people for passwords and answers.

use std::{
    env,
    fs::File,
    io::{Read, Write},
    os::fd::AsRawFd,
    process::{Command, Stdio},
};

use crate::modes;

/// Asks for something at the terminal, even if the input is something else.
pub fn ask(question: &str, shows: bool) -> Option<String> {
    let Ok(mut terminal) = File::options().read(true).write(true).open("/dev/tty") else {
        return ask_with_program(question);
    };
    let old = modes::settings(&terminal)?;
    let fd = terminal.as_raw_fd();
    // SAFETY: The structures are valid during the calls.
    let set = |settings: &libc::termios| unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, settings) };
    let mut quiet = old;
    quiet.c_lflag &= !libc::ECHO;
    quiet.c_lflag |= libc::ICANON | libc::ISIG;
    if !shows {
        set(&quiet);
    }
    let _ = terminal.write_all(question.as_bytes());
    let mut line = Vec::new();
    let mut byte = [0];
    let is_read = loop {
        match terminal.read(&mut byte) {
            Ok(1) if byte[0] == b'\n' => break true,
            Ok(1) => line.push(byte[0]),
            _ => break false,
        }
    };
    if !shows {
        set(&old);
        let _ = terminal.write_all(b"\n");
    }
    is_read.then(|| String::from_utf8_lossy(&line).into_owned())
}

fn ask_with_program(question: &str) -> Option<String> {
    let program = env::var_os("SSH_ASKPASS")?;
    let output = Command::new(program)
        .arg(question)
        .stderr(Stdio::inherit())
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let line = text.lines().next().unwrap_or_default().to_owned();
    output.status.success().then_some(line)
}
