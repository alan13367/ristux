//! Runs a command that can only use what it was given.

mod layers;
mod record;
mod shared;

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, BufRead, BufReader},
    os::{
        fd::{AsFd, AsRawFd, IntoRawFd},
        unix::{
            fs::{DirBuilderExt, PermissionsExt},
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Component, Path, PathBuf},
    process::{Child, Command, ExitCode, ExitStatus, Stdio},
    sync::atomic::{AtomicI32, Ordering},
    thread,
    time::{Duration, Instant},
};

use layers::Layer;
use record::Recorder;
use ristux_programs::{
    args::{self, Known},
    describe, link,
    models::{self, PASS_SOCKET},
    path, people,
    sandbox::{self, Limit, READ, RUN, Sandbox, WRITE},
};
use serde_json::json;

const KNOWN: Known = Known {
    short: "r:w:x:l:n:m:d:p:t:e:o:uh",
    long: &[
        ("read=", 'r'),
        ("write=", 'w'),
        ("hide=", 'x'),
        ("layer=", 'l'),
        ("net=", 'n'),
        ("memory=", 'm'),
        ("disk=", 'd'),
        ("processes=", 'p'),
        ("cpus=", 'C'),
        ("time=", 't'),
        ("env=", 'e'),
        ("record=", 'o'),
        ("model=", 'M'),
        ("requests", 'Q'),
        ("windows", 'D'),
        ("gpu", 'G'),
        ("screen", 'S'),
        ("portal=", 'P'),
        ("tokens=", 'T'),
        ("with=", 'W'),
        ("root=", 'R'),
        ("home=", 'H'),
        ("usage", 'u'),
        ("help", 'h'),
    ],
    stops_early: true,
};

/// For everything but `run`.
const KNOWN_FOR_LAYERS: Known = Known {
    short: "dfh",
    long: &[("diff", 'd'), ("force", 'f'), ("help", 'h')],
    stops_early: false,
};

const HELP: &str = "\
Usage: sandbox run [OPTION]... [--] COMMAND [ARGUMENT]...
       sandbox layers
       sandbox changes [--diff] LAYER
       sandbox apply [--force] LAYER
       sandbox drop [--force] LAYER
Run a command that can only use what it was given. Everything that it starts ends
with it, or at the latest with this program.

  -r, --read=PATH      a file or directory that it can read, and start programs from
  -w, --write=PATH     one that it can also change
  -x, --hide=PATH      something in these that does not exist for it
  -l, --layer=NAME     keep what it changes in directories in a layer of this name, and
                       leave the directories as they are. Later commands with the same
                       layer see the changes, and need no --write.
  -n, --net=none|all   without a network, its programs only reach each other. This is
                       the usual setting.
  -m, --memory=SIZE    most memory, as in 512M or 4G
  -d, --disk=SIZE      how much it may add to the disk, also as in 75% of what is free there
                       now, for the working directory
  -p, --processes=N    most processes and threads
      --cpus=N         run on N of the processors only, so that others stay free
  -t, --time=TIME      end it after this time, as in 90, 10m, or 2h
  -e, --env=NAME       pass on a variable that looks like a secret
  -o, --record=FILE    write down there which programs it starts, how they end, and which
                       other computers they talk to, and what is different in a layer.
                       Each line is a JSON object.
      --model=MODEL    let it use this model of the service, or 'default', also without
                       a network. It finds the model where OPENAI_BASE_URL and
                       ANTHROPIC_BASE_URL say, and never sees a key.
      --tokens=N       the most tokens that it can use for that
      --requests       let it ask for something as root with 'request'. The person at the
                       computer decides, and what they allow runs outside of the sandbox.
      --windows        let it open windows on the desktop that this is started from, and
                       play sound, but not record it
      --gpu            let it use the GPU, if there is one that Ristux knows
      --screen         let it ask to see and use the desktop with 'screen'. The person at the
                       computer decides, and what it does there is outside of the sandbox.
      --portal=SOCKET  let the program that listens there give it more files later. 'linux'
                       uses this for files that somebody chooses in a window
      --with=PROCESS   put all commands that say this into the same sandbox. What they leave
                       running goes on until the process with this number ends, and so
                       does the home directory. Not with -l, -o, -t, -u, or a model.
      --root=DIRECTORY use the whole system in this directory instead of this one, with the
                       devices, the processes, and a /run of the sandbox. What else is given
                       to it has the same path there. Not with -l or --with.
      --home=DIRECTORY keep its home directory in this one
  -u, --usage          say at the end what it has used

It can always read the programs and settings of the system. It has a /tmp and a home
directory of its own, which are empty and go with it, unless these themselves or what
is above the home directory are given to it. The working directory stays the same if the
command can see it, and is /tmp if not. Variables whose names have KEY, TOKEN, SECRET,
PASSWORD, or CREDENTIAL in them are not passed on.

'changes' lists what is different in a layer: A for added, M for modified, and D for
deleted. 'apply' does the same to the real directories and removes the layer, unless
somebody else has changed the same files meanwhile. 'drop' forgets the changes.

The status is that of the command, 124 if the time was over, 125 if the sandbox could not
be made, 126 if the command could not be started, and 127 if it was not found.
";

