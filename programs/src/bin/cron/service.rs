//! The service. One thread looks at the clock, one speaks with `crontab`, and each command that
//! runs has its own.

use std::{
    collections::HashMap,
    ffi::CString,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::Duration,
};

use ristux_programs::{accounts::Account, dates, describe, peer::Peer};

use crate::{
    SOCKET, TABLES,
    table::{self, Entry},
};

const SYSTEM_TABLE: &str = "/etc/crontab";
const SYSTEM_TABLES: &str = "/etc/cron.d";
/// It is there when `@reboot` was done. `/run` is empty after a start.
const STARTED: &str = "/run/cron.reboot";
const MINUTE: i64 = 60;
/// A clock that jumps further was wrong before.
const MOST_JUMP: i64 = 3 * 3600;
pub const LONGEST: u64 = 1 << 20;
const MOST_LINES: usize = 1000;
const MOST_CLIENTS: usize = 32;

/// A table, and what its file was like when it was read.
struct Table {
    state: (i64, i64, u64, u64),
    entries: Vec<Entry>,
}

#[derive(Default)]
struct Tables(HashMap<PathBuf, Table>);

impl Tables {
    /// Reads what has changed.
    fn update(&mut self) {
        let mut paths = vec![(PathBuf::from(SYSTEM_TABLE), None)];
        for (place, is_users) in [(SYSTEM_TABLES, false), (TABLES, true)] {
            for file in fs::read_dir(place).into_iter().flatten().flatten() {
                let name = file.file_name().to_string_lossy().into_owned();
                // Editors and package managers leave files with other names.
                let is_name = |byte: u8| byte.is_ascii_alphanumeric() || b"-_".contains(&byte);
                if name.bytes().all(is_name) || is_users && !name.contains(".new") {
                    paths.push((file.path(), is_users.then_some(name)));
                }
            }
        }
        self.0
            .retain(|path, _| paths.iter().any(|(own, _)| own == path));
        for (path, user) in paths {
            let Ok(info) = fs::metadata(&path) else {
                self.0.remove(&path);
                continue;
            };
            let state = (info.mtime(), info.mtime_nsec(), info.size(), info.ino());
            if self.0.get(&path).is_some_and(|table| table.state == state) {
                continue;
            }
            let entries = read(&path, &info, user.as_deref()).unwrap_or_else(|why| {
                eprintln!("{}: {why}", path.display());
                Vec::new()
            });
            self.0.insert(path, Table { state, entries });
        }
    }

    fn run(&self, is_due: impl Fn(&Entry) -> bool) {
        let entries = self.0.values().flat_map(|table| &table.entries);
        entries.filter(|entry| is_due(entry)).for_each(start);
    }
}

fn read(path: &Path, info: &fs::Metadata, user: Option<&str>) -> Result<Vec<Entry>, String> {
    if !info.is_file() || info.uid() != 0 || info.mode() & 0o022 != 0 {
        return Err("only root may own and change this file".into());
    }
    let text = fs::read_to_string(path).map_err(|err| describe(&err))?;
    let entries = table::parse(&text, user.is_none());
    let mut entries = entries.map_err(|(line, why)| format!("line {line}: {why}"))?;
    if let Some(user) = user {
        entries
            .iter_mut()
            .for_each(|entry| entry.user = Some(user.to_owned()));
    }
    Ok(entries)
}

/// Starts a command, and writes what it says into the journal.
fn start(entry: &Entry) {
    let entry = entry.clone();
    let spawned = thread::Builder::new().spawn(move || {
        let user = entry.user.clone().unwrap_or_default();
        if let Err(why) = work(&entry, &user) {
            eprintln!("({user}) ERROR ({why})");
        }
    });
    if let Err(err) = spawned {
        eprintln!("cannot start a command: {}", describe(&err));
    }
}

