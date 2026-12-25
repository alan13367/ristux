//! Starts programs that go on without the one that has started them.

use std::{
    io,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
};

use crate::{applications::Application, kinds};

/// Starts a program in a session of its own. Process 1 cleans up after it.
pub fn start(command: &[String], directory: Option<&Path>) -> io::Result<()> {
    let (name, arguments) = command
        .split_first()
        .ok_or_else(|| io::Error::other("the command is empty"))?;
    let mut program = Command::new(name);
    program.args(arguments).stdin(Stdio::null());
    if let Some(directory) = directory {
        program.current_dir(directory);
    }
    // SAFETY: only calls that are allowed between `fork` and `exec`.
    unsafe {
        program.pre_exec(|| {
            libc::setsid();
            // The child in between ends at once, so nobody has to wait for the program.
            match libc::fork() {
                0 => Ok(()),
                ..0 => Err(io::Error::last_os_error()),
                _ => libc::_exit(0),
            }
        });
    }
    program.spawn()?.wait()?;
    Ok(())
}

pub fn application(app: &Application) -> io::Result<()> {
    start(&app.command(&[]), None)
}

/// Opens a file with a program for its kind.
pub fn open(programs: &[Application], path: &Path) -> io::Result<()> {
    let kind = kinds::of(path);
    let app = kinds::opener(programs, kind)
        .ok_or_else(|| io::Error::other(format!("no program opens files of the kind {kind}")))?;
    start(&app.command(&[path.to_path_buf()]), path.parent())
}