/// What every command can read, as far as it is there.
const SYSTEM: [&str; 8] = [
    "/bin",
    "/sbin",
    "/usr",
    "/lib",
    "/lib64",
    "/etc",
    "/proc",
    "/system/current",
];
/// Not even root needs these in a sandbox.
const SECRETS: [&str; 5] = [
    "/etc/shadow",
    "/etc/ssh",
    "/var/lib/models",
    "/var/log/journal",
    "/run/services.sock",
];
/// What a system in another directory gets from this one, to know itself and find others.
const NAMES: [&str; 4] = [
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/hostname",
    "/etc/machine-id",
];
const FONTS: &str = "/usr/share/fonts";
/// Where such a system can have directories from outside. In others, it has its own files.
const PLACES: [&str; 5] = ["/home", "/root", "/srv", "/mnt", "/media"];
/// Where such a system has its programs.
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Plays sound, and records it for those who may read it.
const PLAYER: &str = "/dev/dsp";
/// The GPU, what programs look for beside it, and what describes it. Nobody gets the screen.
const GPU: [(&str, usize); 4] = [
    ("/dev/dri", READ),
    ("/dev/dri/card0", 0),
    ("/dev/dri/renderD128", READ | WRITE),
    ("/sys", READ),
];
const DEVICES: [&str; 8] = [
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
    "/dev/ptmx",
    "/dev/pts",
];
/// Links to what a program has open, which it can use in any case.
const LINKS: [&str; 4] = ["/dev/fd", "/dev/stdin", "/dev/stdout", "/dev/stderr"];
const SECRET_WORDS: [&str; 5] = ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL"];

const COMMON: &str = "/tmp";
/// Memory that programs share by a name. Outside, they could find that of others.
const SHARED: &str = "/dev/shm";

const TIME_OVER: u8 = 124;
const FAILED: u8 = 125;
const NOT_STARTED: u8 = 126;
const NOT_FOUND: u8 = 127;

/// How long the programs may take to go when they are ended.
const PATIENCE: Duration = Duration::from_secs(10);

/// Where the handler of signals writes to.
static WAKES: AtomicI32 = AtomicI32::new(-1);

type Result<T> = std::result::Result<T, String>;

#[derive(Default)]
struct Wanted {
    /// Paths with their rights, in the order in which they were given.
    paths: Vec<(PathBuf, usize)>,
    layer: Option<String>,
    /// The process whose commands share one sandbox.
    with: Option<u32>,
    has_network: bool,
    memory: Option<u64>,
    disk: Option<Space>,
    processes: Option<u64>,
    cpus: Option<u32>,
    time: Option<Duration>,
    variables: Vec<OsString>,
    record: Option<PathBuf>,
    /// Where the system of the command is, if it is another one.
    root: Option<PathBuf>,
    home: Option<PathBuf>,
    model: Option<String>,
    tokens: Option<u64>,
    has_requests: bool,
    windows: Option<Windows>,
    has_gpu: bool,
    /// The socket with which it can ask for the screen.
    screen: Option<PathBuf>,
    portal: Option<PathBuf>,
    shows_usage: bool,
    command: Vec<OsString>,
}

fn main() -> ExitCode {
    let mut args = args::all().into_iter();
    match args.next().as_deref() {
        Some(b"run") => {}
        Some(b"-h" | b"--help") => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Some(word @ (b"layers" | b"changes" | b"apply" | b"drop")) => {
            return match use_layer(&String::from_utf8_lossy(word), args) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("sandbox: {err}");
                    ExitCode::FAILURE
                }
            };
        }
        _ => {
            eprintln!("Usage: sandbox run [OPTION]... [--] COMMAND [ARGUMENT]...");
            eprintln!("       sandbox layers | changes | apply | drop");
            eprintln!("Try 'sandbox --help' for more information.");
            return ExitCode::from(FAILED);
        }
    }
    let result = parse(args).and_then(|wanted| match wanted {
        Some(wanted) => run(wanted),
        None => {
            print!("{HELP}");
            Ok(0)
        }
    });
    ExitCode::from(result.unwrap_or_else(|err| {
        eprintln!("sandbox: {err}");
        FAILED
    }))
}

fn use_layer(word: &str, args: impl IntoIterator<Item = Vec<u8>>) -> Result<()> {
    let found = KNOWN_FOR_LAYERS.parse(args)?;
    let has = |letter| found.options.iter().any(|(own, _)| *own == letter);
    if has('h') {
        print!("{HELP}");
        return Ok(());
    }
    if has('d') && word != "changes" || has('f') && !matches!(word, "apply" | "drop") {
        return Err(format!("'{word}' does not have this option"));
    }
    if word == "layers" {
        return match found.rest.is_empty() {
            true => layers::list(),
            false => Err("'layers' needs no name".into()),
        };
    }
    let name = layers::only_name(&found.rest)?;
    match word {
        "changes" => layers::show(&name, has('d')),
        "apply" => layers::apply(&name, has('f')),
        _ => layers::discard(&name, has('f')),
    }
}

