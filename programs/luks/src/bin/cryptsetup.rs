//! `cryptsetup`: encrypted disks, with the commands and messages of the one on Linux, for LUKS2.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Read, Write},
    os::unix::fs::FileTypeExt,
    process::ExitCode,
    time::Duration,
};

use ristux_luks::{Derivation, Error, Header, Secret, close, mappings, open, terminal};

const HELP: &str = "Usage: cryptsetup [OPTION...] <action> <action-specific>

  -q, --batch-mode          Do not ask for confirmation
  -y, --verify-passphrase   Ask for a new passphrase twice also without a terminal
  -d, --key-file=STRING     Read the passphrase from a file; - is the input
  -i, --iter-time=msecs     How long it should take to check a passphrase
  -S, --key-slot=INT        Only this passphrase
  -T, --tries=INT           How often the passphrase can be entered (3)
      --label=STRING        A name for the encrypted disk
      --test-passphrase     Only check whether the passphrase fits

<action> is one of:
\topen <device> [--type <type>] [<name>] - open device as <name>
\tclose <name> - close device
\tstatus <name> - show device status
\terase <device> - make all passphrases useless, and with them the data
\tluksFormat <device> [<new key file>] - formats a LUKS device
\tluksAddKey <device> [<new key file>] - add key to LUKS device
\tluksRemoveKey <device> [<key file>] - removes supplied key from LUKS device
\tluksChangeKey <device> [<key file>] - changes supplied key of LUKS device
\tluksKillSlot <device> <key slot> - wipes key with number <key slot> from LUKS device
\tluksUUID <device> - print UUID of LUKS device
\tisLuks <device> - tests <device> for LUKS partition header
\tluksDump <device> - dump LUKS partition information

luksOpen and luksClose are other names of open and close. Ristux encrypts with aes-xts-plain64
and a key of 512 bits.
";

/// What the exit codes mean, as on Linux.
const WRONG_USE: u8 = 1;
const NO_KEY: u8 = 2;
const NO_MEMORY: u8 = 3;
const WRONG_DEVICE: u8 = 4;
const BUSY: u8 = 5;

struct Failure(u8, String);

type Result<T = ()> = std::result::Result<T, Failure>;

fn wrong_use(text: impl Into<String>) -> Failure {
    Failure(WRONG_USE, text.into())
}

fn io_failure(what: &str) -> impl Fn(io::Error) -> Failure {
    move |err| {
        let code = match err.raw_os_error() {
            Some(libc::EBUSY | libc::EEXIST) => BUSY,
            Some(libc::ENOMEM) => NO_MEMORY,
            _ => WRONG_DEVICE,
        };
        Failure(code, format!("{what}: {}", terminal::describe(&err)))
    }
}

#[derive(Default)]
struct Options {
    is_quiet: bool,
    verifies: bool,
    key_file: Option<String>,
    effort: Option<Duration>,
    slot: Option<usize>,
    tries: Option<u32>,
    label: String,
    only_tests: bool,
    words: Vec<String>,
}

