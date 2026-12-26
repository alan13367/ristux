//! Several small commands in one program, which tells by its name what to be.

mod boot_menu;
mod disks;
mod getopt;
mod hardware;
mod inspect;
mod limits;
mod misc;
mod mounts;
mod net;
mod open_files;
mod packed;
mod paths;
mod people;
mod processes;
mod record;
mod rights;
mod sound;
mod system;
mod texts;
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
    ("blockdev", paths::blockdev),
    ("bzcmp", packed::diff),
    ("bzdiff", packed::diff),
    ("bzegrep", packed::grep),
    ("bzfgrep", packed::grep),
    ("bzgrep", packed::grep),
    ("bzless", packed::less),
    ("bzmore", packed::less),
    ("cal", misc::cal),
    ("chrt", limits::chrt),
    ("chvt", system::chvt),
    ("dmesg", inspect::dmesg),
    ("efibootmgr", boot_menu::efibootmgr),
    ("envsubst", texts::envsubst),
    ("fallocate", paths::fallocate),
    ("file-rename", paths::rename),
    ("findmnt", mounts::findmnt),
    ("flock", system::flock),
    ("fuser", open_files::fuser),
    ("getent", system::getent),
    ("getopt", getopt::run),
    ("hostnamectl", misc::hostnamectl),
    ("ionice", limits::ionice),
    ("killall", processes::killall),
    ("locale", texts::locale),
    ("lsblk", disks::lsblk),
    ("lscpu", system::lscpu),
    ("lsof", open_files::lsof),
    ("lspci", hardware::lspci),
    ("lsusb", usb::lsusb),
    ("mountpoint", system::mountpoint),
    ("namei", paths::namei),
    ("nc", net::nc),
    ("pmap", inspect::pmap),
    ("prlimit", limits::prlimit),
    ("pstree", processes::pstree),
    ("pwdx", inspect::pwdx),
    ("rename", paths::rename),
    ("rename.ul", paths::rename),
    ("renice", limits::renice),
    ("run-parts", paths::run_parts),
    ("runuser", rights::runuser),
    ("script", record::script),
    ("scriptreplay", record::replay),
    ("setpriv", rights::setpriv),
    ("setsid", system::setsid),
    ("speaker-test", sound::speaker_test),
    ("ss", net::ss),
    ("stdbuf", rights::stdbuf),
    ("strings", system::strings),
    ("sysctl", inspect::sysctl),
    ("taskset", limits::taskset),
    ("top", top::run),
    ("tree", tree::run),
    ("users", people::users),
    ("uuidgen", misc::uuidgen),
    ("vmstat", inspect::vmstat),
    ("w", people::w),
    ("watch", processes::watch),
    ("whereis", paths::whereis),
    ("who", people::who),
    ("xzcmp", packed::diff),
    ("xzdiff", packed::diff),
    ("xzegrep", packed::grep),
    ("xzfgrep", packed::grep),
    ("xzgrep", packed::grep),
    ("xzless", packed::less),
    ("xzmore", packed::less),
    ("zcmp", packed::diff),
    ("zdiff", packed::diff),
    ("zegrep", packed::grep),
    ("zfgrep", packed::grep),
    ("zgrep", packed::grep),
    ("zless", packed::less),
    ("zmore", packed::less),
    ("zstdgrep", packed::grep),
    ("zstdless", packed::less),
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

/// A number of bytes such as `10`, `10K`, `10KiB`, or `10KB`, of which only the last one counts in
/// thousands. `0x10` works as well.
pub fn size(text: &str) -> Option<u64> {
    let text = text.trim();
    if let Some(digits) = text.strip_prefix("0x") {
        return u64::from_str_radix(digits, 16).ok();
    }
    let end = text
        .find(|it: char| !it.is_ascii_digit() && it != '.')
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(end);
    let power = match unit.chars().next() {
        None => 0,
        Some(letter) => 1 + "KMGTPE".find(letter.to_ascii_uppercase())?,
    };
    let base: u64 = match unit.get(1..) {
        None | Some("" | "iB") => 1024,
        Some("B") => 1000,
        _ => return None,
    };
    let factor = base.checked_pow(power as u32)?;
    match number.parse::<u64>() {
        Ok(number) => number.checked_mul(factor),
        // Such as `1.5G`.
        Err(_) if power > 0 => Some((number.parse::<f64>().ok()? * factor as f64) as u64),
        Err(_) => None,
    }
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
