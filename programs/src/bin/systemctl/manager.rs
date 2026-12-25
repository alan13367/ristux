//! The part that starts services, watches them, and starts them again. `init` runs it as root.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, DirBuilder, File},
    io::{self, BufRead, BufReader, PipeReader, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, chown},
        net::{UnixListener, UnixStream},
        process::{CommandExt, ExitStatusExt},
    },
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ristux_programs::{
    accounts::{self, Account},
    dates, describe,
    peer::Peer,
    processes::{self, Process},
    signals,
};
use serde_json::{Value, json};

use crate::{
    SOCKET,
    journal::{self, Journal},
    unit::{self, Kill, Kind, Line, Restart, Unit},
};

/// What ran before this process, if another one had to take its place.
const RUNNING: &str = "/run/services.running";
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const MOST_CLIENTS: usize = 64;
const LONGEST_REQUEST: u64 = 64 << 10;
/// How long what a service leaves behind may take to end.
const LEFTOVER_TIME: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Inactive,
    Activating,
    Active,
    Deactivating,
    /// It waits to be started again.
    Pausing,
    Failed,
}

/// How a run ended.
#[derive(Clone, Debug, Eq, PartialEq)]
enum End {
    Status(i32),
    Signal(i32),
    TimeOver,
    /// It did not run at all, with the status that systemd has for this.
    NotStarted(i32, String),
}

#[derive(Default)]
struct Entry {
    unit: Option<Unit>,
    phase: Phase,
    /// Somebody wants it to run.
    is_wanted: bool,
    /// The thread that takes care of it exists.
    is_watched: bool,
    main: Option<u32>,
    changed: i64,
    end: Option<End>,
    is_at_limit: bool,
    restarts: u32,
    starts: VecDeque<Instant>,
}

pub struct Manager {
    journal: Journal,
    entries: Mutex<BTreeMap<String, Entry>>,
    changed: Condvar,
    clients: AtomicUsize,
}

impl End {
    fn of(status: ExitStatus) -> Self {
        match (status.code(), status.signal()) {
            (Some(code), _) => Self::Status(code),
            (None, signal) => Self::Signal(signal.unwrap_or(0)),
        }
    }

    fn is_fine(&self, unit: &Unit) -> bool {
        match self {
            Self::Status(code) => *code == 0 || unit.fine_statuses.contains(code),
            // Whoever sends these means it.
            Self::Signal(signal) => {
                unit.kind == Kind::Simple
                    && [libc::SIGHUP, libc::SIGINT, libc::SIGTERM, libc::SIGPIPE].contains(signal)
            }
            _ => false,
        }
    }

    fn restarts(&self, unit: &Unit) -> bool {
        if matches!(self, Self::Status(code) if unit.last_statuses.contains(code)) {
            return false;
        }
        let is_fine = self.is_fine(unit);
        match unit.restart {
            Restart::No => false,
            Restart::Always => true,
            Restart::OnSuccess => is_fine,
            Restart::OnFailure => !is_fine,
            Restart::OnAbnormal => !is_fine && matches!(self, Self::Signal(_) | Self::TimeOver),
        }
    }

    /// Such as `code=exited, status=1/FAILURE`.
    fn text(&self) -> String {
        match self {
            Self::Status(0) => "code=exited, status=0/SUCCESS".into(),
            Self::Status(1) => "code=exited, status=1/FAILURE".into(),
            Self::Status(code) => format!("code=exited, status={code}/n/a"),
            Self::Signal(signal) => {
                format!("code=killed, status={signal}/{}", signal_name(*signal))
            }
            Self::TimeOver => "the time was over".into(),
            Self::NotStarted(code, what) => format!("code=exited, status={code}/{what}"),
        }
    }

    fn result(&self) -> &'static str {
        match self {
            Self::Status(_) | Self::NotStarted(..) => "exit-code",
            Self::Signal(_) => "signal",
            Self::TimeOver => "timeout",
        }
    }
}

fn signal_name(number: i32) -> String {
    let names = [
        "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2",
        "PIPE", "ALRM", "TERM",
    ];
    let name = names
        .iter()
        .find(|name| signals::number(name) == Some(number));
    name.map_or_else(|| number.to_string(), |name| (*name).to_owned())
}

fn send_signal(process: i64, signal: i32) {
    if let Ok(process) = i32::try_from(process)
        && process > 1
    {
        // SAFETY: This takes no pointers.
        unsafe { libc::kill(process, signal) };
    }
}

/// The processes of a service: those in the session of the first one, and what they started.
fn members(main: u32) -> Vec<Process> {
    let all = processes::all();
    let mut own: BTreeSet<_> = all
        .iter()
        .filter(|process| process.session == i64::from(main) || process.pid == i64::from(main))
        .map(|process| process.pid)
        .collect();
    loop {
        let before = own.len();
        own.extend(
            all.iter()
                .filter(|process| own.contains(&process.parent))
                .map(|process| process.pid)
                .collect::<Vec<_>>(),
        );
        if own.len() == before {
            break;
        }
    }
    let is_alive = |process: &Process| process.state != 'Z';
    all.into_iter()
        .filter(|process| own.contains(&process.pid) && is_alive(process))
        .collect()
}

