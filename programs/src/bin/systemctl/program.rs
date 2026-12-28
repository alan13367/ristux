//! One program of a service: how it is started, what it says, and how it ended.

use std::{
    fs::{self, DirBuilder, File},
    io::{self, PipeReader, Read},
    mem::ManuallyDrop,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, chown},
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use ristux_programs::{
    accounts::{self, Account},
    describe,
    sandbox::Sandbox,
    signals,
};

use crate::{
    journal::{self, Journal},
    unit::{self, Kind, Line, Restart, Unit},
};

const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// How a run ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum End {
    Status(i32),
    Signal(i32),
    TimeOver,
    /// It needed more memory than it may have.
    TooLarge,
    /// It did not run at all, with the status that systemd has for this.
    NotStarted(i32, String),
}

impl End {
    pub fn of(status: ExitStatus) -> Self {
        match (status.code(), status.signal()) {
            (Some(code), _) => Self::Status(code),
            (None, signal) => Self::Signal(signal.unwrap_or(0)),
        }
    }

    pub fn is_fine(&self, unit: &Unit) -> bool {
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

    pub fn restarts(&self, unit: &Unit) -> bool {
        if matches!(self, Self::Status(code) if unit.last_statuses.contains(code)) {
            return false;
        }
        let is_fine = self.is_fine(unit);
        let is_abnormal = matches!(self, Self::Signal(_) | Self::TimeOver | Self::TooLarge);
        match unit.restart {
            Restart::No => false,
            Restart::Always => true,
            Restart::OnSuccess => is_fine,
            Restart::OnFailure => !is_fine,
            Restart::OnAbnormal => !is_fine && is_abnormal,
        }
    }

    /// Such as `code=exited, status=1/FAILURE`.
    pub fn text(&self) -> String {
        match self {
            Self::Status(0) => "code=exited, status=0/SUCCESS".into(),
            Self::Status(1) => "code=exited, status=1/FAILURE".into(),
            Self::Status(code) => format!("code=exited, status={code}/n/a"),
            Self::Signal(signal) => {
                format!("code=killed, status={signal}/{}", signal_name(*signal))
            }
            Self::TimeOver => "the time was over".into(),
            Self::TooLarge => "it needed more memory than MemoryMax= allows".into(),
            Self::NotStarted(code, what) => format!("code=exited, status={code}/{what}"),
        }
    }

    pub fn result(&self) -> &'static str {
        match self {
            Self::Status(_) | Self::NotStarted(..) => "exit-code",
            Self::Signal(_) => "signal",
            Self::TimeOver => "timeout",
            Self::TooLarge => "oom-kill",
        }
    }