/// Nothing if only the help is wanted.
fn parse(args: impl IntoIterator<Item = Vec<u8>>) -> Result<Option<Wanted>> {
    let found = KNOWN.parse(args)?;
    let mut wanted = Wanted::default();
    for (letter, value) in found.options {
        let value = value.unwrap_or_default();
        let text = String::from_utf8_lossy(&value);
        let wrong = |what: &str| format!("{what}: '{text}'");
        let size = || size(&text).ok_or_else(|| wrong("not a size"));
        match letter {
            'r' => wanted.paths.push((path(&value), READ | RUN)),
            'w' => wanted.paths.push((path(&value), READ | WRITE | RUN)),
            'x' => wanted.paths.push((path(&value), 0)),
            'l' => wanted.layer = Some(text.into_owned()),
            'n' => {
                wanted.has_network = match &*text {
                    "none" => false,
                    "all" => true,
                    _ => return Err(wrong("the network can be none or all, and not")),
                }
            }
            'm' => wanted.memory = Some(size()?),
            'd' => wanted.disk = Some(space(&text).ok_or_else(|| wrong("not a size"))?),
            'p' => {
                let number = text.parse().ok().filter(|number| *number > 0);
                wanted.processes = Some(number.ok_or_else(|| wrong("not a number"))?);
            }
            'C' => {
                let number = text.parse().ok().filter(|number| *number > 0);
                wanted.cpus = Some(number.ok_or_else(|| wrong("not a number"))?);
            }
            't' => wanted.time = Some(duration(&text).ok_or_else(|| wrong("not a time"))?),
            'e' => wanted.variables.push(path(&value).into_os_string()),
            'o' => wanted.record = Some(path(&value)),
            'Q' => wanted.has_requests = true,
            'D' => wanted.windows = Some(Windows::find()?),
            'G' => wanted.has_gpu = true,
            'S' => wanted.screen = Some(screen_socket()?),
            'P' => wanted.portal = Some(path(&value)),
            'W' => wanted.with = Some(text.parse().map_err(|_| wrong("not a process"))?),
            'M' => wanted.model = Some(text.into_owned()),
            'T' => wanted.tokens = Some(text.parse().map_err(|_| wrong("not a number"))?),
            'R' => wanted.root = Some(directory(&value)?),
            'H' => wanted.home = Some(directory(&value)?),
            'u' => wanted.shows_usage = true,
            _ => return Ok(None),
        }
    }
    let words = found.rest.iter();
    wanted.command = words.map(|word| path(word).into_os_string()).collect();
    if wanted.command.is_empty() {
        return Err("there is no command to run".into());
    }
    if wanted.tokens.is_some() && wanted.model.is_none() {
        return Err("--tokens needs --model".into());
    }
    if wanted.root.is_some() && wanted.layer.is_some() {
        return Err("--root cannot be used with a layer".into());
    }
    Ok(Some(wanted))
}

/// The real path of a directory that has to exist.
fn directory(value: &[u8]) -> Result<PathBuf> {
    let place = path(value);
    let real = fs::canonicalize(&place).map_err(failed(&place))?;
    match real.is_dir() {
        true => Ok(real),
        false => Err(format!("{}: not a directory", place.display())),
    }
}

