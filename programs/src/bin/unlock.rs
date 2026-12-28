//! `unlock`: the first program of a computer whose disk is encrypted or damaged. It runs from the
//! few files that the boot loader brings, asks for the passphrase, repairs what is wrong, puts the
//! system in their place, and becomes its first program. `docs/kernel.md` describes the start.
//!
//! The kernel gets `root=` with the partition and `init=` with the program to go on with. If the
//! disk is encrypted, it also gets `rdinit=/bin/unlock`, and `boot=` with the partition that has the
//! files of the boot loader. Otherwise, it starts this only when it has found damage.

use std::{
    ffi::CString,
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::OpenOptionsExt, process::CommandExt},
    },
    process::Command,
    thread,
    time::{Duration, Instant},
};

use ristux_luks::{self as luks, Error, Header, Volume, terminal};
use ristux_programs::{describe, disks, ext2};

/// Disks at USB take some time until they are there.
const PATIENCE: Duration = Duration::from_secs(30);
/// How the system calls the opened disk.
const NAME: &str = "root";

struct Options {
    is_encrypted: bool,
    root: String,
    boot: Option<String>,
    init: String,
}

fn options() -> Result<Options, String> {
    let line = fs::read_to_string("/proc/cmdline").map_err(|err| describe(&err))?;
    let value = |name: &str| {
        let mut words = line.split_whitespace();
        words.find_map(|word| Some(word.strip_prefix(name)?.strip_prefix('=')?.to_owned()))
    };
    Ok(Options {
        is_encrypted: value("rdinit").is_some(),
        root: value("root").ok_or("the boot loader has not said which disk to use")?,
        boot: value("boot"),
        init: value("init").unwrap_or_else(|| "/bin/init".to_owned()),
    })
}

/// The path of a device that is named by its place, or by the identifier in the partition table.
fn find(wanted: &str) -> Option<String> {
    let Some(id) = wanted.strip_prefix("PARTUUID=") else {
        return fs::exists(wanted)
            .unwrap_or(false)
            .then(|| wanted.to_owned());
    };
    let devices = disks::all().ok()?;
    let mut disk = None;
    for device in &devices {
        if device.parent.is_none() {
            disk = File::open(device.path())
                .ok()
                .and_then(|file| disks::table(&file));
            continue;
        }
        let mut entries = disk.iter().flat_map(|table| &table.entries);
        let is_it = |entry: &disks::Entry| {
            Some(entry.number) == device.partition() && entry.uuid.eq_ignore_ascii_case(id)
        };
        if entries.any(is_it) {
            return Some(device.path());
        }
    }
    None
}

