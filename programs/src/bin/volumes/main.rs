//! Attaches, makes, and checks volumes: one program with the names of several.

mod attach;
mod check;
mod make;
mod parted;
mod service;
mod sticks;

use std::{env, process::ExitCode};

use ristux_programs::{
    args::{self, Found, Known},
    end_with_reader,
};

/// What a command gives: its exit status, or a message and the status that goes with it.
pub type Outcome = Result<u8, (u8, String)>;

const COMMANDS: &[(&str, fn(&str) -> Outcome)] = &[
    ("e2fsck", check::ext2),
    ("eject", sticks::eject),
    ("fsck", check::any),
    ("fsck.exfat", check::fat),
    ("fsck.ext2", check::ext2),
    ("fsck.ext3", check::ext2),
    ("fsck.fat", check::fat),
    ("fsck.msdos", check::fat),
    ("fsck.vfat", check::fat),
    ("mkdosfs", make::fat),
    ("mke2fs", make::ext2),
    ("mkfs", make::any),
    ("mkfs.exfat", make::exfat),
    ("mkfs.ext2", make::ext2),
    ("mkfs.ext3", make::ext2),
    ("mkfs.fat", make::fat),
    ("mkfs.msdos", make::fat),
    ("mkfs.vfat", make::fat),
    ("mount", attach::mount),
    ("parted", parted::parted),
    ("udisksctl", sticks::udisksctl),
    ("umount", attach::umount),
    // As a service, it opens sticks by itself.
    ("volumes", service::run),
];

/// Reads the options, and answers those for help and the version, which are `\u{1}` and `\u{2}`.
pub fn options(known: &Known, name: &str, help: &str) -> Result<Option<Found>, (u8, String)> {
    let found = known.parse(args::all()).map_err(|err| {
        let more = format!("Try '{name} --help' for more information.");
        (1, format!("{err}\n{more}"))
    })?;
    if found.has('\u{1}') {
        print!("{help}");
        return Ok(None);
    }
    if found.has('\u{2}') {
        println!("{name} (ristux) {}", env!("CARGO_PKG_VERSION"));
        return Ok(None);
    }
    Ok(Some(found))
}

pub fn shown(text: &[u8]) -> String {
    String::from_utf8_lossy(text).into_owned()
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
    match run(name) {
        Ok(status) => ExitCode::from(status),
        Err((status, message)) => {
            if !message.is_empty() {
                eprintln!("{name}: {message}");
            }
            ExitCode::from(status)
        }
    }
}