/// Bytes, with K, M, G, or T for powers of 1024.
fn size(text: &str) -> Option<u64> {
    let digits = text.trim_end_matches(|char: char| !char.is_ascii_digit());
    let shift = match &text[digits.len()..] {
        "" | "B" => 0,
        "K" | "KiB" | "k" => 10,
        "M" | "MiB" | "m" => 20,
        "G" | "GiB" | "g" => 30,
        "T" | "TiB" | "t" => 40,
        _ => return None,
    };
    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Space {
    Bytes(u64),
    /// Of what is free, in percent.
    Share(u64),
}

fn space(text: &str) -> Option<Space> {
    match text.strip_suffix('%') {
        Some(share) => {
            let share = share.parse().ok()?;
            (1..=100).contains(&share).then_some(Space::Share(share))
        }
        None => size(text).map(Space::Bytes),
    }
}

impl Space {
    fn bytes(self) -> io::Result<u64> {
        let share = match self {
            Self::Bytes(bytes) => return Ok(bytes),
            Self::Share(share) => share,
        };
        // SAFETY: Only numbers, for which zero is fine.
        let mut found: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: The path ends with a zero, and the call fills the structure behind the pointer.
        if unsafe { libc::statvfs(c".".as_ptr(), &raw mut found) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let free = u128::from(found.f_bavail) * u128::from(found.f_frsize);
        Ok(u64::try_from(free * u128::from(share) / 100).unwrap_or(u64::MAX))
    }
}

/// Seconds, or a number with s, m, h, or d.
fn duration(text: &str) -> Option<Duration> {
    let digits = text.trim_end_matches(|char: char| char.is_ascii_alphabetic());
    let unit = match &text[digits.len()..] {
        "" | "s" => 1.0,
        "m" => 60.0,
        "h" => 3600.0,
        "d" => 86400.0,
        _ => return None,
    };
    Duration::try_from_secs_f64(digits.parse::<f64>().ok()? * unit).ok()
}

/// Directories of the system, and what the sandbox has there. The first that fits counts.
#[derive(Default)]
struct Replaced(Vec<(PathBuf, PathBuf)>);

struct Replacement {
    real: PathBuf,
    own: Own,
}

enum Own {
    /// This directory, which stays.
    Known(PathBuf),
    /// A new directory, or a copy of the file.
    New,
    /// A file with this text.
    Text(String),
}

/// The directories that are other ones in the sandbox, and go with it.
struct Temporary {
    place: PathBuf,
    own: Replaced,
}

impl Temporary {
    fn new(replaced: Vec<Replacement>) -> Result<Self> {
        let place = Self::make_place()?;
        let mut temporary = Self {
            place,
            own: Replaced::default(),
        };
        for Replacement { real, own } in replaced {
            let own = match own {
                Own::Known(own) => own,
                Own::Text(text) => {
                    let own = temporary.place.join(temporary.own.0.len().to_string());
                    fs::write(&own, text).map_err(failed(&own))?;
                    own
                }
                Own::New => {
                    let own = temporary.place.join(temporary.own.0.len().to_string());
                    if real.is_file() {
                        // A real copy, because programs do not read files in `/proc` whose size
                        // is 0, and `/etc/resolv.conf` is a link to one.
                        let text = fs::read(&real).map_err(failed(&real))?;
                        fs::write(&own, text).map_err(failed(&own))?;
                        temporary.own.0.push((real, own));
                        continue;
                    }
                    fs::create_dir(&own).map_err(failed(&own))?;
                    if [COMMON, SHARED]
                        .iter()
                        .any(|place| real == Path::new(place))
                    {
                        // As usual, everybody in the sandbox can use it.
                        let mode = fs::Permissions::from_mode(0o1777);
                        fs::set_permissions(&own, mode).map_err(failed(&own))?;
                    }
                    own
                }
            };
            temporary.own.0.push((real, own));
        }
        Ok(temporary)
    }

    fn make_place() -> Result<PathBuf> {
        let parent = Path::new(COMMON);
        let mut number = std::process::id();
        loop {
            let place = parent.join(format!("sandbox-{number}"));
            match fs::DirBuilder::new().mode(0o700).create(&place) {
                Ok(()) => return Ok(place),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    number = number.wrapping_add(1 << 22);
                }
                Err(err) => return Err(format!("{}: {}", place.display(), describe(&err))),
            }
        }
    }
}

impl Replaced {
    /// Where the sandbox has a place, if that is not where it is outside.
    fn inside(&self, real: &Path) -> Option<PathBuf> {
        let mut own = self.0.iter();
        own.find_map(|(replaced, own)| Some(own.join(real.strip_prefix(replaced).ok()?)))
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        // The command can have taken away its own rights.
        if fs::remove_dir_all(&self.place).is_err() {
            open_directories(&self.place);
            if let Err(err) = fs::remove_dir_all(&self.place) {
                eprintln!("sandbox: {}: {}", self.place.display(), describe(&err));
            }
        }
    }
}

fn open_directories(place: &Path) {
    if !fs::symlink_metadata(place).is_ok_and(|data| data.is_dir()) {
        return;
    }
    let _ = fs::set_permissions(place, fs::Permissions::from_mode(0o700));
    for entry in fs::read_dir(place).into_iter().flatten().flatten() {
        open_directories(&entry.path());
    }
}

/// Allows a path, and each symbolic link that is at its end.
fn allow(sandbox: &Sandbox, place: &Path, rights: usize) -> io::Result<()> {
    let is_link = fs::symlink_metadata(place).is_ok_and(|data| data.is_symlink());
    if is_link && rights != 0 {
        sandbox.allow(place, READ, false)?;
    }
    sandbox.allow(place, rights, true)
}

fn failed(place: &Path) -> impl Fn(io::Error) -> String + use<> {
    let place = place.display().to_string();
    move |err| format!("{place}: {}", describe(&err))
}

/// Lets the programs use what somebody has named.
fn give(
    sandbox: &Sandbox,
    root: Option<&Path>,
    replaced: &Replaced,
    place: &Path,
    rights: usize,
) -> Result<()> {
    allow(sandbox, place, rights).map_err(failed(place))?;
    // What is hidden needs not exist. Its directory does, so this cannot fail now.
    if rights == 0 {
        return Ok(());
    }
    keep_link(replaced, place).map_err(failed(place))?;
    let real = fs::canonicalize(place).map_err(failed(place))?;
    // A part of the other system is already where it belongs.
    if root.is_some_and(|root| real.starts_with(root)) {
        return Ok(());
    }
    // What is in a directory that is another one inside needs a place there.
    if let Some(own) = replaced.inside(&real) {
        make_place(&own, real.is_dir())
            .and_then(|()| sandbox.replace(&own, &real))
            .map_err(failed(place))?;
    } else if let Some(root) = root {
        let cover = within(root, &real);
        if !cover.exists() {
            let place = place.display();
            return Err(format!("{place}: the other system has no place for this"));
        }
        sandbox.replace(&cover, &real).map_err(failed(place))?;
    }
    Ok(())
}

/// The path that something has in another system.
fn within(root: &Path, place: &Path) -> PathBuf {
    root.join(place.strip_prefix("/").unwrap_or(place))
}

/// Shows what every system needs of this one in another.
fn furnish(sandbox: &Sandbox, root: &Path) -> Result<()> {
    allow(sandbox, root, READ | RUN).map_err(failed(root))?;
    allow(sandbox, Path::new("/proc"), READ).map_err(failed(Path::new("/proc")))?;
    for place in ["/proc", "/dev"].map(Path::new) {
        let cover = within(root, place);
        if place.exists() && cover.exists() {
            sandbox.replace(&cover, place).map_err(failed(place))?;
        }
    }
    // The one of the other system needs name spaces, which are not there.
    let place = Path::new("/bin/bwrap");
    let cover = within(root, Path::new("/usr/bin/bwrap"));
    if cover.is_file()
        && let Ok(own) = fs::canonicalize(place)
    {
        sandbox
            .allow(&own, READ | RUN, true)
            .and_then(|()| sandbox.replace(&cover, &own))
            .map_err(failed(place))?;
    }
    sandbox.set_root(root).map_err(failed(root))
}

/// Without a GPU, nothing of it is there.
fn show_gpu(sandbox: &Sandbox, root: Option<&Path>) -> Result<()> {
    if !Path::new("/dev/dri/renderD128").exists() {
        return Ok(());
    }
    for (place, rights) in GPU {
        match allow(sandbox, Path::new(place), rights) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                return Err(failed(Path::new(place))(err));
            }
            _ => {}
        }
    }
    // The devices are those of this system already.
    let place = Path::new("/sys");
    let cover = root.map(|root| within(root, place)).filter(|cover| cover.is_dir());
    cover.map_or(Ok(()), |cover| sandbox.replace(&cover, place).map_err(failed(place)))
}