fn options(arguments: impl Iterator<Item = String>) -> Result<Options> {
    let mut found = Options::default();
    let mut arguments = arguments.peekable();
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            found.words.extend(arguments);
            break;
        }
        if !argument.starts_with('-') || argument == "-" {
            found.words.push(argument);
            continue;
        }
        let (name, inline) = match argument.strip_prefix("--") {
            Some(long) => match long.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
                None => (long.to_owned(), None),
            },
            None => {
                let letter = argument[1..].chars().next().unwrap_or_default();
                let rest = &argument[1 + letter.len_utf8()..];
                let is_switch = matches!(letter, 'q' | 'y' | 'v');
                if is_switch && !rest.is_empty() {
                    return Err(wrong_use(format!("{argument}: write options one by one")));
                }
                let rest = (!rest.is_empty()).then(|| rest.to_owned());
                (letter.to_string(), rest)
            }
        };
        let is_switch = matches!(
            name.as_str(),
            "q" | "batch-mode" | "y" | "verify-passphrase" | "v" | "verbose" | "test-passphrase"
        );
        if is_switch && inline.is_some() {
            return Err(wrong_use(format!("--{name} takes no value")));
        }
        let mut value = || {
            let value = inline.clone().or_else(|| arguments.next());
            value.ok_or_else(|| wrong_use(format!("{argument}: missing argument")))
        };
        let number = |text: String| {
            let number = text.parse::<u32>();
            number.map_err(|_| wrong_use(format!("{argument}: invalid numeric value")))
        };
        match name.as_str() {
            "q" | "batch-mode" => found.is_quiet = true,
            "y" | "verify-passphrase" => found.verifies = true,
            "v" | "verbose" => {}
            "test-passphrase" => found.only_tests = true,
            "d" | "key-file" => found.key_file = Some(value()?),
            "i" | "iter-time" => {
                found.effort = Some(Duration::from_millis(number(value()?)?.into()));
            }
            "S" | "key-slot" => found.slot = Some(number(value()?)? as usize),
            "T" | "tries" => found.tries = Some(number(value()?)?.max(1)),
            "label" => found.label = value()?,
            "type" | "M" => match value()?.as_str() {
                "luks" | "luks2" => {}
                other => return Err(wrong_use(format!("the type {other} is not supported"))),
            },
            // Only what is done anyway.
            "c" | "cipher" => match value()?.as_str() {
                "aes-xts-plain64" => {}
                other => return Err(wrong_use(format!("the cipher {other} is not supported"))),
            },
            "s" | "key-size" => match value()?.as_str() {
                "512" => {}
                other => {
                    return Err(wrong_use(format!(
                        "a key with {other} bits is not supported"
                    )));
                }
            },
            "pbkdf" => match value()?.as_str() {
                "argon2id" => {}
                other => return Err(wrong_use(format!("the function {other} is not supported"))),
            },
            _ => return Err(wrong_use(format!("{argument}: unknown option"))),
        }
    }
    Ok(found)
}

/// The largest file with a key that is read, as on Linux.
const LONGEST_KEY: u64 = 8 << 20;

fn from_file(name: &str) -> Result<Secret> {
    let mut data = Vec::new();
    let result = match name {
        "-" => io::stdin().take(LONGEST_KEY).read_to_end(&mut data),
        _ => File::open(name).and_then(|file| file.take(LONGEST_KEY).read_to_end(&mut data)),
    };
    let result = result.map(|_| Secret::from(data));
    result.map_err(|err| Failure(WRONG_USE, format!("{name}: {}", terminal::describe(&err))))
}

fn ask(question: &str) -> Result<Secret> {
    terminal::ask(question).map_err(|_| wrong_use("Nothing to read on input."))
}

/// Asks for a new passphrase, twice if somebody types it.
fn ask_new(options: &Options, question: &str) -> Result<Secret> {
    let new = ask(question)?;
    if new.is_empty() {
        return Err(Failure(NO_KEY, String::from("The passphrase is empty.")));
    }
    if (options.verifies || io::stdin().is_terminal()) && *ask("Verify passphrase: ")? != *new {
        return Err(Failure(NO_KEY, String::from("Passphrases do not match.")));
    }
    Ok(new)
}

/// Asks whether something may be destroyed. Without a terminal nobody can answer.
fn confirm(options: &Options, warning: &str) -> Result {
    if options.is_quiet || !io::stdin().is_terminal() {
        return Ok(());
    }
    print!("\nWARNING!\n========\n{warning}\n\nAre you sure? (Type 'yes' in capital letters): ");
    let _ = io::stdout().flush();
    let mut answer = String::new();
    let _ = io::stdin().read_line(&mut answer);
    match answer.trim_end_matches('\n') {
        "YES" => Ok(()),
        _ => Err(wrong_use("Operation aborted.\n")),
    }
}

struct Device {
    path: String,
    file: File,
}