/// Puts the variables of the environment into the words of a command. `$NAME` as a word by itself
/// becomes several.
fn fill_in(words: &[String], environment: &[(String, String)]) -> Vec<String> {
    let value = |name: &str| {
        let found = environment.iter().rev().find(|(own, _)| own == name);
        found.map_or("", |(_, value)| value.as_str())
    };
    let is_name = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|letter| letter.is_ascii_alphanumeric() || letter == '_')
    };
    let mut result = Vec::new();
    for word in words {
        if let Some(name) = word.strip_prefix('$').filter(|name| is_name(name)) {
            result.extend(value(name).split_whitespace().map(str::to_owned));
            continue;
        }
        let mut text = String::new();
        let mut rest = word.as_str();
        while let Some((before, after)) = rest.split_once('$') {
            text += before;
            rest = after;
            if let Some(after) = rest.strip_prefix('$') {
                text.push('$');
                rest = after;
            } else if let Some((name, after)) =
                rest.strip_prefix('{').and_then(|rest| rest.split_once('}'))
                && is_name(name)
            {
                text += value(name);
                rest = after;
            } else {
                text.push('$');
            }
        }
        result.push(text + rest);
    }
    result
}

/// The lines of a file with variables, such as those in `/etc/default`.
fn read_environment(text: &str) -> Vec<(String, String)> {
    let lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with(['#', ';']));
    let pair = |line: &str| {
        let (name, value) = line.split_once('=')?;
        Some((name.trim().to_owned(), unit::words(value).join(" ")))
    };
    lines.filter_map(pair).collect()
}

fn environment_of(unit: &Unit, account: Option<&Account>) -> Result<Vec<(String, String)>, String> {
    let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    let mut environment = vec![pair("PATH", PATH), pair("LANG", "C.UTF-8")];
    if let Some(account) = account {
        environment.extend([
            pair("USER", &account.name),
            pair("LOGNAME", &account.name),
            pair("HOME", &account.home),
            pair("SHELL", &account.shell),
        ]);
    }
    for (name, own) in [
        ("RUNTIME_DIRECTORY", ("/run", &unit.runtime_directories)),
        ("STATE_DIRECTORY", ("/var/lib", &unit.state_directories)),
    ] {
        if !own.1.is_empty() {
            let paths: Vec<_> = own
                .1
                .iter()
                .map(|directory| format!("{}/{directory}", own.0))
                .collect();
            environment.push((name.to_owned(), paths.join(":")));
        }
    }
    environment.extend(unit.environment.iter().cloned());
    for path in &unit.environment_files {
        let (path, may_miss) = path
            .strip_prefix('-')
            .map_or((path.as_str(), false), |path| (path, true));
        match fs::read_to_string(path) {
            Ok(text) => environment.extend(read_environment(&text)),
            Err(_) if may_miss => {}
            Err(err) => return Err(format!("{path}: {}", describe(&err))),
        }
    }
    Ok(environment)
}

