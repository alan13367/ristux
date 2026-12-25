//! One sandbox for all commands of another program, such as an agent (`--with`).
//!
//! The first command makes the sandbox and leaves a process that holds it, outside. Later
//! ones get the descriptor of the sandbox from there and enter it. The holder ends the
//! sandbox with the program that the commands belong to.

use std::{
    ffi::OsStr,
    fs::{self, DirBuilder, File},
    io,
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            fs::DirBuilderExt,
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use ristux_programs::{describe, link, processes::Process, sandbox::Sandbox};
use serde_json::{Value, json};

use crate::{
    PATIENCE, Replaced, Result, Temporary, Wanted, cannot_run, command, give, layers, prepare,
    replaced, wait_until_readable,
};

const FINE: u8 = 1;
const PROBLEM: u8 = 2;
/// How long another command has to say what it wants.
const TIME_TO_ASK: Duration = Duration::from_secs(5);
/// How often the holder looks whether the program is still there.
const PAUSE: Duration = Duration::from_secs(1);

/// A process, which stays the same one when the number is used again.
struct Owner {
    pid: String,
    started: u64,
}

impl Owner {
    fn find(pid: u32) -> Option<Self> {
        let pid = pid.to_string();
        let process = Process::read(&pid).filter(|process| process.state != 'Z')?;
        Some(Self {
            pid,
            started: process.started,
        })
    }

    fn is_there(&self) -> bool {
        Process::read(&self.pid)
            .is_some_and(|process| process.state != 'Z' && process.started == self.started)
    }
}

type Rules = Vec<(PathBuf, usize)>;

pub fn run(wanted: &Wanted, pid: u32) -> Result<u8> {
    let is_alone = wanted.layer.is_some()
        || wanted.record.is_some()
        || wanted.time.is_some()
        || wanted.model.is_some()
        || wanted.root.is_some()
        || wanted.home.is_some()
        || wanted.shows_usage;
    if is_alone {
        return Err(
            "--with cannot be used with a layer, a root, a home, a record, a time, a model, or -u"
                .into(),
        );
    }
    // Processes whose parent has ended get this one, and it never ends.
    if pid == 1 {
        return Err("--with needs a process that ends".into());
    }
    let owner = Owner::find(pid).ok_or_else(|| format!("there is no process {pid}"))?;
    let home = layers::home()?;
    let failed = |err: io::Error| format!("{}: {}", home.display(), describe(&err));
    let mut builder = DirBuilder::new();
    let made = builder.recursive(true).mode(0o700).create(&home);
    made.map_err(failed)?;
    let place = home.join(format!(".with-{pid}-{}", owner.started));
    let mut rules = Rules::new();
    for (path, rights) in &wanted.paths {
        let path = std::path::absolute(path).map_err(|err| describe(&err))?;
        rules.push((path, *rights));
    }

    // Several commands can start at the same time, and only one may make it.
    let lock = File::create(home.join(".lock")).map_err(failed)?;
    lock.lock().map_err(failed)?;
    let (sandbox, own) = match UnixStream::connect(&place) {
        Ok(holder) => {
            drop(lock);
            ask(&holder, &rules)?
        }
        Err(_) => {
            let _ = fs::remove_file(&place);
            let listener = UnixListener::bind(&place).map_err(failed)?;
            let temporary = Temporary::new(replaced(wanted))?;
            let sandbox = prepare(wanted, &temporary.own, None)?;
            // Nothing inside may talk to the holder, even if the home directory was given.
            let hidden = sandbox.allow(&home, 0, true);
            hidden.map_err(failed)?;
            let holder = Holder {
                sandbox,
                temporary,
                rules,
                owner,
                listener,
                place,
            };
            match fork_twice().map_err(|err| describe(&err))? {
                Side::Holder => {
                    drop(lock);
                    holder.stay();
                    std::process::exit(0);
                }
                Side::Command => {}
            }
            let Holder {
                sandbox, temporary, ..
            } = holder;
            // The holder removes the directories.
            let temporary = std::mem::ManuallyDrop::new(temporary);
            (sandbox, Replaced(temporary.own.0.clone()))
        }
    };
    let err = command(wanted, &own, &sandbox)?.exec();
    Ok(cannot_run(wanted, &err))
}

/// Gets the sandbox from its holder.
fn ask(holder: &UnixStream, rules: &Rules) -> Result<(Sandbox, Replaced)> {
    let lost = |err: io::Error| format!("the holder of the sandbox: {}", describe(&err));
    let mut list = Vec::new();
    for (path, rights) in rules {
        let text = path.to_str();
        let text = text.ok_or_else(|| format!("{}: this name is not UTF-8", path.display()))?;
        list.push(json!([text, rights]));
    }
    let request = Value::from(list).to_string();
    link::send(holder, FINE, request.as_bytes(), &[]).map_err(lost)?;
    let answer = link::receive(holder).map_err(lost)?;
    let text = String::from_utf8_lossy(&answer.data);
    let file = answer.files.into_iter().next();
    let (FINE, Some(file)) = (answer.kind, file) else {
        return Err(text.into_owned());
    };
    let pairs: Value = serde_json::from_str(&text).map_err(|err| err.to_string())?;
    let pairs = pairs.as_array().into_iter().flatten();
    let path = |value: &Value| PathBuf::from(value.as_str().unwrap_or_default());
    let pairs = pairs.map(|pair| (path(&pair[0]), path(&pair[1])));
    Ok((Sandbox::from(file), Replaced(pairs.collect())))
}

enum Side {
    Holder,
    Command,
}

/// The holder must be no child of the command, which could wait for it.
fn fork_twice() -> io::Result<Side> {
    // SAFETY: This program has one thread, so its copies can go on like it.
    unsafe {
        match libc::fork() {
            -1 => Err(io::Error::last_os_error()),
            0 => {
                libc::setsid();
                match libc::fork() {
                    0 => Ok(Side::Holder),
                    result => libc::_exit(i32::from(result < 0)),
                }
            }
            child => {
                let mut status = 0;
                while libc::waitpid(child, &raw mut status, 0) < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::Interrupted {
                        return Err(err);
                    }
                }
                match status {
                    0 => Ok(Side::Command),
                    _ => Err(io::Error::other("no process for the holder")),
                }
            }
        }
    }
}

