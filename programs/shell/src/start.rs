//! Starts programs that go on without the one that has started them.

use ristux_language::tr;
use std::{
    env, io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::{applications::Application, kinds};

/// Starts a program in a session of its own. Process 1 cleans up after it.
pub fn start(command: &[String], directory: Option<&Path>) -> io::Result<()> {
    let (name, arguments) = command
        .split_first()
        .ok_or_else(|| io::Error::other(tr!("the command is empty")))?;
    let mut program = Command::new(name);
    if let Some(language) = ristux_language::chosen() {
        program.env("LANG", language.locale);
    }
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
    start(&app.command(&[]), home(app).as_deref())
}

/// Opens an address with a program for it. `None` if there is no such program.
pub fn open_address(programs: &[Application], address: &str) -> Option<io::Result<()>> {
    let (scheme, _) = address.split_once(':')?;
    let kind = format!("x-scheme-handler/{}", scheme.to_ascii_lowercase());
    let app = kinds::opener(programs, &kind)?;
    Some(start(
        &app.command_for_address(address),
        home(app).as_deref(),
    ))
}

/// Programs for Linux can change the directory that they start in, unless it is the home
/// directory. So they start there.
fn home(app: &Application) -> Option<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from);
    home.filter(|_| !app.is_own())
}

/// Opens a file with a program for its kind.
pub fn open(programs: &[Application], path: &Path) -> io::Result<()> {
    let kind = kinds::of(path);
    let app = kinds::opener(programs, kind)
        .ok_or_else(|| io::Error::other(tr!("no program opens files of the kind {}", kind)))?;
    let home = home(app);
    let directory = home.as_deref().or_else(|| path.parent());
    start(&app.command(&[path.to_path_buf()]), directory)
}