    pub fn code(&self) -> i32 {
        match self {
            Self::Status(code) | Self::NotStarted(code, _) | Self::Signal(code) => *code,
            Self::TooLarge => libc::SIGKILL,
            Self::TimeOver => 0,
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
    for (name, place, own) in [
        ("RUNTIME_DIRECTORY", "/run", &unit.runtime_directories),
        ("STATE_DIRECTORY", "/var/lib", &unit.state_directories),
    ] {
        if !own.is_empty() {
            let paths = own.iter().map(|directory| format!("{place}/{directory}"));
            environment.push((name.to_owned(), paths.collect::<Vec<_>>().join(":")));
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

/// Never waits for the other end, because this process also has others to look after.
pub fn set_nonblocking(file: &impl AsRawFd) -> io::Result<()> {
    let file = file.as_raw_fd();
    // SAFETY: These take no pointers.
    let result = unsafe {
        let flags = libc::fcntl(file, libc::F_GETFL);
        libc::fcntl(file, libc::F_SETFL, flags | libc::O_NONBLOCK)
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// What a program says, on its way to the journal.
pub struct Output {
    pub unit: String,
    name: String,
    pub process: u32,
    pub pipe: PipeReader,
    /// The start of a line whose end is still missing.
    part: Vec<u8>,
    share: Share,
}

/// How much of the journal one program can take. Without a limit, one that says the same thing
/// again and again would push out what all others have said.
struct Share {
    since: Instant,
    lines: usize,
    bytes: usize,
    left_out: usize,
}

impl Share {
    const TIME: Duration = Duration::from_secs(30);
    const LINES: usize = 10_000;
    const BYTES: usize = 2 << 20;

    fn new(now: Instant) -> Self {
        Self {
            since: now,
            lines: 0,
            bytes: 0,
            left_out: 0,
        }
    }

    /// Whether another line fits. The number is there when some before it did not.
    fn take(&mut self, len: usize, now: Instant) -> (bool, Option<usize>) {
        let mut left_out = None;
        if now.duration_since(self.since) >= Self::TIME {
            left_out = Some(self.left_out).filter(|count| *count > 0);
            *self = Self::new(now);
        }
        let fits = self.lines < Self::LINES && self.bytes < Self::BYTES;
        if fits {
            self.lines += 1;
            self.bytes += len;
        } else {
            self.left_out += 1;
        }
        (fits, left_out)
    }
}

impl Output {
    /// Takes what is there, but only some of it if others wait, too. Otherwise it is all that a
    /// pipe can hold: somebody else can still write to it. Returns whether more can come.
    pub fn read(&mut self, journal: &mut Journal, takes_all: bool) -> bool {
        let mut data = [0; 16 << 10];
        let most = if takes_all { 8 } else { 4 };
        for round in 0.. {
            if round == most {
                return true;
            }
            match self.pipe.read(&mut data) {
                Ok(0) => break,
                Ok(len) => self.add(journal, &data[..len]),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return true,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        if !self.part.is_empty() {
            let part = std::mem::take(&mut self.part);
            self.write(journal, &part);
        }
        let left_out = Some(self.share.left_out).filter(|count| *count > 0);
        self.tell_missing(journal, left_out);
        false
    }

    fn add(&mut self, journal: &mut Journal, data: &[u8]) {
        for piece in data.split_inclusive(|byte| *byte == b'\n') {
            self.part.extend_from_slice(piece);
            let is_whole = piece.ends_with(b"\n");
            if is_whole || self.part.len() >= journal::LONGEST {
                let line = std::mem::take(&mut self.part);
                self.write(journal, &line);
                // The next one can use the same memory.
                self.part = line;
                self.part.clear();
            }
        }
    }

    fn tell_missing(&self, journal: &mut Journal, count: Option<usize>) {
        if let Some(count) = count {
            let text = format!("<4>It said too much at once: {count} lines are not here.");
            journal.write(Some(&self.unit), "services", std::process::id(), &text);
        }
    }

    fn write(&mut self, journal: &mut Journal, line: &[u8]) {
        let (fits, left_out) = self.share.take(line.len(), Instant::now());
        self.tell_missing(journal, left_out);
        if !fits {
            return;
        }
        let text = String::from_utf8_lossy(line);
        let text = text.trim_end_matches(['\n', '\r']);
        journal.write(Some(&self.unit), &self.name, self.process, text);
    }
}

/// Starts a command of a service in its group. Nothing of this process gets into it. An error
/// comes with a text for the journal.
pub fn start(
    unit: &Unit,
    line: &Line,
    extra: &[(&str, String)],
    group: &Sandbox,
) -> Result<(Child, Option<Output>), (End, String)> {
    let not_started =
        |code: i32, name: &str, text: String| (End::NotStarted(code, name.into()), text);
    let account = match &unit.user {
        None => None,
        Some(name) => {
            let found = Account::by_name(name).or_else(|| Account::by_id(name.parse().ok()?));
            let missing = || not_started(217, "USER", format!("There is no user {name}."));
            Some(found.ok_or_else(missing)?)
        }
    };
    let mut environment = environment_of(unit, account.as_ref())
        .map_err(|err| not_started(203, "EXEC", format!("Cannot read the environment: {err}")))?;
    let extra = extra.iter();
    environment.extend(extra.map(|(name, value)| ((*name).to_owned(), value.clone())));
    make_directories(unit, account.as_ref()).map_err(|err| {
        let text = format!("Cannot make its directories: {}", describe(&err));
        not_started(233, "RUNTIME_DIRECTORY", text)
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
    let is_there = Path::new(directory).is_dir();
    if !is_there && !may_miss {
        let text = format!("There is no directory {directory}.");
        return Err(not_started(200, "CHDIR", text));
    }
    if is_there {
        command.current_dir(directory);
    }

    let mut reader = None;
    let mut pipe = || -> io::Result<Stdio> {
        let (from, to) = io::pipe()?;
        set_nonblocking(&from)?;
        reader = Some(from);
        Ok(to.into())
    };
    let outputs = (|| {
        let own = output(unit, &unit.output)?;
        let errors = output(unit, &unit.errors)?;
        Ok(match (own, errors) {
            (Some(own), Some(errors)) => (own, Some(errors)),
            (Some(own), None) if unit.errors == "inherit" => (own, None),
            (Some(own), None) => (own, Some(pipe()?)),
            (None, errors) => (pipe()?, errors),
        })
    })();
    let (own, errors) = outputs.map_err(|err: io::Error| {
        let text = format!("Cannot open its output: {}", describe(&err));
        not_started(209, "STDOUT", text)
    })?;
    command.stdout(own);
    let copies_output = errors.is_none();
    if let Some(errors) = errors {
        command.stderr(errors);
    }

    let (mask, nice, limits) = (unit.mask.unwrap_or(0o022), unit.nice, unit.limits.clone());
    let group = group.as_raw_fd();
    // SAFETY: These are system calls, which may be made between `fork` and `exec`. The file of
    // the group is open until this function returns, and nobody closes it here.
    unsafe {
        command.pre_exec(move || {
            let check = |result: libc::c_int| match result {
                0.. => Ok(()),
                _ => Err(io::Error::last_os_error()),
            };
            check(libc::setsid())?;
            if copies_output {
                check(libc::dup2(1, 2))?;
            }
            libc::umask(mask as _);
            if let Some(nice) = nice {
                check(libc::setpriority(libc::PRIO_PROCESS, 0, nice))?;
            }
            for (what, value) in &limits {
                let value = value.unwrap_or(libc::RLIM_INFINITY);
                let limit = libc::rlimit {
                    rlim_cur: value,
                    rlim_max: value,
                };
                check(libc::setrlimit(*what as _, &limit))?;
            }
            // From here on, it counts, and nothing that it starts can get out.
            ManuallyDrop::new(Sandbox::from(OwnedFd::from_raw_fd(group))).enter()
        });
    }
    let account = match &unit.group {
        None => account,
        Some(name) => {
            let found = accounts::group(name).or_else(|| name.parse().ok());
            let missing = || not_started(216, "GROUP", format!("There is no group {name}."));
            let own = account.unwrap_or_else(|| Account {
                name: "root".into(),
                user: 0,
                group: 0,
                home: "/root".into(),
                shell: "/bin/sh".into(),
            });
            let group = found.ok_or_else(missing)?;
            Some(Account { group, ..own })
        }
    };
    // After the limits, because they may need the rights of root.
    if let Some(account) = &account {
        account.apply(&mut command);
    }
    let child = command.spawn();
    // The ends of the pipe that belong to the program are closed here.
    drop(command);
    let child = child.map_err(|err| {
        let text = format!("Cannot start {program}: {}", describe(&err));
        not_started(203, "EXEC", text)
    })?;
    let name = program.rsplit('/').next().unwrap_or(program);
    let output = reader.map(|pipe| Output {
        unit: unit.name.clone(),
        name: name.to_owned(),
        process: child.id(),
        pipe,
        part: Vec::new(),
        share: Share::new(Instant::now()),
    });
    Ok((child, output))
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
    fn nobody_fills_the_journal() {
        let start = Instant::now();
        let mut share = Share::new(start);
        let taken = (0..Share::LINES + 5).filter(|_| share.take(1, start).0);
        assert_eq!(taken.count(), Share::LINES);
        assert_eq!(share.take(1, start + Share::TIME), (true, Some(5)));
        assert_eq!(share.take(Share::BYTES, start + Share::TIME), (true, None));
        assert_eq!(share.take(1, start + Share::TIME), (false, None));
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
        assert!(End::TooLarge.restarts(&unit));
        unit.restart = Restart::OnAbnormal;
        assert!(!End::Status(1).restarts(&unit) && End::TimeOver.restarts(&unit));
        assert_eq!(End::Signal(9).text(), "code=killed, status=9/KILL");
    }
}