fn work(entry: &Entry, user: &str) -> Result<(), String> {
    let account = Account::by_name(user).ok_or("there is no such user")?;
    let failed = |err: io::Error| describe(&err);
    let own = |name: &str| {
        let mut variables = entry.environment.iter();
        variables
            .find(|(own, _)| own == name)
            .map(|(_, value)| value.as_str())
    };
    let shell = own("SHELL").unwrap_or("/bin/sh");
    let home = own("HOME").unwrap_or(&account.home);
    let home = CString::new(home).map_err(|_| "a strange home directory")?;
    let mut command = Command::new(shell);
    command
        .args(["-c", &entry.command])
        .env_clear()
        .env("SHELL", shell)
        .env("HOME", &account.home)
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .envs(entry.environment.iter().map(|(name, value)| (name, value)))
        // Nobody can say that they are somebody else.
        .env("LOGNAME", &account.name)
        .env("USER", &account.name);
    let (output, theirs) = io::pipe().map_err(failed)?;
    command
        .stdin(if entry.input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(theirs.try_clone().map_err(failed)?)
        .stdout(theirs);
    account.apply(&mut command);
    // SAFETY: These are system calls, which may be made between `fork` and `exec`.
    unsafe {
        command.pre_exec(move || {
            libc::setsid();
            if libc::chdir(home.as_ptr()) < 0 {
                libc::chdir(c"/".as_ptr());
            }
            Ok(())
        });
    }
    eprintln!("({user}) CMD ({})", entry.command);
    let mut child = command.spawn().map_err(failed)?;
    // Its copies of the pipe would keep the output open.
    drop(command);
    if let (Some(input), Some(mut pipe)) = (entry.input.clone(), child.stdin.take()) {
        // A command that does not read must not keep its output waiting.
        thread::spawn(move || pipe.write_all(input.as_bytes()));
    }
    let is_quiet = own("MAILTO") == Some("");
    let mut count = 0;
    let mut output = BufReader::new(output);
    let mut line = Vec::new();
    loop {
        line.clear();
        // Without an end of the line, this is enough for one.
        let len = (&mut output).take(8192).read_until(b'\n', &mut line);
        if len.map_err(failed)? == 0 {
            break;
        }
        count += 1;
        if count <= MOST_LINES && !is_quiet {
            let text = String::from_utf8_lossy(&line);
            let text = text
                .trim_end()
                .replace(|letter: char| letter.is_control() && letter != '\t', "?");
            eprintln!("({user}) CMDOUT ({text})");
        }
    }
    if count > MOST_LINES && !is_quiet {
        eprintln!("({user}) CMDOUT (and {} more lines)", count - MOST_LINES);
    }
    let status = child.wait().map_err(failed)?;
    match (status.code(), status.signal()) {
        (Some(0), _) => {}
        (Some(code), _) => eprintln!("({user}) END (exit status {code}: {})", entry.command),
        (_, signal) => {
            let signal = signal.unwrap_or(0);
            eprintln!("({user}) END (signal {signal}: {})", entry.command);
        }
    }
    Ok(())
}

/// Whether a user may have a table.
fn is_allowed(user: &str) -> bool {
    let has = |path: &str| {
        let text = fs::read_to_string(path).ok()?;
        Some(text.lines().any(|line| line.trim() == user))
    };
    user == "root"
        || has("/etc/cron.allow").unwrap_or_else(|| !has("/etc/cron.deny").unwrap_or(false))
}

/// Does what `crontab` asks for: `list`, `remove`, or `put` with the new table after the first
/// line, which also names the user.
pub fn answer(request: &str, asker: u32) -> Result<String, String> {
    let (head, text) = request.split_once('\n').unwrap_or((request, ""));
    let (what, name) = head.split_once(' ').unwrap_or((head, ""));
    let account = match name {
        "" => Account::by_id(asker).ok_or("your UID isn't in the passwd file.")?,
        name if asker == 0 => {
            let account = Account::by_name(name);
            account.ok_or_else(|| format!("user `{name}' unknown"))?
        }
        _ => return Err("must be privileged to use -u".into()),
    };
    let user = &account.name;
    if asker != 0 && !is_allowed(user) {
        return Err(format!("you ({user}) are not allowed to use this program"));
    }
    if user.contains('/') || user.starts_with('.') {
        return Err("this user cannot have a table".into());
    }
    let path = Path::new(TABLES).join(user);
    let failed = |err: io::Error| match err.kind() {
        io::ErrorKind::NotFound => format!("no crontab for {user}"),
        _ => format!("{}: {}", path.display(), describe(&err)),
    };
    match what {
        "list" => fs::read_to_string(&path).map_err(failed),
        "remove" => {
            fs::remove_file(&path).map_err(failed)?;
            eprintln!("({user}) DELETE");
            Ok(String::new())
        }
        "put" => {
            table::parse(text, false).map_err(|(line, why)| format!("line {line}: {why}"))?;
            let new = Path::new(TABLES).join(format!("{user}.new"));
            let write = || {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(TABLES)?;
                let mut options = fs::File::options();
                let mut file = options
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&new)?;
                file.write_all(text.as_bytes())?;
                file.sync_all()?;
                fs::rename(&new, &path)
            };
            write().map_err(|err| format!("{}: {}", path.display(), describe(&err)))?;
            eprintln!("({user}) REPLACE");
            Ok(String::new())
        }
        _ => Err("this is not known here".into()),
    }
}