impl Device {
    fn open(path: &str, writes: bool) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(writes).open(path);
        let file = file.map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => Failure(
                WRONG_DEVICE,
                format!("Device {path} does not exist or access denied."),
            ),
            _ => io_failure(&format!("Cannot open device {path}"))(err),
        })?;
        Ok(Self {
            path: path.to_owned(),
            file,
        })
    }

    fn bytes(&self) -> Result<u64> {
        use std::io::{Seek, SeekFrom};
        let end = (&self.file).seek(SeekFrom::End(0));
        end.map_err(io_failure(&self.path))
    }

    fn header(&self) -> Result<Header> {
        Header::read(&self.file).map_err(|err| self.failure(err))
    }

    fn failure(&self, err: Error) -> Failure {
        let path = &self.path;
        match err {
            Error::NotLuks => Failure(
                WRONG_USE,
                format!("Device {path} is not a valid LUKS device."),
            ),
            Error::WrongPassphrase => Failure(
                NO_KEY,
                String::from("No key available with this passphrase."),
            ),
            Error::NoSuchSlot => wrong_use("This key slot is not in use."),
            Error::Io(err) => io_failure(path)(err),
            err => Failure(WRONG_USE, format!("{path}: {err}")),
        }
    }

    /// Asks for a passphrase until it fits. Returns it, too.
    fn unlock(
        &self,
        header: &Header,
        options: &Options,
        question: &str,
    ) -> Result<(usize, ristux_luks::Volume, Secret)> {
        let is_typed = options.key_file.is_none() && io::stdin().is_terminal();
        let tries = if is_typed {
            options.tries.unwrap_or(3)
        } else {
            1
        };
        for left in (0..tries).rev() {
            let passphrase = match &options.key_file {
                Some(name) => from_file(name)?,
                None => ask(question)?,
            };
            let result = match options.slot {
                Some(slot) => header.unlock_slot(&self.file, slot, &passphrase),
                None => header.unlock(&self.file, &passphrase),
            };
            match result {
                Ok((slot, volume)) => return Ok((slot, volume, passphrase)),
                Err(Error::WrongPassphrase) if left > 0 => {
                    eprintln!("No key available with this passphrase.");
                }
                Err(err) => return Err(self.failure(err)),
            }
        }
        Err(self.failure(Error::WrongPassphrase))
    }
}

/// Where the names of a device lead, such as `sda3` for `/dev/disk/by-uuid/...`.
fn device_name(path: &str) -> String {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.into());
    let text = real.to_string_lossy();
    text.strip_prefix("/dev/").unwrap_or(&text).to_owned()
}

/// Whether a device is mounted, open, or used by something else.
fn is_used(path: &str) -> bool {
    let name = device_name(path);
    let is_it = |other: &str| {
        // The whole disk counts for its partitions, too.
        let rest = other.strip_prefix(name.as_str());
        rest.is_some_and(|rest| {
            let rest = rest.strip_prefix('p').unwrap_or(rest);
            rest.bytes().all(|byte| byte.is_ascii_digit())
        })
    };
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    let mut sources = mounts.lines().filter_map(|line| line.split(' ').next());
    sources.any(|source| is_it(&device_name(source)))
        || mappings().is_ok_and(|all| all.iter().any(|mapping| is_it(&mapping.below)))
}

fn derivation(options: &Options) -> Result<Derivation> {
    let made = match options.effort {
        Some(effort) => Derivation::measured(effort),
        None => Derivation::measured(ristux_luks::EFFORT),
    };
    made.map_err(|err| Failure(NO_MEMORY, err.to_string()))
}

fn format(options: &Options, path: &str, key_file: Option<&String>) -> Result {
    let device = Device::open(path, true)?;
    if is_used(path) {
        return Err(Failure(
            BUSY,
            format!("Device {path} is in use. Cannot proceed with format operation."),
        ));
    }
    let kind = device.file.metadata().map_err(io_failure(path))?;
    if !kind.file_type().is_block_device() && !kind.is_file() {
        return Err(Failure(
            WRONG_DEVICE,
            format!("Device {path} is not a disk."),
        ));
    }
    let bytes = device.bytes()?;
    confirm(
        options,
        &format!("This will overwrite data on {path} irrevocably."),
    )?;
    let passphrase = match key_file.or(options.key_file.as_ref()) {
        Some(name) => from_file(name)?,
        None => ask_new(options, &format!("Enter passphrase for {path}: "))?,
    };
    let derivation = derivation(options)?;
    let made = Header::create(&device.file, bytes, &options.label, &passphrase, derivation);
    made.map_err(|err| device.failure(err))?;
    Ok(())
}