/// Makes the directories in `/run` and `/var/lib` that a service wants, for its user.
fn make_directories(unit: &Unit, account: Option<&Account>) -> io::Result<()> {
    let of = |place: &'static str, names: &[String]| {
        names
            .iter()
            .map(|name| Path::new(place).join(name))
            .collect::<Vec<_>>()
    };
    let all = [
        of("/run", &unit.runtime_directories),
        of("/var/lib", &unit.state_directories),
    ]
    .concat();
    for path in all {
        if path.components().any(|part| part.as_os_str() == "..") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&path)?;
        if let Some(account) = account {
            chown(&path, Some(account.user), Some(account.group))?;
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

impl Manager {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(
        &self,
        entries: MutexGuard<'a, BTreeMap<String, Entry>>,
        time: Duration,
    ) -> MutexGuard<'a, BTreeMap<String, Entry>> {
        let result = self.changed.wait_timeout(entries, time);
        result.unwrap_or_else(PoisonError::into_inner).0
    }

    fn tell(&self, unit: &Unit, priority: u8, text: &str) {
        self.journal.write(
            Some(&unit.name),
            "services",
            std::process::id(),
            &format!("<{priority}>{text}"),
        );
    }

    fn set(&self, name: &str, change: impl FnOnce(&mut Entry)) {
        let mut entries = self.lock();
        let entry = entries.entry(name.to_owned()).or_default();
        let before = entry.phase;
        change(entry);
        if entry.phase != before {
            entry.changed = dates::now();
        }
        // For the next one, if this process should crash
        let line = |main: u32| {
            let started = Process::read(&main.to_string())?.started;
            Some(format!("{main} {started}\n"))
        };
        let running: String = entries
            .values()
            .filter_map(|entry| line(entry.main?))
            .collect();
        let _ = fs::write(RUNNING, running);
        drop(entries);
        self.changed.notify_all();
    }

    // Programs of a service

    /// Lets the lines of a program go to the journal.
    fn collect(&'static self, unit: &Unit, name: String, main: u32, output: PipeReader) {
        let unit = unit.name.clone();
        thread::spawn(move || {
            let mut output = BufReader::new(output);
            loop {
                let mut line = Vec::new();
                match output
                    .by_ref()
                    .take(journal::LONGEST as u64)
                    .read_until(b'\n', &mut line)
                {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                let text = String::from_utf8_lossy(&line);
                self.journal.write(
                    Some(&unit),
                    &name,
                    main,
                    text.trim_end_matches(['\n', '\r']),
                );
            }
        });
    }

    fn output(unit: &Unit, setting: &str) -> io::Result<Option<Stdio>> {
        let Some((way, path)) = setting.split_once(':') else {
            return Ok((setting == "null").then(Stdio::null));
        };
        let mut options = File::options();
        options.create(true).mode(0o640);
        match way {
            "append" => options.append(true),
            "file" => options.write(true),
            "truncate" => options.write(true).truncate(true),
            _ => {
                return Err(io::Error::other(format!(
                    "{}: unknown output {setting}",
                    unit.name
                )));
            }
        };
        Ok(Some(options.open(path)?.into()))
    }

    /// Starts a command of a service. Nothing of this process gets into it.
    fn spawn(
        &'static self,
        unit: &Unit,
        line: &Line,
        extra: &[(&str, String)],
    ) -> Result<Child, End> {
        let not_started = |code: i32, name: &str, text: String| {
            self.tell(unit, 3, &text);
            End::NotStarted(code, name.to_owned())
        };
        let account = match &unit.user {
            None => None,
            Some(name) => {
                let found = Account::by_name(name).or_else(|| Account::by_id(name.parse().ok()?));
                Some(
                    found.ok_or_else(|| {
                        not_started(217, "USER", format!("There is no user {name}."))
                    })?,
                )
            }
        };
        let mut environment = environment_of(unit, account.as_ref()).map_err(|err| {
            not_started(203, "EXEC", format!("Cannot read the environment: {err}"))
        })?;
        environment.extend(
            extra
                .iter()
                .map(|(name, value)| ((*name).to_owned(), value.clone())),
        );
        make_directories(unit, account.as_ref()).map_err(|err| {
            not_started(
                233,
                "RUNTIME_DIRECTORY",
                format!("Cannot make its directories: {}", describe(&err)),
            )
        })?;

        let words = fill_in(&line.words, &environment);
        let Some((program, arguments)) = words.split_first() else {
            return Err(not_started(203, "EXEC", "There is no command.".into()));
        };
        let mut command = Command::new(program);
        command
            .args(arguments)
            .env_clear()
            .envs(environment)
            .stdin(Stdio::null());
        let directory = unit.directory.as_deref().unwrap_or("/");
        let (directory, may_miss) = directory
            .strip_prefix('-')
            .map_or((directory, false), |rest| (rest, true));
        let directory = match (directory, &account) {
            ("~", Some(account)) => account.home.as_str(),
            ("~", None) => "/root",
            (directory, _) => directory,
        };
        if Path::new(directory).is_dir() || !may_miss {
            command.current_dir(directory);
        }
        if !Path::new(directory).is_dir() && !may_miss {
            return Err(not_started(
                200,
                "CHDIR",
                format!("There is no directory {directory}."),
            ));
        }
        let mut reader = None;
        let mut pipe = || -> io::Result<Stdio> {
            let (from, to) = io::pipe()?;
            reader = Some(from);
            Ok(to.into())
        };
        let outputs = (|| {
            let output = Self::output(unit, &unit.output)?;
            let errors = Self::output(unit, &unit.errors)?;
            Ok(match (output, errors) {
                (Some(output), Some(errors)) => (output, Some(errors)),
                (Some(output), None) if unit.errors == "inherit" => (output, None),
                (Some(output), None) => (output, Some(pipe()?)),
                (None, errors) => (pipe()?, errors),
            })
        })();
        let (output, errors) = outputs.map_err(|err: io::Error| {
            not_started(
                209,
                "STDOUT",
                format!("Cannot open its output: {}", describe(&err)),
            )
        })?;
        command.stdout(output);
        let copies_output = errors.is_none();
        if let Some(errors) = errors {
            command.stderr(errors);
        }
        let mask = unit.mask.unwrap_or(0o022);
        // SAFETY: These are system calls, which may be made between `fork` and `exec`.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 || copies_output && libc::dup2(1, 2) < 0 {
                    return Err(io::Error::last_os_error());
                }
                libc::umask(mask as _);
                Ok(())
            });
        }
        if let Some(name) = &unit.group {
            let group = accounts::group(name).or_else(|| name.parse().ok());
            let group = group
                .ok_or_else(|| not_started(216, "GROUP", format!("There is no group {name}.")))?;
            let account = account.clone().unwrap_or_else(|| Account {
                name: "root".into(),
                user: 0,
                group: 0,
                home: "/root".into(),
                shell: "/bin/sh".into(),
            });
            Account { group, ..account }.apply(&mut command);
        } else if let Some(account) = &account {
            account.apply(&mut command);
        }
        let child = command.spawn();
        // The ends of the pipe that belong to the program are closed here.
        drop(command);
        let child = child.map_err(|err| {
            not_started(
                203,
                "EXEC",
                format!("Cannot start {program}: {}", describe(&err)),
            )
        })?;
        if let Some(reader) = reader {
            let name = program.rsplit('/').next().unwrap_or(program).to_owned();
            self.collect(unit, name, child.id(), reader);
        }
        Ok(child)
    }

    /// Runs commands one after the other, each until its end.
    fn run_lines(
        &'static self,
        unit: &Unit,
        lines: &[Line],
        extra: &[(&str, String)],
        time: Option<Duration>,
    ) -> Result<(), End> {
        let until = time.map(|time| Instant::now() + time);
        for line in lines {
            let mut child = match self.spawn(unit, line, extra) {
                Ok(child) => child,
                Err(_) if line.may_fail => continue,
                Err(end) => return Err(end),
            };
            let is_first = self
                .lock()
                .get(&unit.name)
                .is_some_and(|entry| entry.main.is_none());
            if is_first {
                self.set(&unit.name, |entry| entry.main = Some(child.id()));
            }
            let end = self.wait_for(&mut child, until);
            clear(child.id(), libc::SIGTERM);
            if is_first {
                self.set(&unit.name, |entry| entry.main = None);
            }
            if !end.is_fine(unit) && !line.may_fail {
                self.tell(unit, 4, &format!("{} ended: {}", line.words[0], end.text()));
                return Err(end);
            }
        }
        Ok(())
    }

    fn wait_for(&self, child: &mut Child, until: Option<Instant>) -> End {
        let Some(until) = until else {
            return child.wait().map_or(End::Status(1), End::of);
        };
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return End::of(status),
                Ok(None) if Instant::now() < until => thread::sleep(Duration::from_millis(20)),
                _ => {
                    clear(child.id(), libc::SIGKILL);
                    let _ = child.wait();
                    return End::TimeOver;
                }
            }
        }
    }

    /// Runs a service once, from its start to its end.
    fn run_once(&'static self, unit: &Unit) -> End {
        let is_wanted = || {
            self.lock()
                .get(&unit.name)
                .is_some_and(|entry| entry.is_wanted)
        };
        let start_time = unit.start_time.or(match unit.kind {
            Kind::Simple => Some(Duration::from_secs(90)),
            Kind::Once => None,
        });
        if let Err(end) = self.run_lines(unit, &unit.before_start, &[], start_time) {
            return end;
        }
        let end = match unit.kind {
            Kind::Once => match self.run_lines(unit, &unit.start, &[], start_time) {
                Err(end) => end,
                Ok(()) => {
                    if unit.stays && is_wanted() {
                        self.set(&unit.name, |entry| entry.phase = Phase::Active);
                        self.tell(unit, 6, &format!("Finished {}.", title(unit)));
                        let mut entries = self.lock();
                        while entries.get(&unit.name).is_some_and(|entry| entry.is_wanted) {
                            entries = self.wait(entries, Duration::from_secs(3600));
                        }
                    }
                    End::Status(0)
                }
            },
            Kind::Simple => {
                let line = unit.start.first().cloned().unwrap_or(Line {
                    words: Vec::new(),
                    may_fail: false,
                });
                let mut child = match self.spawn(unit, &line, &[]) {
                    Ok(child) => child,
                    Err(end) => return end,
                };
                let main = child.id();
                self.set(&unit.name, |entry| {
                    entry.main = Some(main);
                    if entry.is_wanted {
                        entry.phase = Phase::Active;
                    }
                });
                self.tell(unit, 6, &format!("Started {}.", title(unit)));
                let extra = [("MAINPID", main.to_string())];
                if !unit.after_start.is_empty() {
                    let _ = self.run_lines(unit, &unit.after_start, &extra, start_time);
                }
                let end = child.wait().map_or(End::Status(1), End::of);
                if unit.kill != Kill::Main && unit.kill != Kill::Nothing {
                    clear(main, unit.signal);
                }
                if line.may_fail { End::Status(0) } else { end }
            }
        };
        self.set(&unit.name, |entry| entry.main = None);
        let _ = self.run_lines(unit, &unit.after_stop, &[], Some(unit.stop_time));
        end
    }

    /// Takes care of a service until nobody wants it any more or it has ended.
    fn watch(&'static self, unit: &Unit) {
        loop {
            let end = self.run_once(unit);
            let is_fine = end.is_fine(unit);
            let mut entries = self.lock();
            let Some(entry) = entries.get_mut(&unit.name) else {
                return;
            };
            let is_wanted = entry.is_wanted;
            let now = Instant::now();
            let starts = &mut entry.starts;
            while starts
                .front()
                .is_some_and(|start| now - *start > unit.starts_within)
            {
                starts.pop_front();
            }
            let restarts = is_wanted && end.restarts(unit);
            let is_at_limit = restarts && unit.most_starts > 0 && starts.len() >= unit.most_starts;
            drop(entries);
            if !is_fine {
                self.tell(unit, 5, &format!("Its program ended: {}", end.text()));
            }
            if restarts && !is_at_limit {
                self.set(&unit.name, |entry| {
                    entry.phase = Phase::Pausing;
                    entry.end = Some(end);
                    entry.restarts += 1;
                });
                let until = Instant::now() + unit.restart_pause;
                let mut entries = self.lock();
                while Instant::now() < until
                    && entries.get(&unit.name).is_some_and(|entry| entry.is_wanted)
                {
                    entries = self.wait(entries, until.saturating_duration_since(Instant::now()));
                }
                if let Some(entry) = entries.get_mut(&unit.name)
                    && entry.is_wanted
                {
                    entry.starts.push_back(Instant::now());
                    let count = entry.restarts;
                    drop(entries);
                    self.tell(
                        unit,
                        6,
                        &format!("Starting it again, for the {count}. time."),
                    );
                    self.set(&unit.name, |entry| entry.phase = Phase::Activating);
                    continue;
                }
                drop(entries);
                self.finish(unit, None, false);
                return;
            }
            if is_at_limit {
                self.tell(
                    unit,
                    3,
                    "It ended too often in a short time, and is not started again.",
                );
            }
            // Whoever stops it does not care how it ends, unless it had to be killed.
            let is_failed =
                is_at_limit || !is_fine && (is_wanted || end == End::Signal(libc::SIGKILL));
            if is_failed {
                self.tell(
                    unit,
                    4,
                    &format!(
                        "Failed with result '{}'.",
                        if is_at_limit {
                            "start-limit-hit"
                        } else {
                            end.result()
                        }
                    ),
                );
            }
            self.finish(unit, Some(end), is_failed);
            if is_at_limit {
                self.set(&unit.name, |entry| entry.is_at_limit = true);
            }
            return;
        }
    }

    fn finish(&self, unit: &Unit, end: Option<End>, is_failed: bool) {
        let was_wanted = self
            .lock()
            .get(&unit.name)
            .is_some_and(|entry| entry.is_wanted);
        if !is_failed {
            let what = if was_wanted && unit.kind == Kind::Once {
                "Finished"
            } else if was_wanted {
                "Ended:"
            } else {
                "Stopped"
            };
            self.tell(unit, 6, &format!("{what} {}.", title(unit)));
        }
        self.set(&unit.name, |entry| {
            entry.phase = if is_failed {
                Phase::Failed
            } else {
                Phase::Inactive
            };
            entry.is_wanted = false;
            entry.is_watched = false;
            entry.main = None;
            entry.end = end.or(entry.end.take());
        });
    }

    // What somebody wants

    /// Starts a service with those that it needs. Errors have the status for the command.
    fn start(&'static self, name: &str, visited: &mut Vec<String>) -> Result<(), (u8, String)> {
        if visited.iter().any(|other| other == name) {
            return Ok(());
        }
        visited.push(name.to_owned());
        let failed = |text: String| (1, format!("Failed to start {name}: {text}"));
        if name.ends_with(".target") && unit::find(name).is_none() {
            // They only say when something happens, which is known here without them.
            return Ok(());
        }
        let unit = Unit::load(name).map_err(|text| match text.ends_with("not found.") {
            true => (5, format!("Failed to start {name}: {text}")),
            false => failed(text),
        })?;
        for problem in &unit.problems {
            self.tell(&unit, 4, &format!("{}: {problem}", unit.path.display()));
        }
        if unit.start.is_empty() && name.ends_with(".service") {
            return Err(failed(format!(
                "Unit {name} has a bad unit file setting: there is no ExecStart."
            )));
        }
        if unit
            .problems
            .iter()
            .any(|problem| problem.starts_with("Type=forking"))
        {
            return Err(failed(
                "Type=forking is not supported: the program has to stay in front.".into(),
            ));
        }
        for other in &unit.requires {
            self.start(other, visited)?;
        }
        for other in &unit.wants {
            let _ = self.start(other, visited);
        }
        if !name.ends_with(".service") {
            return Ok(());
        }
        let mut entries = self.lock();
        loop {
            let entry = entries.entry(name.to_owned()).or_default();
            match entry.phase {
                Phase::Active | Phase::Activating if entry.is_wanted => break,
                _ if entry.is_watched && !entry.is_wanted => {
                    entries = self.wait(entries, Duration::from_millis(500));
                }
                _ => break,
            }
        }
        let entry = entries.entry(name.to_owned()).or_default();
        if !entry.is_watched {
            for condition in &unit.conditions {
                let (path, wanted) = condition
                    .strip_prefix('!')
                    .map_or((condition.as_str(), true), |path| (path, false));
                if Path::new(path).exists() != wanted {
                    drop(entries);
                    self.tell(
                        &unit,
                        6,
                        &format!(
                            "{} was skipped, because of ConditionPathExists={condition}.",
                            title(&unit)
                        ),
                    );
                    return Ok(());
                }
            }
            let now = Instant::now();
            while entry
                .starts
                .front()
                .is_some_and(|start| now - *start > unit.starts_within)
            {
                entry.starts.pop_front();
            }
            if unit.most_starts > 0 && entry.starts.len() >= unit.most_starts {
                return Err(failed(format!(
                    "Unit {name} was started too often in a short time. 'systemctl reset-failed {name}' allows it again."
                )));
            }
            entry.starts.push_back(now);
            entry.unit = Some(unit.clone());
            entry.is_wanted = true;
            entry.is_watched = true;
            entry.is_at_limit = false;
            entry.restarts = 0;
            entry.end = None;
            entry.phase = Phase::Activating;
            entry.changed = dates::now();
            thread::spawn(move || self.watch(&unit));
        }
        // Until it runs, or has ended
        while let Some(entry) = entries.get(name)
            && entry.phase == Phase::Activating
        {
            entries = self.wait(entries, Duration::from_secs(1));
        }
        let end = entries
            .get(name)
            .filter(|entry| matches!(entry.phase, Phase::Failed | Phase::Pausing));
        if let Some(end) = end.and_then(|entry| entry.end.as_ref()) {
            return Err((
                1,
                format!(
                    "Job for {name} failed: {}.\nSee \"systemctl status {name}\" and \"journalctl -xeu {name}\" for details.",
                    end.text()
                ),
            ));
        }
        Ok(())
    }

    /// Ends a service, and waits for that.
    fn stop(&'static self, name: &str) -> Result<(), (u8, String)> {
        let mut entries = self.lock();
        let Some(entry) = entries.get_mut(name).filter(|entry| entry.is_watched) else {
            if unit::find(name).is_none() && !entries.contains_key(name) {
                return Err((5, format!("Failed to stop {name}: Unit {name} not loaded.")));
            }
            return Ok(());
        };
        let Some(unit) = entry.unit.clone() else {
            return Ok(());
        };
        let was_wanted = entry.is_wanted;
        entry.is_wanted = false;
        entry.phase = Phase::Deactivating;
        entry.changed = dates::now();
        let main = entry.main;
        drop(entries);
        self.changed.notify_all();
        if let (true, Some(main)) = (was_wanted, main) {
            self.tell(&unit, 6, &format!("Stopping {}...", title(&unit)));
            let extra = [("MAINPID", main.to_string())];
            let _ = self.run_lines(&unit, &unit.stop, &extra, Some(unit.stop_time));
            match unit.kill {
                Kill::All => members(main)
                    .iter()
                    .for_each(|process| send_signal(process.pid, unit.signal)),
                Kill::Main | Kill::Mixed => send_signal(main.into(), unit.signal),
                Kill::Nothing => {}
            }
        }
        let until = Instant::now() + unit.stop_time;
        let mut is_killed = false;
        let mut entries = self.lock();
        while entries
            .get(name)
            .is_some_and(|entry| entry.is_watched && !entry.is_wanted)
        {
            entries = self.wait(entries, Duration::from_millis(500));
            if Instant::now() > until && !is_killed {
                is_killed = true;
                let main = entries.get(name).and_then(|entry| entry.main);
                drop(entries);
                self.tell(&unit, 4, "It did not end in time, and is killed.");
                if let Some(main) = main {
                    members(main)
                        .iter()
                        .for_each(|process| send_signal(process.pid, libc::SIGKILL));
                }
                entries = self.lock();
            }
        }
        Ok(())
    }

    fn reload(&'static self, name: &str) -> Result<(), (u8, String)> {
        let entries = self.lock();
        let running = entries
            .get(name)
            .and_then(|entry| Some((entry.unit.clone()?, entry.main?)));
        drop(entries);
        let failed = |text: &str| (1, format!("Failed to reload {name}: {text}"));
        let (_, main) = running.ok_or_else(|| failed(&format!("Unit {name} is not active.")))?;
        let unit = Unit::load(name).map_err(|text| failed(&text))?;
        if unit.reload.is_empty() {
            return Err((
                3,
                format!(
                    "Failed to reload {name}: Job type reload is not applicable for unit {name}."
                ),
            ));
        }
        let result = self.run_lines(
            &unit,
            &unit.reload,
            &[("MAINPID", main.to_string())],
            Some(unit.stop_time),
        );
        result.map_err(|end| failed(&end.text()))
    }

    // Requests

    fn status(&self, name: &str) -> Value {
        let found = Unit::load(name);
        let entries = self.lock();
        let none = Entry::default();
        let entry = entries.get(name).unwrap_or(&none);
        let unit = found.as_ref().ok().or(entry.unit.as_ref());
        let own = entry.main.map(members).unwrap_or_default();
        let list: Vec<_> = own
            .iter()
            .map(|process| json!({"pid": process.pid, "command": process.command_line()}))
            .collect();
        let (active, sub) = match entry.phase {
            Phase::Inactive => ("inactive", "dead"),
            Phase::Activating => ("activating", "start"),
            Phase::Active if entry.main.is_some() => ("active", "running"),
            Phase::Active => ("active", "exited"),
            Phase::Deactivating => ("deactivating", "stop-sigterm"),
            Phase::Pausing => ("activating", "auto-restart"),
            Phase::Failed => ("failed", "failed"),
        };
        let file = unit::file_state(name);
        let loaded = match &found {
            Ok(_) => "loaded",
            Err(_) if file == Some("masked") => "masked",
            Err(text) if text.ends_with("not found.") => "not-found",
            Err(_) => "error",
        };
        json!({
            "name": name,
            "description": unit.map_or(name, |unit| &unit.description),
            "path": unit.map(|unit| unit.path.to_string_lossy()),
            "files": unit.map(|unit| unit.files.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>()),
            "loaded": loaded,
            "error": found.as_ref().err(),
            "enabled": file,
            "active": active,
            "sub": sub,
            "result": match (&entry.end, entry.is_at_limit) {
                (_, true) => "start-limit-hit",
                (Some(end), _) if entry.phase == Phase::Failed => end.result(),
                _ => "success",
            },
            "end": entry.end.as_ref().map(End::text),
            "code": match entry.end { Some(End::Status(code) | End::NotStarted(code, _) | End::Signal(code)) => code, _ => 0 },
            "main": entry.main,
            "since": entry.changed,
            "restarts": entry.restarts,
            "tasks": own.iter().map(|process| process.threads).sum::<u64>(),
            "memory": own.iter().map(|process| process.resident * 1024).sum::<u64>(),
            "ticks": own.iter().map(Process::ticks).sum::<u64>(),
            "processes": list,
            "problems": unit.map(|unit| unit.problems.clone()),
        })
    }

    fn known(&self) -> Vec<String> {
        let mut names = unit::all_names();
        names.extend(self.lock().keys().cloned());
        names.extend(unit::enabled());
        names.retain(|name| !name.contains("@."));
        names.sort();
        names.dedup();
        names
    }

    fn answer(&'static self, request: &Value, peer: Peer) -> Result<Value, (u8, String)> {
        let verb = request["verb"].as_str().unwrap_or_default();
        let units = request["units"].as_array().into_iter().flatten();
        let units: Vec<_> = units.filter_map(Value::as_str).collect();
        let bad = units.iter().find(|name| !unit::is_name(name));
        if let Some(name) = bad {
            return Err((1, format!("Invalid unit name \"{name}\".")));
        }
        match verb {
            "status" => {
                let names = if units.is_empty() {
                    self.known()
                } else {
                    units.iter().map(|name| (*name).to_owned()).collect()
                };
                return Ok(names.iter().map(|name| self.status(name)).collect());
            }
            "log" => {
                let name = request["name"].as_str().filter(|name| !name.is_empty());
                let user = Account::by_id(peer.user).map(|account| account.name);
                let name = name
                    .map(str::to_owned)
                    .or(user)
                    .unwrap_or_else(|| peer.user.to_string());
                let name: String = name
                    .chars()
                    .filter(|letter| !letter.is_control())
                    .take(64)
                    .collect();
                let priority = request["priority"].as_u64().unwrap_or(5).min(7);
                let text = request["text"].as_str().unwrap_or_default();
                for line in text.lines() {
                    self.journal
                        .write(None, &name, peer.process, &format!("<{priority}>{line}"));
                }
                return Ok(Value::Null);
            }
            _ => {}
        }
        if peer.user != 0 {
            let what = units
                .first()
                .map_or_else(String::new, |name| format!(" {name}"));
            return Err((
                4,
                format!(
                    "Failed to {verb}{what}: only root can do that. Try 'sudo', or 'request' as a coding agent."
                ),
            ));
        }
        let mut last = Ok(Value::Null);
        for name in units {
            let is_active = || {
                let entries = self.lock();
                entries.get(name).is_some_and(|entry| entry.is_wanted)
            };
            let restart = || {
                self.stop(name).or_else(|(status, text)| {
                    if status == 5 {
                        Ok(())
                    } else {
                        Err((status, text))
                    }
                })?;
                self.start(name, &mut Vec::new())
            };
            let result = match verb {
                "start" => self.start(name, &mut Vec::new()),
                "stop" => self.stop(name),
                "restart" => restart(),
                "try-restart" => {
                    if is_active() {
                        restart()
                    } else {
                        Ok(())
                    }
                }
                "reload" => self.reload(name),
                "reload-or-restart" => {
                    let has_reload = Unit::load(name).is_ok_and(|unit| !unit.reload.is_empty());
                    if is_active() && has_reload {
                        self.reload(name)
                    } else {
                        restart()
                    }
                }
                "reset-failed" => {
                    self.set(name, |entry| {
                        entry.starts.clear();
                        entry.is_at_limit = false;
                        if entry.phase == Phase::Failed {
                            entry.phase = Phase::Inactive;
                        }
                    });
                    Ok(())
                }
                "kill" => {
                    let main = self.lock().get(name).and_then(|entry| entry.main);
                    let signal = request["signal"].as_i64().unwrap_or(libc::SIGTERM.into()) as i32;
                    let main = main.ok_or_else(|| {
                        (1, format!("Failed to kill unit {name}: it does not run."))
                    })?;
                    members(main)
                        .iter()
                        .for_each(|process| send_signal(process.pid, signal));
                    Ok(())
                }
                _ => return Err((1, format!("Unknown command verb '{verb}'."))),
            };
            if let Err(error) = result {
                last = Err(error);
            }
        }
        last
    }

    fn serve(&'static self, stream: UnixStream) -> io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let peer = Peer::of(&stream).ok_or(io::ErrorKind::NotConnected)?;
        let mut line = String::new();
        BufReader::new(&stream)
            .take(LONGEST_REQUEST)
            .read_line(&mut line)?;
        let request: Value = serde_json::from_str(&line).unwrap_or_default();
        let answer = match self.answer(&request, peer) {
            Ok(value) => json!({"result": value}),
            Err((status, text)) => json!({"status": status, "error": text}),
        };
        (&stream).write_all(format!("{answer}\n").as_bytes())
    }

    /// Starts what belongs to the start of the system, each after those that it names.
    fn start_all(&'static self) {
        let names = unit::enabled();
        let mut after: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for unit in names.iter().filter_map(|name| Unit::load(name).ok()) {
            for other in &unit.before {
                after
                    .entry(other.clone())
                    .or_default()
                    .push(unit.name.clone());
            }
            after
                .entry(unit.name.clone())
                .or_default()
                .extend(unit.after);
        }
        for name in in_order(&names, &after) {
            // The journal has what went wrong, unless there was no unit at all.
            if let Err((_, text)) = self.start(&name, &mut Vec::new()) {
                self.journal.write(
                    Some(&name),
                    "services",
                    std::process::id(),
                    &format!("<4>{}", text.lines().next().unwrap_or_default()),
                );
            }
        }
    }
}