fn prepare(wanted: &Wanted, replaced: &Replaced, layer: Option<&Layer>) -> Result<Sandbox> {
    let sandbox = Sandbox::new().map_err(|err| describe(&err))?;
    let root = wanted.root.as_deref();
    let system = if root.is_some() { &[][..] } else { &SYSTEM[..] };
    let usual = system.iter().map(|place| (*place, READ | RUN));
    let usual = usual.chain(DEVICES.iter().map(|place| (*place, READ | WRITE)));
    let usual = usual.chain(SECRETS.iter().map(|place| (*place, 0)));
    let usual = usual.map(|(place, rights)| (place, allow(&sandbox, Path::new(place), rights)));
    let links = LINKS.iter();
    let links = links.map(|place| (*place, sandbox.allow(Path::new(place), READ, false)));
    for (place, result) in usual.chain(links) {
        match result {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                return Err(format!("{place}: {}", describe(&err)));
            }
            _ => {}
        }
    }
    let all = READ | WRITE | RUN;
    if let Some(root) = root {
        furnish(&sandbox, root)?;
    }
    if wanted.has_gpu {
        show_gpu(&sandbox, root)?;
    }
    for (index, (place, own)) in replaced.0.iter().enumerate() {
        // It can be in one of the others, and otherwise it is where the system has it.
        let above = Replaced(replaced.0[index + 1..].to_vec());
        let covered = match (above.inside(place), root) {
            (Some(covered), _) => {
                make_place(&covered, true).map_err(failed(place))?;
                covered
            }
            // The devices are those of this system.
            (None, Some(root)) if place != Path::new(SHARED) => within(root, place),
            (None, _) => place.clone(),
        };
        sandbox
            .replace(&covered, own)
            .and_then(|()| sandbox.allow(own, all, true))
            .map_err(failed(place))?;
    }
    for (place, rights) in &wanted.paths {
        give(&sandbox, root, replaced, place, *rights)?;
    }
    if wanted.has_requests {
        let place = Path::new("/run/requests.sock");
        allow(&sandbox, place, READ | WRITE).map_err(failed(place))?;
    }
    if let Some(place) = &wanted.screen {
        give(&sandbox, root, replaced, place, READ | WRITE)?;
    }
    if let Some(windows) = &wanted.windows {
        if let Some(own) = replaced.inside(&windows.directory) {
            let mode = fs::Permissions::from_mode(0o700);
            fs::set_permissions(&own, mode).map_err(failed(&own))?;
        }
        give(&sandbox, root, replaced, &windows.socket, READ | WRITE)?;
        if root.is_some() {
            show_fonts(&sandbox, replaced)?;
        }
        // They can be heard, but hear nothing. Without a sound card, there is no such device.
        match allow(&sandbox, Path::new(PLAYER), WRITE) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                return Err(failed(Path::new(PLAYER))(err));
            }
            _ => {}
        }
    }
    if wanted.model.is_some() && !wanted.has_network {
        let place = Path::new(PASS_SOCKET);
        allow(&sandbox, place, READ | WRITE).map_err(failed(place))?;
    }
    for part in layer.iter().flat_map(|layer| &layer.parts) {
        sandbox
            .layer(&part.real, &part.changes)
            .map_err(failed(&part.real))?;
    }
    let disk = wanted.disk.map(Space::bytes).transpose();
    let mut limits = vec![
        (Limit::Memory, wanted.memory),
        (Limit::Disk, disk.map_err(|err| describe(&err))?),
        (Limit::Threads, wanted.processes),
    ];
    if !wanted.has_network {
        limits.push((Limit::Network, Some(0)));
    }
    if let Some(count) = wanted.cpus {
        let all = sandbox::own_processors().map_err(|err| describe(&err))?;
        let chosen = some_processors(all, count, std::process::id());
        limits.push((Limit::Processors, Some(chosen)));
    }
    for (what, value) in limits {
        if let Some(value) = value {
            sandbox.limit(what, value).map_err(|err| describe(&err))?;
        }
    }
    Ok(sandbox)
}

/// So many of these processors. All are bits. Where it starts depends on a number, so that several
/// sandboxes do not all get the same.
fn some_processors(all: u64, count: u32, number: u32) -> u64 {
    let all: Vec<u32> = (0..u64::BITS).filter(|cpu| all & 1 << cpu != 0).collect();
    let first = number as usize % all.len().max(1);
    let chosen = all.iter().cycle().skip(first);
    let chosen = chosen.take(all.len().min(count as usize));
    chosen.fold(0, |bits, cpu| bits | 1 << cpu)
}

/// Shows the fonts of this system to the programs of another one, which has few. They look for some
/// in the home directory.
fn show_fonts(sandbox: &Sandbox, replaced: &Replaced) -> Result<()> {
    let home = env::var_os("HOME").and_then(|home| fs::canonicalize(home).ok());
    let place = home.map(|home| home.join(".local/share/fonts/ristux"));
    let own = place.and_then(|place| replaced.inside(&place));
    let (Some(own), Ok(fonts)) = (own, fs::canonicalize(FONTS)) else {
        return Ok(());
    };
    make_place(&own, true)
        .and_then(|()| sandbox.replace(&own, &fonts))
        .and_then(|()| sandbox.allow(&fonts, READ, true))
        .map_err(failed(&own))
}