fn open_named(options: &Options, path: &str, name: Option<&String>) -> Result {
    let device = Device::open(path, false)?;
    let header = device.header()?;
    if !options.only_tests {
        let name =
            name.ok_or_else(|| wrong_use("Command requires device and mapped name as arguments."))?;
        if mappings().is_ok_and(|all| all.iter().any(|mapping| mapping.name == *name)) {
            return Err(Failure(BUSY, format!("Device {name} already exists.")));
        }
        if is_used(path) {
            let text =
                format!("Cannot use device {path} which is in use (already mapped or mounted).");
            return Err(Failure(BUSY, text));
        }
    }
    let question = format!("Enter passphrase for {path}: ");
    let (_, volume, _) = device.unlock(&header, options, &question)?;
    if let Some(name) = name.filter(|_| !options.only_tests) {
        open(&device.file, &volume, name).map_err(open_failure)?;
    }
    Ok(())
}

fn open_failure(err: io::Error) -> Failure {
    match err.raw_os_error() {
        Some(libc::EOPNOTSUPP) => Failure(
            WRONG_DEVICE,
            String::from("This processor has no instructions for AES."),
        ),
        _ => io_failure("Cannot open the encrypted device")(err),
    }
}

fn close_named(name: &str) -> Result {
    let name = name.strip_prefix("/dev/mapper/").unwrap_or(name);
    close(name).map_err(|err| match err.raw_os_error() {
        Some(libc::ENOENT | libc::ENODEV | libc::ENXIO) => {
            Failure(WRONG_DEVICE, format!("Device {name} is not active."))
        }
        Some(libc::EBUSY) => Failure(BUSY, format!("Device {name} is still in use.")),
        _ => io_failure(name)(err),
    })
}

fn status(name: &str) -> Result {
    let name = name.strip_prefix("/dev/mapper/").unwrap_or(name);
    let all = mappings().map_err(io_failure("/proc/mapped"))?;
    let Some(mapping) = all.iter().find(|mapping| mapping.name == name) else {
        println!("/dev/mapper/{name} is inactive.");
        return Err(Failure(WRONG_DEVICE, String::new()));
    };
    let is_used = match is_used(&format!("/dev/{}", mapping.device)) {
        true => " and is in use",
        false => "",
    };
    println!(
        "/dev/mapper/{name} is active{is_used}.\n  \
           type:    LUKS2\n  \
           cipher:  aes-xts-plain64\n  \
           keysize: 512 bits\n  \
           device:  /dev/{}\n  \
           sector size:  {}\n  \
           offset:  {} sectors\n  \
           size:    {} sectors\n  \
           mode:    read/write",
        mapping.below, mapping.unit, mapping.start, mapping.sectors
    );
    Ok(())
}

fn add_key(options: &Options, path: &str, key_file: Option<&String>) -> Result {
    let device = Device::open(path, true)?;
    let mut header = device.header()?;
    let old = Options {
        slot: None,
        key_file: options.key_file.clone(),
        ..Options::default()
    };
    let (_, volume, _) = device.unlock(&header, &old, "Enter any existing passphrase: ")?;
    let new = match key_file {
        Some(name) => from_file(name)?,
        None => ask_new(options, "Enter new passphrase for key slot: ")?,
    };
    let added = header.add(&device.file, &volume.key, &new, derivation(options)?);
    added.map_err(|err| device.failure(err))?;
    Ok(())
}

fn change_key(options: &Options, path: &str, key_file: Option<&String>) -> Result {
    let device = Device::open(path, true)?;
    let mut header = device.header()?;
    let question = "Enter passphrase to be changed: ";
    let (slot, volume, _) = device.unlock(&header, options, question)?;
    let new = match key_file {
        Some(name) => from_file(name)?,
        None => ask_new(options, "Enter new passphrase: ")?,
    };
    let derivation = derivation(options)?;
    // The new one first, so that there is always one that works.
    let changed = header
        .add(&device.file, &volume.key, &new, derivation)
        .and_then(|_| header.remove(&device.file, slot, false));
    changed.map_err(|err| device.failure(err))
}

