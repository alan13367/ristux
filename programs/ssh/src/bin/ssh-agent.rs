//! `ssh-agent`: keeps private keys in memory, so that their passwords are asked for only once.
//! Other programs get signatures, and never the keys.

use std::{
    env,
    fs::{self, DirBuilder, File},
    io,
    os::{
        fd::AsRawFd,
        unix::{
            fs::DirBuilderExt,
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

use ristux_programs::{describe, peer::Peer};
use ristux_ssh::{
    agent::{self, CONFIRM, LIFETIME, VARIABLE, kind},
    keys::{PrivateKey, PublicKey},
    wire::{Put, Reader, forget, random},
};

const USAGE: &str = "\
usage: ssh-agent [-c | -s] [-Dd] [-a bind_address] [-t life] [command [arg ...]]
       ssh-agent [-c | -s] -k
";
const PROCESS: &str = "SSH_AGENT_PID";
const PAUSE: Duration = Duration::from_secs(1);
const MOST_KEYS: usize = 256;

struct Entry {
    key: PrivateKey,
    until: Option<Instant>,
    confirms: bool,
}

#[derive(Default)]
struct Keys {
    entries: Vec<Entry>,
    /// With a password, nobody gets anything before it comes again.
    lock: Option<Vec<u8>>,
    /// How long keys stay if nobody says it.
    life: Option<u32>,
}

static KEYS: Mutex<Keys> = Mutex::new(Keys {
    entries: Vec::new(),
    lock: None,
    life: None,
});

fn keys() -> MutexGuard<'static, Keys> {
    let mut keys = KEYS.lock().unwrap_or_else(PoisonError::into_inner);
    let now = Instant::now();
    keys.entries
        .retain(|entry| entry.until.is_none_or(|until| until > now));
    keys
}

/// Asks whoever sits at the computer. Without a program that can ask, the answer is no.
fn is_confirmed(key: &PrivateKey) -> bool {
    let Some(program) = env::var_os("SSH_ASKPASS") else {
        return false;
    };
    let question = format!(
        "Allow use of key {}?\nKey fingerprint {}.",
        key.comment,
        key.public.fingerprint()
    );
    let output = Command::new(program)
        .arg(question)
        .env("SSH_ASKPASS_PROMPT", "confirm")
        .stdin(Stdio::null())
        .output();
    output.is_ok_and(|output| {
        let text = String::from_utf8_lossy(&output.stdout)
            .trim()
            .to_lowercase();
        output.status.success() && ["", "yes"].contains(&&*text)
    })
}

fn sign(reader: &mut Reader) -> Option<Vec<u8>> {
    let key = PublicKey::parse(reader.bytes().ok()?).ok()?;
    let (data, flags) = (reader.bytes().ok()?, reader.u32().ok()?);
    let way = agent::way(&key, flags)?;
    let find = |keys: &Keys| {
        keys.entries
            .iter()
            .position(|entry| entry.key.public == key)
    };
    let copy = {
        let keys = keys();
        let entry = &keys.entries[find(&keys)?];
        if !entry.confirms {
            return entry.key.sign(way, data).ok();
        }
        // The question can take long, and others go on meanwhile.
        PrivateKey::from_wire(&mut Reader(&entry.key.to_wire())).ok()?
    };
    if !is_confirmed(&copy) {
        return None;
    }
    let keys = keys();
    let is_open = keys.lock.is_none() && find(&keys).is_some();
    is_open.then(|| copy.sign(way, data).ok())?
}

fn add(reader: &mut Reader, has_limits: bool) -> Option<()> {
    let key = PrivateKey::from_wire(reader).ok()?;
    let mut keys = keys();
    let (mut life, mut confirms) = (keys.life, false);
    while has_limits && !reader.is_empty() {
        match reader.u8().ok()? {
            LIFETIME => life = Some(reader.u32().ok()?),
            CONFIRM => confirms = true,
            // Whoever sent this wants a limit that would not be there.
            _ => return None,
        }
    }
    if !reader.is_empty() {
        return None;
    }
    let until = life.filter(|life| *life > 0);
    let until = until.map(|life| Instant::now() + Duration::from_secs(life.into()));
    keys.entries.retain(|entry| entry.key.public != key.public);
    if keys.entries.len() >= MOST_KEYS {
        return None;
    }
    keys.entries.push(Entry {
        key,
        until,
        confirms,
    });
    Some(())
}

/// Whether two passwords are the same, in a time that does not tell how much of them is.
fn is_same(one: &[u8], other: &[u8]) -> bool {
    let differences = one.iter().zip(other).fold(0, |all, (a, b)| all | (a ^ b));
    one.len() == other.len() && differences == 0
}

fn answer(message: &[u8]) -> Vec<u8> {
    let mut reader = Reader(message);
    let what = reader.u8().unwrap_or(0);
    let is_locked = keys().lock.is_some();
    let done = |done: Option<()>| {
        vec![if done.is_some() {
            kind::SUCCESS
        } else {
            kind::FAILURE
        }]
    };
    match what {
        kind::REQUEST_IDENTITIES => {
            let keys = keys();
            let mut data = vec![kind::IDENTITIES];
            let entries = if is_locked { &[] } else { &keys.entries[..] };
            data.put_u32(entries.len() as u32);
            for entry in entries {
                data.put_bytes(entry.key.public.blob());
                data.put_text(&entry.key.comment);
            }
            data
        }
        kind::UNLOCK if is_locked => {
            let password = reader.bytes().unwrap_or_default();
            let mut keys = keys();
            if keys.lock.as_ref().is_some_and(|own| is_same(own, password)) {
                keys.lock = None;
                return done(Some(()));
            }
            drop(keys);
            thread::sleep(PAUSE);
            done(None)
        }
        _ if is_locked => done(None),
        kind::SIGN => match sign(&mut reader) {
            Some(signature) => {
                let mut data = vec![kind::SIGNATURE];
                data.put_bytes(&signature);
                data
            }
            None => done(None),
        },
        kind::ADD => done(add(&mut reader, false)),
        kind::ADD_WITH_LIMITS => done(add(&mut reader, true)),
        kind::REMOVE => {
            let key = reader.bytes().unwrap_or_default();
            let mut keys = keys();
            let before = keys.entries.len();
            keys.entries.retain(|entry| entry.key.public.blob() != key);
            done((keys.entries.len() < before).then_some(()))
        }
        kind::REMOVE_ALL => {
            keys().entries.clear();
            done(Some(()))
        }
        kind::LOCK => {
            let password = reader.bytes().ok().map(<[u8]>::to_vec);
            keys().lock = password.clone();
            done(password.map(drop))
        }
        _ => done(None),
    }
}

/// Answers one program until it goes.
fn serve(mut stream: UnixStream) {
    // SAFETY: This only asks.
    let own = unsafe { libc::getuid() };
    let is_allowed = Peer::of(&stream).is_some_and(|peer| [own, 0].contains(&peer.user));
    while is_allowed && let Ok(mut message) = agent::receive(&mut stream) {
        let answer = answer(&message);
        forget(&mut message);
        if agent::send(&mut stream, &answer).is_err() {
            break;
        }
    }
}

struct Arguments {
    is_csh: bool,
    kills: bool,
    stays: bool,
    path: Option<PathBuf>,
    life: Option<u32>,
    command: Vec<String>,
}

impl Arguments {
    fn read() -> Result<Self, String> {
        let shell = env::var("SHELL").unwrap_or_default();
        let mut found = Self {
            is_csh: shell.ends_with("csh"),
            kills: false,
            stays: false,
            path: None,
            life: None,
            command: Vec::new(),
        };
        let mut words = env::args().skip(1).peekable();
        while let Some(word) = words.next_if(|word| word.starts_with('-') && word != "-") {
            if word == "--" {
                break;
            }
            let mut rest = &word[1..];
            while let Some(letter) = rest.chars().next() {
                rest = &rest[letter.len_utf8()..];
                match letter {
                    'c' => found.is_csh = true,
                    's' => found.is_csh = false,
                    'k' => found.kills = true,
                    'D' | 'd' => found.stays = true,
                    'a' | 't' | 'E' | 'P' | 'O' => {
                        let value = match std::mem::take(&mut rest) {
                            "" => words.next().ok_or(USAGE)?,
                            value => value.to_owned(),
                        };
                        match letter {
                            'a' => found.path = Some(value.into()),
                            't' => {
                                let life = agent::seconds(&value);
                                found.life = Some(life.ok_or("Invalid lifetime")?);
                            }
                            _ => {}
                        }
                    }
                    _ => return Err(format!("unknown option -- {letter}\n{USAGE}")),
                }
            }
        }
        found.command = words.collect();
        Ok(found)
    }

    /// Lines for a shell that set variables.
    fn show(&self, path: &Path, process: i32) {
        let path = path.display();
        if self.is_csh {
            println!("setenv {VARIABLE} {path};\nsetenv {PROCESS} {process};");
        } else {
            println!(
                "{VARIABLE}={path}; export {VARIABLE};\n{PROCESS}={process}; export {PROCESS};"
            );
        }
        println!("echo Agent pid {process};");
    }
}

fn kill(arguments: &Arguments) -> Result<(), String> {
    let process = env::var(PROCESS).map_err(|_| format!("{PROCESS} not set, cannot kill agent"))?;
    let number: Option<i32> = process.parse().ok().filter(|number| *number > 1);
    let number = number.ok_or(format!("{PROCESS}=\"{process}\", which is not a good PID"))?;
    // SAFETY: This is a system call.
    if unsafe { libc::kill(number, libc::SIGTERM) } < 0 {
        return Err(format!("kill: {}", describe(&io::Error::last_os_error())));
    }
    for name in [VARIABLE, PROCESS] {
        match arguments.is_csh {
            true => println!("unsetenv {name};"),
            false => println!("unset {name};"),
        }
    }
    println!("echo Agent pid {number} killed;");
    Ok(())
}

fn bind(path: &Path) -> io::Result<UnixListener> {
    // SAFETY: This only changes the mask of new files, so that only this user can connect.
    let mask = unsafe { libc::umask(0o177) };
    let listener = UnixListener::bind(path);
    // SAFETY: As above.
    unsafe { libc::umask(mask) };
    listener
}

/// A socket that only this user can reach, and the directory that was made for it.
fn listen(path: Option<&Path>) -> io::Result<(UnixListener, PathBuf, Option<PathBuf>)> {
    if let Some(path) = path {
        return Ok((bind(path)?, path.to_owned(), None));
    }
    let bytes: [u8; 9] = random().map_err(|err| io::Error::other(err.to_string()))?;
    let name = ristux_ssh::wire::to_base64(&bytes).replace(['+', '/'], "x");
    let place = env::var_os("TMPDIR").filter(|place| !place.is_empty());
    let place = PathBuf::from(place.unwrap_or_else(|| "/tmp".into())).join(format!("ssh-{name}"));
    DirBuilder::new().mode(0o700).create(&place)?;
    let path = place.join(format!("agent.{}", std::process::id()));
    Ok((bind(&path)?, path, Some(place)))
}

const ENDS: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT];

/// Works until a signal comes, and removes the socket.
fn work(listener: UnixListener, path: &Path, place: Option<&Path>) {
    // SAFETY: The set is valid, and nothing else runs yet. Threads get the same mask.
    let signals = unsafe {
        let mut signals: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        for signal in ENDS {
            libc::sigaddset(&mut signals, signal);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        // Nobody may look into the memory.
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        signals
    };
    thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => drop(thread::Builder::new().spawn(move || serve(stream))),
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
    });
    let mut signal = 0;
    // SAFETY: Both are valid during the call.
    unsafe { libc::sigwait(&signals, &mut signal) };
    let _ = fs::remove_file(path);
    place.map(fs::remove_dir);
}