/// Orders names so that each comes after those that it wants to follow. Circles are cut.
fn in_order(names: &[String], after: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    fn visit(
        name: &str,
        names: &[String],
        after: &BTreeMap<String, Vec<String>>,
        seen: &mut BTreeSet<String>,
        order: &mut Vec<String>,
    ) {
        if !names.iter().any(|own| own == name) || !seen.insert(name.to_owned()) {
            return;
        }
        for other in after.get(name).into_iter().flatten() {
            visit(other, names, after, seen, order);
        }
        order.push(name.to_owned());
    }
    let mut order = Vec::new();
    let mut seen = BTreeSet::new();
    names
        .iter()
        .for_each(|name| visit(name, names, after, &mut seen, &mut order));
    order
}

fn title(unit: &Unit) -> String {
    match unit.description == unit.name {
        true => unit.name.clone(),
        false => format!("{} - {}", unit.name, unit.description),
    }
}

/// Ends what the first process of a service has left behind.
fn clear(main: u32, signal: i32) {
    let until = Instant::now() + LEFTOVER_TIME;
    // More can appear, when one starts another just before its signal arrives.
    let mut told = BTreeSet::new();
    loop {
        // The first one may only wait for its parent to take its result.
        let left: Vec<_> = members(main)
            .into_iter()
            .filter(|process| process.pid != i64::from(main) || signal == libc::SIGKILL)
            .collect();
        if left.is_empty() {
            return;
        }
        let is_late = Instant::now() > until;
        for process in &left {
            if is_late {
                send_signal(process.pid, libc::SIGKILL);
            } else if told.insert(process.pid) {
                send_signal(process.pid, signal);
            }
        }
        if is_late || signal == libc::SIGKILL {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Ends what a manager has started that is not there any more.
fn clear_before() {
    let text = fs::read_to_string(RUNNING).unwrap_or_default();
    for line in text.lines() {
        let Some((process, started)) = line.split_once(' ') else {
            continue;
        };
        let found = Process::read(process).filter(|found| found.started.to_string() == started);
        if let Some(found) = found {
            clear(found.pid as u32, libc::SIGKILL);
        }
    }
    let _ = fs::remove_file(RUNNING);
}

pub fn run() -> Result<(), String> {
    // SAFETY: This only asks.
    if unsafe { libc::geteuid() } != 0 {
        return Err("only the system starts this".into());
    }
    if UnixStream::connect(SOCKET).is_ok() {
        return Err("it runs already".into());
    }
    let failed = |err: io::Error| format!("{SOCKET}: {}", describe(&err));
    clear_before();
    let _ = fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET).map_err(failed)?;
    // Everybody can ask, and who it is decides what is allowed.
    fs::set_permissions(SOCKET, fs::Permissions::from_mode(0o666)).map_err(failed)?;
    let manager: &'static Manager = Box::leak(Box::new(Manager {
        journal: Journal::new(),
        entries: Mutex::default(),
        changed: Condvar::new(),
        clients: AtomicUsize::new(0),
    }));
    thread::spawn(|| manager.start_all());
    for stream in listener.incoming().flatten() {
        if manager.clients.fetch_add(1, Ordering::Relaxed) >= MOST_CLIENTS {
            manager.clients.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        thread::spawn(|| {
            let _ = manager.serve(stream);
            manager.clients.fetch_sub(1, Ordering::Relaxed);
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn variables_are_filled_in() {
        let environment = [
            ("A".to_owned(), "1 2".to_owned()),
            ("B".to_owned(), "x".to_owned()),
        ];
        let filled = fill_in(
            &words(&["$A", "${B}y", "a$$b", "$C", "$B-", "${A}"]),
            &environment,
        );
        assert_eq!(filled, ["1", "2", "xy", "a$b", "$B-", "1 2"]);
        let read = read_environment("# no\nA=\"1 2\"\n B = x # y\n\nnothing\n");
        assert_eq!(
            read,
            [("A".into(), "1 2".into()), ("B".into(), "x # y".into())]
        );
    }

    #[test]
    fn the_order_follows_the_wishes() {
        let after = [("a", vec!["b", "z"]), ("b", vec!["c"]), ("c", vec!["a"])];
        let after = after
            .into_iter()
            .map(|(name, list)| (name.to_owned(), words(&list)))
            .collect();
        assert_eq!(
            in_order(&words(&["a", "b", "c", "d"]), &after),
            ["c", "b", "a", "d"]
        );
    }

    #[test]
    fn ends_decide_about_the_next_start() {
        let mut unit = Unit {
            restart: Restart::OnFailure,
            fine_statuses: vec![7],
            ..Unit::default()
        };
        assert!(End::Status(1).restarts(&unit) && End::Signal(libc::SIGSEGV).restarts(&unit));
        assert!(!End::Status(7).restarts(&unit) && !End::Signal(libc::SIGTERM).restarts(&unit));
        unit.restart = Restart::OnAbnormal;
        assert!(!End::Status(1).restarts(&unit) && End::TimeOver.restarts(&unit));
        assert_eq!(End::Signal(9).text(), "code=killed, status=9/KILL");
    }
}