fn remove_key(options: &Options, path: &str, key_file: Option<&String>) -> Result {
    let device = Device::open(path, true)?;
    let mut header = device.header()?;
    let options = Options {
        key_file: key_file.or(options.key_file.as_ref()).cloned(),
        is_quiet: options.is_quiet,
        ..Options::default()
    };
    let (slot, ..) = device.unlock(&header, &options, "Enter passphrase to be deleted: ")?;
    kill(&device, &mut header, &options, slot)
}

fn kill(device: &Device, header: &mut Header, options: &Options, slot: usize) -> Result {
    let slots = header.slots().map_err(|err| device.failure(err))?;
    if !slots.iter().any(|other| other.number == slot) {
        return Err(wrong_use(format!("Keyslot {slot} is not active.")));
    }
    if slots.len() == 1 {
        let warning =
            "This is the last keyslot. Device will become unusable after purging this key.";
        confirm(options, warning)?;
    }
    let removed = header.remove(&device.file, slot, true);
    removed.map_err(|err| device.failure(err))
}

fn kill_slot(options: &Options, path: &str, slot: &str) -> Result {
    let slot = slot
        .parse()
        .map_err(|_| wrong_use(format!("{slot}: invalid numeric value")))?;
    let device = Device::open(path, true)?;
    let mut header = device.header()?;
    if !options.is_quiet {
        let question = "Enter any remaining passphrase: ";
        let (found, ..) = device.unlock(&header, options, question)?;
        let count = header.slots().map_err(|err| device.failure(err))?.len();
        if found == slot && count > 1 {
            let text = String::from("No key available with this passphrase.");
            return Err(Failure(NO_KEY, text));
        }
    }
    kill(&device, &mut header, options, slot)
}

fn erase(options: &Options, path: &str) -> Result {
    let device = Device::open(path, true)?;
    let mut header = device.header()?;
    let warning = format!(
        "This operation will erase all keyslots on device {path}.\n\
         Device will become unusable after this operation."
    );
    confirm(options, &warning)?;
    let slots = header.slots().map_err(|err| device.failure(err))?;
    for slot in slots {
        let removed = header.remove(&device.file, slot.number, true);
        removed.map_err(|err| device.failure(err))?;
    }
    Ok(())
}

fn dump(path: &str) -> Result {
    let header = Device::open(path, false)?.header()?;
    print!("{}", header.description());
    Ok(())
}

fn run() -> Result {
    let options = options(std::env::args().skip(1))?;
    let mut words = options.words.iter();
    let Some(action) = words.next() else {
        return Err(wrong_use("Argument <action> missing."));
    };
    let words: Vec<&String> = words.collect();
    let device = || {
        let missing = || wrong_use("Command requires device as argument.");
        words.first().map(|word| word.as_str()).ok_or_else(missing)
    };
    let name = || {
        let missing = || wrong_use("Command requires mapped name as argument.");
        words.first().map(|word| word.as_str()).ok_or_else(missing)
    };
    let second = words.get(1).copied();
    match action.as_str() {
        "luksFormat" => format(&options, device()?, second),
        "open" | "luksOpen" => open_named(&options, device()?, second),
        "close" | "luksClose" | "remove" => close_named(name()?),
        "status" => status(name()?),
        "luksDump" => dump(device()?),
        "luksUUID" => {
            println!("{}", Device::open(device()?, false)?.header()?.uuid);
            Ok(())
        }
        "isLuks" => match Header::is_there(&Device::open(device()?, false)?.file) {
            true => Ok(()),
            false => Err(wrong_use("")),
        },
        "luksAddKey" => add_key(&options, device()?, second),
        "luksChangeKey" => change_key(&options, device()?, second),
        "luksRemoveKey" => remove_key(&options, device()?, second),
        "luksKillSlot" => {
            let slot = second
                .ok_or_else(|| wrong_use("Command requires device and key slot as arguments."))?;
            kill_slot(&options, device()?, slot)
        }
        "erase" | "luksErase" => erase(&options, device()?),
        _ => Err(wrong_use("Unknown action.")),
    }
}

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("--help" | "-?") => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Some("--version" | "-V") => {
            println!("cryptsetup (Ristux) {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure(code, text)) => {
            if !text.is_empty() {
                eprintln!("{}", text.trim_end());
            }
            ExitCode::from(code)
        }
    }
}