fn serve(mut stream: UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let peer = Peer::of(&stream).ok_or(io::ErrorKind::NotConnected)?;
    let mut request = String::new();
    (&stream).take(LONGEST + 256).read_to_string(&mut request)?;
    let result = match request.len() as u64 > LONGEST {
        true => Err("the table is too long".into()),
        false => answer(&request, peer.user),
    };
    let (status, text) = match &result {
        Ok(text) => ("0", text),
        Err(why) => ("1", why),
    };
    stream.write_all(status.as_bytes())?;
    stream.write_all(text.as_bytes())?;
    stream.shutdown(Shutdown::Write)
}

fn listen() -> io::Result<()> {
    static CLIENTS: AtomicUsize = AtomicUsize::new(0);
    let _ = fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET)?;
    // Everybody can ask, and only for their own table.
    fs::set_permissions(SOCKET, fs::Permissions::from_mode(0o666))?;
    thread::Builder::new().spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                thread::sleep(Duration::from_millis(100));
                continue;
            };
            if CLIENTS.fetch_add(1, Ordering::Relaxed) >= MOST_CLIENTS {
                CLIENTS.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            thread::spawn(move || {
                let _ = serve(stream);
                CLIENTS.fetch_sub(1, Ordering::Relaxed);
            });
        }
    })?;
    Ok(())
}

pub fn run() -> Result<(), String> {
    // SAFETY: This only asks.
    if unsafe { libc::geteuid() } != 0 {
        return Err("only the system starts this".into());
    }
    if UnixStream::connect(SOCKET).is_ok() {
        return Err("it runs already".into());
    }
    listen().map_err(|err| format!("{SOCKET}: {}", describe(&err)))?;
    let mut tables = Tables::default();
    tables.update();
    if fs::File::create_new(STARTED).is_ok() {
        tables.run(|entry| entry.times.at_start);
    }
    let minute = || dates::now().div_euclid(MINUTE) * MINUTE;
    let offset = |time| dates::parts(time, false).tm_gmtoff as i64;
    // The last minute that was looked at, and the last one for commands that run once a day.
    let (mut seen, mut done) = (minute(), minute());
    loop {
        let left = MINUTE - dates::now().rem_euclid(MINUTE);
        thread::sleep(Duration::from_secs(left as u64));
        let now = minute();
        if now == seen {
            continue;
        }
        seen = now;
        tables.update();
        tables.run(|entry| !entry.times.is_fixed && entry.times.is_due(now, offset));
        if (now - done).abs() > MOST_JUMP {
            eprintln!("the clock was set, and commands in between are left out");
            done = now - MINUTE;
        }
        // Not twice if the clock was set back, and late if it was set forward.
        for time in (done + MINUTE..=now).step_by(MINUTE as usize) {
            tables.run(|entry| entry.times.is_fixed && entry.times.is_due(time, offset));
        }
        done = done.max(now);
    }
}
