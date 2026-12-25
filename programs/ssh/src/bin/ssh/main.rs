//! `ssh` runs programs on other computers.

mod login;
mod options;
mod session;

use std::{env, fs::File, os::fd::AsRawFd, process::ExitCode};

use options::{Arguments, Options};
use ristux_programs::describe;
use ristux_ssh::wire::Error;

/// Everything that goes wrong here has this status, and not that of the program over there.
const FAILED: u8 = 255;

fn run() -> Result<u8, String> {
    let args: Vec<_> = env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let arguments = Arguments::parse(&args)?;
    if arguments.shows_version {
        eprintln!("OpenSSH_9.9p1 Ristux");
        return Ok(0);
    }
    if let Some(path) = &arguments.log {
        let file = File::options().append(true).create(true).open(path);
        let file =
            file.map_err(|err| format!("Couldn't open logfile {path}: {}", describe(&err)))?;
        // SAFETY: Both are open files.
        unsafe { libc::dup2(file.as_raw_fd(), 2) };
    }
    let options = Options::new(&arguments)?;
    if arguments.only_shows {
        options.show();
        return Ok(0);
    }
    if !ristux_programs::http::tls::is_supported() {
        return Err("ssh: the processor of this computer is too old for the encryption".into());
    }
    let place = format!("{} port {}", options.host, options.port);
    let failed = |err: Error| match err {
        Error::Refused(why)
            if why.starts_with("connect to") || why.starts_with("Could not res") =>
        {
            format!("ssh: {why}")
        }
        Error::Refused(why) => why,
        Error::Io(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            format!("Connection closed by {place}")
        }
        Error::Io(err) => format!("Connection to {place} failed: {}", describe(&err)),
        Error::Disconnected(why) => {
            format!("Received disconnect from {place}: {why}\nDisconnected from {place}")
        }
        err => format!("Connection to {place}: {err}"),
    };
    let wire = login::log_in(&options).map_err(failed)?;
    session::run(&options, wire).map_err(failed)
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => ExitCode::from(status),
        Err(err) => {
            if !err.is_empty() {
                eprintln!("{err}");
            }
            ExitCode::from(FAILED)
        }
    }
}