/// A symbolic link that was given also has to be where the sandbox has another directory.
fn keep_link(replaced: &Replaced, place: &Path) -> io::Result<()> {
    let (Ok(target), Some(name)) = (fs::read_link(place), place.file_name()) else {
        return Ok(());
    };
    let above = match place.parent() {
        Some(above) if !above.as_os_str().is_empty() => above,
        _ => Path::new("."),
    };
    let Some(own) = replaced.inside(&fs::canonicalize(above)?.join(name)) else {
        return Ok(());
    };
    make_place(own.parent().unwrap_or(&own), true)?;
    match std::os::unix::fs::symlink(target, own) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

/// Creates a directory or an empty file, with everything above.
fn make_place(place: &Path, is_directory: bool) -> io::Result<()> {
    if place.exists() {
        return Ok(());
    }
    if is_directory {
        return fs::create_dir_all(place);
    }
    fs::create_dir_all(place.parent().unwrap_or(place))?;
    fs::File::create(place).map(drop)
}

/// Whether the command can see a directory.
fn is_visible(wanted: &Wanted, replaced: &Replaced, place: &Path) -> bool {
    if replaced.0.iter().any(|(covered, _)| covered == place) {
        return true;
    }
    let system = if wanted.root.is_some() {
        &[][..]
    } else {
        &SYSTEM[..]
    };
    let usual = system.iter().map(|place| (PathBuf::from(place), READ));
    let given = wanted.paths.iter();
    let given = given.filter_map(|(path, rights)| Some((fs::canonicalize(path).ok()?, *rights)));
    // The nearest rule counts, and the last one of these.
    usual
        .chain(given)
        .filter(|(rule, _)| place.starts_with(rule))
        .max_by_key(|(rule, _)| {
            rule.components()
                .filter(|c| *c != Component::RootDir)
                .count()
        })
        .is_some_and(|(rule, rights)| {
            // What is given above /tmp does not include what is in it.
            let mut covered = replaced.0.iter().map(|(covered, _)| covered);
            let is_other =
                covered.any(|covered| place.starts_with(covered) && !rule.starts_with(covered));
            rights != 0 && !is_other
        })
}

fn is_secret(name: &OsStr) -> bool {
    let name = name.to_string_lossy().to_uppercase();
    SECRET_WORDS.iter().any(|word| name.contains(word))
}

extern "C" fn wake(signal: libc::c_int) {
    let byte = signal as u8;
    // SAFETY: `write` may be called in a handler, and the byte is there.
    unsafe {
        libc::write(WAKES.load(Ordering::Relaxed), (&raw const byte).cast(), 1);
    }
}

/// Waits until something can be read, or until a time. Returns whether it can.
fn wait_until_readable(file: &impl AsRawFd, end: Option<Instant>) -> bool {
    loop {
        let timeout = match end {
            // Rounded up, so that this does not turn around in the last millisecond.
            Some(end) => {
                let left = end.saturating_duration_since(Instant::now()).as_micros();
                left.div_ceil(1000).min(i32::MAX as u128) as i32
            }
            None => -1,
        };
        let mut poll = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: There is one structure.
        match unsafe { libc::poll(&mut poll, 1, timeout) } {
            1.. => return true,
            0 if end.is_some_and(|end| Instant::now() >= end) => return false,
            _ => {}
        }
    }
}

enum Outcome {
    Ended(ExitStatus),
    TimeOver,
    Told(i32),
}

/// Waits for the command, a signal, or the end of its time.
fn watch(mut child: Child, time: Option<Duration>) -> Result<Outcome> {
    use std::io::Read;
    let end = time.and_then(|time| Instant::now().checked_add(time));
    let (mut reader, writer) = io::pipe().map_err(|err| describe(&err))?;
    let writer = writer.into_raw_fd();
    WAKES.store(writer, Ordering::Relaxed);
    // SAFETY: The handler only writes to a pipe that stays open.
    unsafe {
        for signal in [libc::SIGTERM, libc::SIGHUP] {
            libc::signal(signal, wake as *const () as libc::sighandler_t);
        }
    }
    let waiter = thread::spawn(move || {
        let status = child.wait();
        wake(0);
        status
    });
    if !wait_until_readable(&reader, end) {
        return Ok(Outcome::TimeOver);
    }
    let mut byte = [0];
    reader.read_exact(&mut byte).map_err(|err| describe(&err))?;
    if byte[0] != 0 {
        return Ok(Outcome::Told(byte[0].into()));
    }
    let status = waiter.join().map_err(|_| "the command got lost")?;
    status.map(Outcome::Ended).map_err(|err| describe(&err))
}

/// The layer that is wanted, and with it all directories that it covers.
fn find_layer(wanted: &mut Wanted) -> Result<Option<Layer>> {
    let Some(name) = &wanted.layer else {
        return Ok(None);
    };
    let given = wanted
        .paths
        .iter()
        .filter(|(_, rights)| rights & WRITE != 0);
    let mut places = Vec::new();
    for (place, _) in given {
        let real = fs::canonicalize(place);
        let real = real.map_err(|err| format!("{}: {}", place.display(), describe(&err)))?;
        if !real.is_dir() {
            let place = place.display();
            return Err(format!("{place}: a layer can only cover directories"));
        }
        // One inside another one is covered already.
        places.push(real);
    }
    let is_inner = |place: &PathBuf| {
        let mut others = places.iter().filter(|other| *other != place);
        others.any(|other| place.starts_with(other))
    };
    let outer: Vec<_> = places
        .iter()
        .filter(|place| !is_inner(place))
        .cloned()
        .collect();
    let layer = Layer::for_commands(name, &outer)?;
    for part in &layer.parts {
        if !places.contains(&part.real) {
            // First, so that what was given in it counts.
            let all = READ | WRITE | RUN;
            wanted.paths.insert(0, (part.real.clone(), all));
        }
    }
    Ok(Some(layer))
}

/// Where programs talk to the desktop.
struct Windows {
    /// `XDG_RUNTIME_DIR`, of which the command gets one of its own.
    directory: PathBuf,
    socket: PathBuf,
}

impl Windows {
    fn find() -> Result<Self> {
        let find = || {
            let directory = fs::canonicalize(env::var_os("XDG_RUNTIME_DIR")?).ok()?;
            let socket = directory.join(env::var_os("WAYLAND_DISPLAY")?);
            socket.exists().then_some(Self { directory, socket })
        };
        find().ok_or_else(|| "there is no desktop here that could show windows".into())
    }
}

fn screen_socket() -> Result<PathBuf> {
    let find = || {
        let directory = fs::canonicalize(env::var_os("XDG_RUNTIME_DIR")?).ok()?;
        let mut name = env::var_os("WAYLAND_DISPLAY").filter(|name| !name.is_empty())?;
        name.push("-control");
        Some(directory.join(name)).filter(|socket| socket.exists())
    };
    find().ok_or_else(|| "there is no desktop here that it could use".into())
}

/// The directories that the command does not get, but others in the place of them.
fn replaced(wanted: &Wanted) -> Vec<Replacement> {
    let given = wanted.paths.iter().filter(|(_, rights)| *rights != 0);
    let given: Vec<_> = given
        .filter_map(|(place, _)| fs::canonicalize(place).ok())
        .collect();
    let common = PathBuf::from(COMMON);
    let home = env::var_os("HOME").and_then(|home| fs::canonicalize(home).ok());
    let home = home.filter(|home| {
        let is_usual = home.is_dir() && home != Path::new("/") && !home.starts_with(COMMON);
        is_usual && !given.iter().any(|place| home.starts_with(place))
    });
    let common = Some(common).filter(|common| !given.contains(common));
    let new = |real: PathBuf| Replacement {
        real,
        own: Own::New,
    };
    let shared = Some(PathBuf::from(SHARED)).filter(|shared| !given.contains(shared));
    let mut all: Vec<_> = common.into_iter().chain(shared).map(new).collect();
    all.extend(home.map(|real| Replacement {
        real,
        own: wanted.home.clone().map_or(Own::New, Own::Known),
    }));
    // Programs with windows keep sockets of their own there.
    all.extend(
        wanted
            .windows
            .iter()
            .map(|windows| new(windows.directory.clone())),
    );
    if let Some(root) = &wanted.root {
        // The directories above the home and what is given, and not what this system has there.
        let is_there = |place: &&Path| within(root, place).is_dir();
        let places = PLACES.map(Path::new).into_iter().filter(is_there);
        let places = places.filter(|place| !all.iter().any(|known| known.real == *place));
        let places: Vec<_> = places.map(PathBuf::from).collect();
        all.extend(places.into_iter().map(new));
        let others = NAMES.map(Path::new).into_iter();
        let others = others.filter(|place| place.is_file() && within(root, place).is_file());
        all.extend(others.map(PathBuf::from).map(new));
        // Everybody has a name there. Who may change the system does that with its own files.
        let is_changed = given.iter().any(|place| root.starts_with(place));
        let names = people::missing(root).unwrap_or_default().into_iter();
        let names =
            names.filter(|(file, _)| !is_changed && within(root, Path::new(file)).is_file());
        all.extend(names.map(|(file, text)| Replacement {
            real: file.into(),
            own: Own::Text(text),
        }));
        let run = Path::new("/run");
        all.extend(within(root, run).is_dir().then(|| new(run.into())));
    }
    all
}

/// What lets the programs use a model.
struct Pass {
    text: String,
    model: String,
    /// The service forgets the pass when this is closed.
    _connection: UnixStream,
}

impl Pass {
    fn new(model: &str, wanted: &Wanted, sandbox: &Sandbox) -> Result<Self> {
        let request = json!({"model": model, "tokens": wanted.tokens});
        let (answer, connection) = models::ask("POST", "/pass", &request)?;
        let text = |name: &str| answer[name].as_str().unwrap_or_default().to_owned();
        if !wanted.has_network {
            start_relay(sandbox)?;
        }
        Ok(Self {
            text: text("pass"),
            model: text("model"),
            _connection: connection,
        })
    }

    fn variables(&self) -> [(&'static str, String); 5] {
        [
            ("OPENAI_BASE_URL", format!("http://{}/v1", models::ADDRESS)),
            ("OPENAI_API_KEY", self.text.clone()),
            ("ANTHROPIC_BASE_URL", format!("http://{}", models::ADDRESS)),
            ("ANTHROPIC_API_KEY", self.text.clone()),
            ("RISTUX_MODEL", self.model.clone()),
        ]
    }
}

/// Programs without a network find the service at the same address as others, because one in
/// their sandbox passes everything on. It ends with the sandbox.
fn start_relay(sandbox: &Sandbox) -> Result<()> {
    let failed = |err: io::Error| format!("the way to the model: {}", describe(&err));
    let mut command = Command::new("/bin/models");
    command.arg("relay").env_clear().current_dir("/");
    command.stdin(Stdio::null()).stdout(Stdio::piped());
    let entered = std::ptr::from_ref(sandbox) as usize;
    // SAFETY: The sandbox lives until the program has started, and `enter` is one system call.
    let mut child = unsafe {
        command.pre_exec(move || (*(entered as *const Sandbox)).enter());
        command.spawn().map_err(failed)?
    };
    let mut line = String::new();
    let output = child.stdout.take().map(BufReader::new);
    let read = output.map(|mut output| output.read_line(&mut line));
    match read {
        Some(Ok(len)) if len > 0 => {}
        _ => return Err("the way to the model could not be made".into()),
    }
    thread::spawn(move || child.wait());
    Ok(())
}

/// The command with everything but what a model needs. It enters the sandbox when it starts,
/// which has to live until then.
fn command(wanted: &Wanted, replaced: &Replaced, sandbox: &Sandbox) -> Result<Command> {
    let mut command = Command::new(&wanted.command[0]);
    command.args(&wanted.command[1..]);
    if replaced.inside(Path::new(COMMON)).is_some() {
        command.env("TMPDIR", COMMON);
    }
    if wanted.root.is_some() {
        command.env("PATH", PATH).env("SHELL", "/bin/sh");
    }
    for (name, _) in env::vars_os() {
        if is_secret(&name) && !wanted.variables.contains(&name) {
            command.env_remove(name);
        }
    }
    // It names an open file, and the command gets none of these.
    command.env_remove("WAYLAND_SOCKET");
    let here = env::current_dir().and_then(fs::canonicalize);
    let start = match here {
        Ok(here) if is_visible(wanted, replaced, &here) => here,
        _ => PathBuf::from(COMMON),
    };
    let start = std::ffi::CString::new(start.into_os_string().into_encoded_bytes())
        .map_err(|_| "a bad working directory")?;
    let entered = std::ptr::from_ref(sandbox) as usize;
    // SAFETY: This only makes system calls.
    unsafe {
        command.pre_exec(move || {
            // Files that this program got by mistake are not for the command.
            sandbox::close_for_next_program(3)?;
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            (*(entered as *const Sandbox)).enter()?;
            match libc::chdir(start.as_ptr()) {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        });
    }
    Ok(command)
}

/// Says why, and gives the status for it.
fn cannot_run(wanted: &Wanted, err: &io::Error) -> u8 {
    let name = wanted.command[0].to_string_lossy();
    eprintln!("sandbox: cannot run {name}: {}", describe(err));
    match err.kind() {
        io::ErrorKind::NotFound => NOT_FOUND,
        _ => NOT_STARTED,
    }
}

fn run(mut wanted: Wanted) -> Result<u8> {
    if let Some(process) = wanted.with {
        return shared::run(&wanted, process);
    }
    let layer = find_layer(&mut wanted)?;
    let wanted = &wanted;
    let temporary = Temporary::new(replaced(wanted))?;
    let sandbox = prepare(wanted, &temporary.own, layer.as_ref())?;
    // The other program gives the sandbox back when this connection ends.
    let _portal = match &wanted.portal {
        Some(socket) => {
            let failed = |err: io::Error| format!("{}: {}", socket.display(), describe(&err));
            let stream = UnixStream::connect(socket).map_err(failed)?;
            link::send(&stream, 0, &[], &[sandbox.as_fd()]).map_err(failed)?;
            Some(stream)
        }
        None => None,
    };
    let pass = match &wanted.model {
        Some(model) => Some(Pass::new(model, wanted, &sandbox)?),
        None => None,
    };
    let recorder = match &wanted.record {
        Some(place) => {
            let failed = |err: io::Error| format!("{}: {}", place.display(), describe(&err));
            let output = fs::File::create(place).map_err(failed)?;
            Some(Recorder::start(&sandbox, output).map_err(|err| describe(&err))?)
        }
        None => None,
    };
    let mut command = command(wanted, &temporary.own, &sandbox)?;
    for (name, value) in pass.iter().flat_map(Pass::variables) {
        command.env(name, value);
    }
    let start_time = Instant::now();
    let child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            return Ok(cannot_run(wanted, &err));
        }
    };
    // The command decides what keys such as Ctrl-C do.
    // SAFETY: Ignoring signals needs no memory.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    let outcome = watch(child, wanted.time);
    // Also what the command has left running.
    let _ = sandbox.end();
    if !wait_until_readable(&sandbox, Some(Instant::now() + PATIENCE)) {
        eprintln!("sandbox: some programs do not end");
    }
    let usage = sandbox.usage().map_err(|err| describe(&err))?;
    if let Some(recorder) = recorder {
        recorder.finish(layer.as_ref())?;
    }
    let status = match outcome? {
        Outcome::Ended(status) => {
            let is_full = wanted.memory.is_some_and(|most| usage.most_memory > most);
            if is_full && status.signal() == Some(libc::SIGKILL) {
                eprintln!("sandbox: the command needed more memory than it may have");
            }
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)) as u8
        }
        Outcome::TimeOver => {
            eprintln!("sandbox: the time of the command is over");
            TIME_OVER
        }
        Outcome::Told(signal) => 128 + signal as u8,
    };
    if wanted.shows_usage {
        eprintln!(
            "time {:.2} s, CPU {:.2} s, memory {:.1} MiB, disk {:.1} MiB, processes {}",
            start_time.elapsed().as_secs_f64(),
            usage.runtime as f64 / 1e9,
            usage.most_memory as f64 / 1048576.0,
            usage.disk as f64 / 1048576.0,
            usage.most_threads
        );
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_times() {
        assert_eq!(size("4G"), Some(4 << 30));
        assert_eq!(size("100"), Some(100));
        assert_eq!(size("1X"), None);
        assert_eq!(size("G"), None);
        assert_eq!(size("99999999T"), None);
        assert_eq!(space("4K"), Some(Space::Bytes(4096)));
        assert_eq!(space("75%"), Some(Space::Share(75)));
        for text in ["0%", "101%", "%", "-1%", "1.5%", "5%%"] {
            assert_eq!(space(text), None, "{text}");
        }
        assert!(Space::Share(1).bytes().unwrap() < Space::Share(100).bytes().unwrap());
        assert_eq!(duration("1.5m"), Some(Duration::from_secs(90)));
        assert_eq!(duration("90"), Some(Duration::from_secs(90)));
        assert_eq!(duration("-1"), None);
        assert_eq!(duration("m"), None);
    }

    #[test]
    fn processors_are_shared_out() {
        assert_eq!(some_processors(0b1111, 2, 0), 0b0011);
        assert_eq!(some_processors(0b1111, 2, 3), 0b1001);
        assert_eq!(some_processors(0b1010, 1, 1), 0b1000);
        assert_eq!(some_processors(0b1010, 9, 7), 0b1010);
        assert_eq!(some_processors(1 << 63, 1, 5), 1 << 63);
        assert_eq!(some_processors(0, 1, 5), 0);
    }

    #[test]
    fn secrets() {
        assert!(is_secret(OsStr::new("OPENAI_API_KEY")));
        assert!(is_secret(OsStr::new("github_token")));
        assert!(!is_secret(OsStr::new("PATH")));
    }
}
