//! Several small commands in one program, which tells by its name what to be.

mod boot_menu;
mod disks;
mod getopt;
mod hardware;
mod mounts;
mod net;
mod processes;
mod sound;
mod system;
mod top;
mod tree;
mod usb;

use std::{
    env,
    os::unix::ffi::OsStrExt,
    process::{Command, ExitCode},
};

use ristux_programs::{
    args::{self, Found, Known},
    end_with_reader,
};

/// What a command gives: its exit status, or a message and the status that goes with it.
pub type Outcome = Result<u8, (u8, String)>;

const COMMANDS: &[(&str, fn() -> Outcome)] = &[
    ("amixer", sound::amixer),
    ("aplay", sound::aplay),
    ("arecord", sound::arecord),
    ("blkid", disks::blkid),
    ("chvt", system::chvt),
    ("efibootmgr", boot_menu::efibootmgr),
    ("findmnt", mounts::findmnt),
    ("flock", system::flock),
    ("getent", system::getent),
    ("getopt", getopt::run),
    ("killall", processes::killall),
    ("lsblk", disks::lsblk),
    ("lscpu", system::lscpu),
    ("lspci", hardware::lspci),
    ("lsusb", usb::lsusb),
    ("mountpoint", system::mountpoint),
    ("nc", net::nc),
    ("pstree", processes::pstree),
    ("setsid", system::setsid),
    ("speaker-test", sound::speaker_test),
    ("ss", net::ss),
    ("strings", system::strings),
    ("top", top::run),
    ("tree", tree::run),
    ("watch", processes::watch),
];

/// Reads the options, and answers `--help` and `--version`, which are `h` and `V`.
pub fn options(known: &Known, name: &str, help: &str) -> Result<Option<Found>, (u8, String)> {
    let found = known.parse(args::all()).map_err(|err| {
        (
            1,
            format!("{err}\nTry '{name} --help' for more information."),
        )
    })?;
    let has = |wanted: char| found.options.iter().any(|(letter, _)| *letter == wanted);
    if has('\u{1}') {
        print!("{help}");
        return Ok(None);
    }
    if has('\u{2}') {
        println!("{name} (ristux) {}", env!("CARGO_PKG_VERSION"));
        return Ok(None);
    }
    Ok(Some(found))
}

pub fn shown(text: &[u8]) -> String {
    String::from_utf8_lossy(text).into_owned()
}

/// A command from words that were given as arguments.
pub fn command(words: &[Vec<u8>]) -> Command {
    let os = |word: &Vec<u8>| std::ffi::OsStr::from_bytes(word).to_owned();
    let mut command = Command::new(words.first().map(os).unwrap_or_default());
    command.args(words.iter().skip(1).map(os));
    command
}

fn main() -> ExitCode {
    end_with_reader();
    let called = env::args_os().next().unwrap_or_default();
    let called = called.to_string_lossy().into_owned();
    let called = called.rsplit('/').next().unwrap_or_default();
    let Some((name, run)) = COMMANDS.iter().find(|(name, _)| *name == called) else {
        let names: Vec<&str> = COMMANDS.iter().map(|(name, _)| *name).collect();
        eprintln!(
            "This program has to be called as one of: {}",
            names.join(" ")
        );
        return ExitCode::FAILURE;
    };
    match run() {
        Ok(status) => ExitCode::from(status),
        Err((status, message)) => {
            if !message.is_empty() {
                eprintln!("{name}: {message}");
            }
            ExitCode::from(status)
        }
    }
}