struct Holder {
    sandbox: Sandbox,
    temporary: Temporary,
    /// Those that the sandbox has already.
    rules: Rules,
    owner: Owner,
    listener: UnixListener,
    place: PathBuf,
}

impl Holder {
    /// Gives the sandbox to commands, until the program that they belong to has ended.
    fn stay(mut self) {
        // Whoever reads the output of the command waits until nobody has it any more.
        if let Ok(null) = File::options().read(true).write(true).open("/dev/null") {
            for number in 0..3 {
                // SAFETY: These are plain system calls.
                unsafe { libc::dup2(null.as_raw_fd(), number) };
            }
        }
        // Signals for the program that starts commands are not for this one.
        for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP, libc::SIGTERM] {
            // SAFETY: As above.
            unsafe { libc::signal(signal, libc::SIG_IGN) };
        }
        let _ = std::env::set_current_dir("/");
        while self.owner.is_there() {
            if !wait_until_readable(&self.listener, Some(Instant::now() + PAUSE)) {
                continue;
            }
            if let Ok((client, _)) = self.listener.accept() {
                // A command that has gone needs no answer.
                let _ = self.answer(&client);
            }
        }
        let _ = fs::remove_file(&self.place);
        let _ = self.sandbox.end();
        wait_until_readable(&self.sandbox, Some(Instant::now() + PATIENCE));
    }

    fn answer(&mut self, client: &UnixStream) -> io::Result<()> {
        client.set_read_timeout(Some(TIME_TO_ASK))?;
        let request = link::receive(client)?;
        let rules: Vec<(PathBuf, usize)> = serde_json::from_slice(&request.data)?;
        for (path, rights) in rules {
            if self
                .rules
                .iter()
                .any(|(own, given)| (own, *given) == (&path, rights))
            {
                continue;
            }
            if let Err(text) = give(&self.sandbox, None, &self.temporary.own, &path, rights) {
                return link::send(client, PROBLEM, text.as_bytes(), &[]);
            }
            self.rules.push((path, rights));
        }
        let text = |path: &Path| AsRef::<OsStr>::as_ref(path).to_string_lossy().into_owned();
        let pairs = self.temporary.own.0.iter();
        let pairs: Vec<_> = pairs
            .map(|(place, own)| json!([text(place), text(own)]))
            .collect();
        let data = Value::from(pairs).to_string();
        link::send(client, FINE, data.as_bytes(), &[self.sandbox.as_fd()])
    }
}