fn run() -> Result<ExitCode, String> {
    let arguments = Arguments::read()?;
    if arguments.kills {
        return kill(&arguments).map(|()| ExitCode::SUCCESS);
    }
    keys().life = arguments.life;
    let (listener, path, place) = listen(arguments.path.as_deref()).map_err(|err| {
        let path = arguments.path.clone().unwrap_or_default();
        format!(
            "unix_listener: cannot bind to path {}: {}",
            path.display(),
            describe(&err)
        )
    })?;
    // SAFETY: This only asks.
    let parent = unsafe { libc::getpid() };
    if arguments.stays {
        arguments.show(&path, parent);
        work(listener, &path, place.as_deref());
        return Ok(ExitCode::SUCCESS);
    }
    let quiet = File::options().read(true).write(true).open("/dev/null");
    let quiet = quiet.map_err(|err| format!("/dev/null: {}", describe(&err)))?;
    // SAFETY: There is only one thread, so the child can go on with everything.
    let child = unsafe { libc::fork() };
    if child < 0 {
        return Err(format!("fork: {}", describe(&io::Error::last_os_error())));
    }
    if child == 0 {
        // SAFETY: These are system calls with valid descriptors.
        unsafe {
            libc::setsid();
            if !arguments.command.is_empty() {
                // It is for this command only.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                if libc::getppid() != parent {
                    libc::raise(libc::SIGTERM);
                }
            }
            for fd in 0..3 {
                libc::dup2(quiet.as_raw_fd(), fd);
            }
        }
        let _ = env::set_current_dir("/");
        work(listener, &path, place.as_deref());
        return Ok(ExitCode::SUCCESS);
    }
    let Some((program, words)) = arguments.command.split_first() else {
        arguments.show(&path, child);
        return Ok(ExitCode::SUCCESS);
    };
    let err = Command::new(program)
        .args(words)
        .env(VARIABLE, &path)
        .env(PROCESS, child.to_string())
        .exec();
    Err(format!("{program}: {}", describe(&err)))
}

fn main() -> ExitCode {
    run().unwrap_or_else(|why| {
        eprint!("{why}{}", if why.ends_with('\n') { "" } else { "\n" });
        ExitCode::FAILURE
    })
}