fn wait_for(wanted: &str) -> Result<String, String> {
    let start = Instant::now();
    loop {
        if let Some(path) = find(wanted) {
            return Ok(path);
        }
        if start.elapsed() > PATIENCE {
            return Err(format!("the disk was not found ({wanted})"));
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn say(console: &mut File, text: &str) {
    let _ = console.write_all(text.as_bytes());
}

/// Asks until the passphrase is right.
fn ask(console: &mut File, device: &File, header: &Header) -> Result<Volume, String> {
    loop {
        let passphrase = terminal::ask_at(console, "Passphrase: ").map_err(|err| describe(&err))?;
        if passphrase.is_empty() {
            continue;
        }
        say(console, "One moment...");
        let result = header.unlock(device, &passphrase);
        say(console, "\r\x1b[K");
        match result {
            Ok((_, volume)) => return Ok(volume),
            Err(Error::WrongPassphrase) => say(console, "This is not right. Try again.\n\n"),
            Err(err) => return Err(err.to_string()),
        }
    }
}

fn mount(device: &str, place: &str, options: &str) -> io::Result<()> {
    let [device, place, options] = [device, place, options].map(CString::new);
    let (device, place, options) = (device?, place?, options?);
    // SAFETY: all texts end with a zero.
    let result = unsafe {
        libc::mount(
            device.as_ptr(),
            place.as_ptr(),
            c"ext2".as_ptr(),
            0,
            options.as_ptr().cast(),
        )
    };
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Repairs the volume with the system. What was wrong is on the screen, and later in `dmesg`.
fn repair(console: &mut File, path: &str) -> Result<(), String> {
    let mut messages = File::options().write(true).open("/dev/kmsg").ok();
    let mut tell = |line: &str| {
        if let Some(messages) = &mut messages {
            let _ = messages.write_all(format!("unlock: {line}\n").as_bytes());
        }
        say(console, &format!("{line}\n"));
    };
    tell("The disk is damaged. The repair can take some minutes.");
    let device = File::options().read(true).write(true).open(path);
    let device = device.map_err(|err| describe(&err))?;
    let disk = ext2::Disk::new(device).map_err(|err| describe(&err))?;
    let report = ext2::check::check(&disk, true).map_err(|err| err.to_string())?;
    report.problems.iter().for_each(|line| tell(line));
    tell(match report.left {
        0 => "Everything is repaired. Files that had lost their names are in /lost+found.",
        _ => "Some damage is left. Save your files, and install the system again.",
    });
    Ok(())
}

/// Puts the system in the place of the files that the boot loader has brought.
fn mount_system(console: &mut File, path: &str) -> io::Result<()> {
    match mount(path, "/", "") {
        Err(err) if err.raw_os_error() == Some(libc::EUCLEAN) => {
            if let Err(problem) = repair(console, path) {
                say(console, &format!("The repair has failed: {problem}.\n"));
            }
            // With what is left of it, somebody can still save their files.
            mount(path, "/", "errors=continue")
        }
        result => result,
    }
}

/// Asks for the passphrase, and returns the path of the opened disk.
fn open_encrypted(console: &mut File, path: &str) -> Result<String, String> {
    let device = File::open(path).map_err(|err| format!("{path}: {}", describe(&err)))?;
    let header = Header::read(&device).map_err(|err| format!("{path}: {err}"))?;
    say(
        console,
        "\x1b[H\x1b[2J\x1b[1mRistux\x1b[0m\n\nThe disk of this computer is encrypted.\n\n",
    );
    let volume = ask(console, &device, &header)?;
    luks::open(&device, &volume, NAME).map_err(|err| match err.raw_os_error() {
        Some(libc::EOPNOTSUPP) => "this processor has no instructions for AES".to_owned(),
        _ => describe(&err),
    })
}

/// Only returns if something goes wrong.
fn start(console: &mut File) -> Result<(), String> {
    let options = options()?;
    let mut path = wait_for(&options.root)?;
    if options.is_encrypted {
        path = open_encrypted(console, &path)?;
    }
    mount_system(console, &path)
        .map_err(|err| format!("cannot use the system: {}", describe(&err)))?;
    std::env::set_current_dir("/").map_err(|err| describe(&err))?;
    // The system also works without it, but cannot get a new version then.
    if let Some(boot) = &options.boot {
        let mounted = wait_for(boot).and_then(|path| {
            mount(&path, "/boot", "").map_err(|err| format!("{path}: {}", describe(&err)))
        });
        if let Err(problem) = mounted {
            say(console, &format!("unlock: /boot is missing: {problem}\n"));
        }
    }
    let err = Command::new(&options.init).env_clear().exec();
    Err(format!("cannot start {}: {}", options.init, describe(&err)))
}

fn main() {
    // Without it nobody could answer, and nobody would see why.
    let mut options = File::options();
    // It must not belong to this program, because then nobody could log in there later.
    options.read(true).write(true).custom_flags(libc::O_NOCTTY);
    let mut console = loop {
        match options.open("/dev/tty1") {
            Ok(console) => break console,
            Err(_) => thread::sleep(Duration::from_secs(1)),
        }
    };
    for number in 0..3 {
        // SAFETY: these are the numbers of the standard files, which nothing here owns.
        unsafe { libc::dup2(console.as_raw_fd(), number) };
    }
    let problem = start(&mut console).err().unwrap_or_default();
    say(
        &mut console,
        &format!("\nRistux cannot start: {problem}.\nPress Enter to restart.\n"),
    );
    let _ = console.read(&mut [0; 64]);
    // SAFETY: this ends everything, and nothing here has to be saved.
    unsafe {
        libc::sync();
        libc::reboot(libc::RB_AUTOBOOT);
    }
}
