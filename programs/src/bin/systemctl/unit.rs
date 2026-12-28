//! Descriptions of services, in the format of systemd.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::calendar::Calendar;

/// Where they are, the most important place first.
pub const PLACES: [&str; 3] = [
    "/etc/systemd/system",
    "/run/systemd/system",
    "/usr/lib/systemd/system",
];
/// What starts with the system is linked in one of these.
const WANTED: [&str; 2] = ["multi-user.target.wants", "timers.target.wants"];
/// How long a service may take to end, if it does not say so.
const STOP_TIME: Duration = Duration::from_secs(90);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Kind {
    /// Started once its program runs.
    #[default]
    Simple,
    /// Started once its program has ended.
    Once,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Restart {
    #[default]
    No,
    Always,
    OnSuccess,
    OnFailure,
    /// Only after a signal or a time that was over.
    OnAbnormal,
}

/// Which processes end together with a service.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Kill {
    #[default]
    All,
    Main,
    /// The first one gets the usual signal, and the others the last one.
    Mixed,
    Nothing,
}

/// A command with what stands before its path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Line {
    pub words: Vec<String>,
    /// After `-`, its failure does not matter.
    pub may_fail: bool,
}

/// When a timer runs out.
#[derive(Clone, Debug, Default)]
pub struct Timing {
    /// After the start of the computer.
    pub after_boot: Vec<Duration>,
    /// After the start of the timer.
    pub after_begin: Vec<Duration>,
    /// After its unit was started and has ended the last time.
    pub after_start: Vec<Duration>,
    pub after_end: Vec<Duration>,
    pub dates: Vec<Calendar>,
    /// Counts the time when the computer was off.
    pub is_persistent: bool,
    /// Up to so much later, at random.
    pub delay: Duration,
    pub target: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Unit {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    /// Those that are more important, too.
    pub files: Vec<PathBuf>,
    pub after: Vec<String>,
    pub before: Vec<String>,
    /// Those that start together with it.
    pub wants: Vec<String>,
    /// Those without which it does not start.
    pub requires: Vec<String>,
    /// Those that take it with them when they stop.
    pub part_of: Vec<String>,
    /// Paths that must exist, or must not after a `!`.
    pub conditions: Vec<String>,
    /// Words on the command line of the kernel, in the same way.
    pub boot_conditions: Vec<String>,
    pub kind: Kind,
    pub start: Vec<Line>,
    pub before_start: Vec<Line>,
    pub after_start: Vec<Line>,
    pub reload: Vec<Line>,
    pub stop: Vec<Line>,
    pub after_stop: Vec<Line>,
    pub restart: Restart,
    pub restart_pause: Duration,
    pub start_time: Option<Duration>,
    pub stop_time: Option<Duration>,
    pub kill: Kill,
    pub signal: i32,
    pub user: Option<String>,
    pub group: Option<String>,
    pub directory: Option<String>,
    pub runtime_directories: Vec<String>,
    pub state_directories: Vec<String>,
    pub environment: Vec<(String, String)>,
    pub environment_files: Vec<String>,
    /// `null`, `journal`, or `append:PATH` and `truncate:PATH`.
    pub output: String,
    pub errors: String,
    pub stays: bool,
    pub fine_statuses: Vec<i32>,
    /// Those after which it is not started again.
    pub last_statuses: Vec<i32>,
    pub mask: Option<u32>,
    pub nice: Option<i32>,
    /// In bytes, for all of its programs together.
    pub most_memory: Option<u64>,
    /// Processes and threads.
    pub most_tasks: Option<u64>,
    /// As bits.
    pub cpus: Option<u64>,
    /// Limits for each process, with their numbers. Nothing stands for no limit.
    pub limits: Vec<(i32, Option<u64>)>,
    pub most_starts: usize,
    pub starts_within: Duration,
    pub timer: Timing,
    /// The places that link to it when it is enabled.
    pub wanted_by: Vec<String>,
    pub aliases: Vec<String>,
    /// What could not be understood, which is told in the journal.
    pub problems: Vec<String>,
}

/// Splits like a shell, with quotes and backslashes, but nothing else.
pub fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut letters = text.chars();
    while let Some(letter) = letters.next() {
        match (letter, quote) {
            ('\\', _) => {
                let next = letters.next().unwrap_or('\\');
                let word = word.get_or_insert_default();
                match next {
                    'n' => word.push('\n'),
                    't' => word.push('\t'),
                    's' => word.push(' '),
                    '\\' | '"' | '\'' => word.push(next),
                    _ => word.extend(['\\', next]),
                }
            }
            (letter, Some(own)) if letter == own => quote = None,
            ('"' | '\'', None) => {
                quote = Some(letter);
                word.get_or_insert_default();
            }
            (letter, None) if letter.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(letter),
        }
    }
    words.extend(word);
    words
}

/// A time such as `5`, `5s`, `1min 30s`, or `infinity`.
pub fn time(text: &str) -> Option<Duration> {
    if text == "infinity" {
        return Some(Duration::from_secs(u32::MAX.into()));
    }
    let mut total = 0.0;
    let mut rest = text.trim();
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let end = rest
            .find(|letter: char| !letter.is_ascii_digit() && letter != '.')
            .unwrap_or(rest.len());
        let number: f64 = rest[..end].parse().ok()?;
        rest = rest[end..].trim_start();
        let end = rest
            .find(|letter: char| !letter.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        total += number
            * match &rest[..end] {
                "us" | "usec" => 1e-6,
                "ms" | "msec" => 1e-3,
                "" | "s" | "sec" | "second" | "seconds" => 1.0,
                "m" | "min" | "minute" | "minutes" => 60.0,
                "h" | "hr" | "hour" | "hours" => 3600.0,
                "d" | "day" | "days" => 86400.0,
                "w" | "week" | "weeks" => 604_800.0,
                _ => return None,
            };
        rest = rest[end..].trim_start();
    }
    Duration::try_from_secs_f64(total).ok()
}

/// A size such as `512M`, or a part of something such as `20%`. Nothing stands for no limit.
fn limit(text: &str, all: impl Fn() -> Option<u64>) -> Option<Option<u64>> {
    if text == "infinity" {
        return Some(None);
    }
    if let Some(part) = text.strip_suffix('%') {
        let part: f64 = part
            .parse()
            .ok()
            .filter(|part| (0.0..=100.0).contains(part))?;
        return Some(Some((all()? as f64 * part / 100.0) as u64));
    }
    let end = text.find(|letter: char| !letter.is_ascii_digit() && letter != '.');
    let (number, unit) = text.split_at(end.unwrap_or(text.len()));
    let unit: u64 = match unit {
        "" | "B" => 1,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        "T" => 1 << 40,
        _ => return None,
    };
    let number: f64 = number.parse().ok()?;
    Some(Some((number * unit as f64) as u64))
}

fn all_memory() -> Option<u64> {
    let numbers = ristux_programs::processes::numbers_in("/proc/meminfo").ok()?;
    numbers.get("MemTotal").map(|size| size * 1024)
}

/// Processors such as `0-3 5`, as bits.
fn processors(text: &str) -> Option<u64> {
    let mut found = 0;
    let words = text.split(|letter: char| letter == ',' || letter.is_whitespace());
    for word in words.filter(|word| !word.is_empty()) {
        let (first, last) = word.split_once('-').unwrap_or((word, word));
        let (first, last): (u32, u32) = (first.parse().ok()?, last.parse().ok()?);
        if first > last || last > 63 {
            return None;
        }
        (first..=last).for_each(|cpu| found |= 1 << cpu);
    }
    (found != 0).then_some(found)
}

fn truth(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" | "1" => Some(true),
        "no" | "false" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// The whole name, where `.service` can be left out. A link with another name stands for the
/// unit that it leads to.
pub fn whole_name(name: &str) -> String {
    let name = with_kind(name);
    let target = find(&name).and_then(|(path, _)| fs::read_link(path).ok());
    let target = target
        .as_deref()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str());
    match target.filter(|target| !name.contains('@') && is_name(target) && find(target).is_some()) {
        Some(target) => target.to_owned(),
        None => name,
    }
}

fn with_kind(name: &str) -> String {
    const KINDS: [&str; 6] = [
        ".service", ".target", ".socket", ".timer", ".mount", ".path",
    ];
    match KINDS.iter().any(|kind| name.ends_with(kind)) {
        true => name.to_owned(),
        false => format!("{name}.service"),
    }
}

/// Whether this can be the name of one. It becomes a part of paths.
pub fn is_name(name: &str) -> bool {
    let is_fine = |letter: char| letter.is_ascii_alphanumeric() || "@._-:\\".contains(letter);
    !name.is_empty() && name.len() < 200 && name.chars().all(is_fine) && !name.starts_with('.')
}

/// The file of a unit, and the part after the `@` if it comes from a template.
pub fn find(name: &str) -> Option<(PathBuf, String)> {
    if !is_name(name) {
        return None;
    }
    let in_places = |name: &str| {
        let paths = PLACES.iter().map(|place| Path::new(place).join(name));
        paths.into_iter().find(|path| path.exists())
    };
    let instance = name
        .split_once('@')
        .and_then(|(before, rest)| Some((before, rest.rsplit_once('.')?)));
    let part = instance.map_or("", |(_, (part, _))| part).to_owned();
    in_places(name)
        .map(|path| (path, part.clone()))
        .or_else(|| {
            let (before, (part, kind)) = instance.filter(|(_, (part, _))| !part.is_empty())?;
            Some((in_places(&format!("{before}@.{kind}"))?, part.to_owned()))
        })
}

/// The changes to a unit that are in files of their own.
fn additions(name: &str) -> Vec<PathBuf> {
    let mut found = BTreeMap::new();
    // The first place wins if two have the same name.
    for place in PLACES.iter().rev() {
        let entries = fs::read_dir(Path::new(place).join(format!("{name}.d")));
        for entry in entries.into_iter().flatten().flatten() {
            if entry.path().extension().is_some_and(|kind| kind == "conf") {
                found.insert(entry.file_name(), entry.path());
            }
        }
    }
    found.into_values().collect()
}

/// All that somebody could start.
pub fn all_names() -> Vec<String> {
    let mut names: Vec<_> = PLACES
        .iter()
        .filter_map(|place| fs::read_dir(place).ok())
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_known_kind(name))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The kinds of units that do something here.
fn is_known_kind(name: &str) -> bool {
    name.ends_with(".service") || name.ends_with(".timer")
}

/// Where the link to a unit is that starts with the system.
pub fn wanted_place(name: &str) -> &'static str {
    WANTED[usize::from(name.ends_with(".timer"))]
}

/// Those that start with the system.
pub fn enabled() -> Vec<String> {
    let mut names: Vec<_> = PLACES
        .iter()
        .flat_map(|place| WANTED.map(|wanted| Path::new(place).join(wanted)))
        .filter_map(|place| fs::read_dir(place).ok())
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_known_kind(name) && is_name(name))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// `enabled`, `disabled`, `static`, or `masked`.
pub fn file_state(name: &str) -> Option<&'static str> {
    file_state_among(name, &enabled())
}

/// The same for somebody who knows what starts with the system.
pub fn file_state_among(name: &str, enabled: &[String]) -> Option<&'static str> {
    let (path, _) = find(name)?;
    if fs::read_link(&path).is_ok_and(|target| target == Path::new("/dev/null")) {
        return Some("masked");
    }
    if enabled.iter().any(|enabled| enabled == name) {
        return Some("enabled");
    }
    let unit = Unit::load(name).ok()?;
    let has_place = !unit.wanted_by.is_empty() || !unit.aliases.is_empty();
    Some(if has_place { "disabled" } else { "static" })
}

/// Adds to a list, which an empty value clears.
fn add<T>(
    list: &mut Vec<T>,
    value: &str,
    read: impl Fn() -> Result<T, String>,
) -> Result<(), String> {
    match value {
        "" => list.clear(),
        _ => list.push(read()?),
    }
    Ok(())
}

fn span_of(text: &str) -> Option<u64> {
    time(text).map(|time| time.as_secs())
}

impl Unit {
    pub fn load(name: &str) -> Result<Self, String> {
        let (path, instance) = find(name).ok_or_else(|| format!("Unit {name} not found."))?;
        if fs::read_link(&path).is_ok_and(|target| target == Path::new("/dev/null")) {
            return Err(format!("Unit {name} is masked."));
        }
        let mut unit = Self {
            name: name.to_owned(),
            path: path.clone(),
            output: "journal".into(),
            errors: "inherit".into(),
            restart_pause: Duration::from_millis(100),
            signal: libc::SIGTERM,
            most_starts: 5,
            starts_within: Duration::from_secs(10),
            ..Self::default()
        };
        for file in [path].into_iter().chain(additions(name)) {
            let text = fs::read_to_string(&file);
            let text = text.map_err(|err| {
                format!("{}: {}", file.display(), ristux_programs::describe(&err))
            })?;
            unit.read(&text, &instance);
            unit.files.push(file);
        }
        if unit.description.is_empty() {
            unit.description = unit.name.clone();
        }
        Ok(unit)
    }

    /// How long it may take to end. When the computer is turned off, somebody waits for that.
    pub fn stop_time(&self, is_last: bool) -> Duration {
        /// The same for those that do not say how much they need.
        const LAST: Duration = Duration::from_secs(10);
        match is_last {
            true => self.stop_time.unwrap_or(LAST).min(STOP_TIME),
            false => self.stop_time.unwrap_or(STOP_TIME),
        }
    }

    /// Takes the settings of a file. Later ones replace earlier ones, or are added to lists.
    fn read(&mut self, text: &str, instance: &str) {
        // A backslash at the end goes on in the next line.
        let text = text.replace("\\\r\n", " ").replace("\\\n", " ");
        let mut section = String::new();
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
            {
                section = name.to_owned();
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                self.problems
                    .push(format!("this line makes no sense: {line}"));
                continue;
            };
            let (key, value) = (key.trim(), self.fill_in(value.trim(), instance));
            if let Err(problem) = self.set(&section, key, &value) {
                self.problems.push(problem);
            }
        }
    }

    /// Replaces `%i` and others.
    fn fill_in(&self, value: &str, instance: &str) -> String {
        let mut result = String::new();
        let mut letters = value.chars();
        let stem = self
            .name
            .rsplit_once('.')
            .map_or(&*self.name, |(stem, _)| stem);
        while let Some(letter) = letters.next() {
            if letter != '%' {
                result.push(letter);
                continue;
            }
            match letters.next() {
                Some('i' | 'I') => result += instance,
                Some('n') => result += &self.name,
                Some('N') => result += stem,
                Some('p') => result += stem.split('@').next().unwrap_or_default(),
                Some('t') => result += "/run",
                Some('S') => result += "/var/lib",
                Some('L') => result += "/var/log",
                Some('H') => {
                    result += fs::read_to_string("/proc/sys/kernel/hostname")
                        .unwrap_or_default()
                        .trim()
                }
                Some('%') => result.push('%'),
                Some(other) => result.extend(['%', other]),
                None => result.push('%'),
            }
        }
        result
    }

    fn set(&mut self, section: &str, key: &str, value: &str) -> Result<(), String> {
        let wrong = || format!("{key}: '{value}' is not known");
        let list = |own: &mut Vec<String>| match value {
            "" => own.clear(),
            _ => own.extend(value.split_whitespace().map(str::to_owned)),
        };
        let lines = |own: &mut Vec<Line>| {
            if value.is_empty() {
                own.clear();
                return Ok(());
            }
            let mut may_fail = false;
            let mut rest = value;
            while let Some(sign @ ('-' | '@' | '+' | '!' | ':')) = rest.chars().next() {
                may_fail |= sign == '-';
                rest = &rest[1..];
            }
            // Several commands can be in one line.
            for words in words(rest).split(|word| word == ";") {
                if words.is_empty() {
                    return Err(format!("{key} has no command"));
                }
                own.push(Line {
                    words: words.to_vec(),
                    may_fail,
                });
            }
            Ok(())
        };
        let text = || Some(value.to_owned()).filter(|value| !value.is_empty());
        let span = || time(value).ok_or_else(wrong);
        let numbers = || {
            value
                .split_whitespace()
                .filter_map(|word| word.parse::<i32>().ok())
        };
        match (section, key) {
            ("Unit", "Description") => self.description = value.to_owned(),
            ("Unit", "After") => list(&mut self.after),
            ("Unit", "Before") => list(&mut self.before),
            ("Unit", "Wants") => list(&mut self.wants),
            ("Unit", "Requires" | "BindsTo" | "Requisite") => list(&mut self.requires),
            ("Unit", "ConditionPathExists" | "AssertPathExists") => match value {
                "" => self.conditions.clear(),
                _ => self.conditions.push(value.to_owned()),
            },
            ("Unit", "ConditionKernelCommandLine") => match value {
                "" => self.boot_conditions.clear(),
                _ => self.boot_conditions.push(value.to_owned()),
            },
            ("Unit", "PartOf") => list(&mut self.part_of),
            ("Unit" | "Service", "StartLimitBurst") => {
                self.most_starts = value.parse().map_err(|_| wrong())?
            }
            ("Unit" | "Service", "StartLimitIntervalSec" | "StartLimitInterval") => {
                self.starts_within = span()?
            }
            ("Unit", "Documentation" | "DefaultDependencies" | "Conflicts") => {}
            ("Service", "Type") => {
                self.kind = match value {
                    "simple" | "exec" | "idle" => Kind::Simple,
                    "oneshot" => Kind::Once,
                    "notify" | "notify-reload" => {
                        self.kind = Kind::Simple;
                        return Err("Type=notify is treated like 'exec'".into());
                    }
                    "forking" => {
                        return Err(
                            "Type=forking is not supported: the program has to stay in front"
                                .into(),
                        );
                    }
                    _ => return Err(wrong()),
                }
            }
            ("Service", "ExecStart") => lines(&mut self.start)?,
            ("Service", "ExecStartPre" | "ExecCondition") => lines(&mut self.before_start)?,
            ("Service", "ExecStartPost") => lines(&mut self.after_start)?,
            ("Service", "ExecReload") => lines(&mut self.reload)?,
            ("Service", "ExecStop") => lines(&mut self.stop)?,
            ("Service", "ExecStopPost") => lines(&mut self.after_stop)?,
            ("Service", "Restart") => {
                self.restart = match value {
                    "no" => Restart::No,
                    "always" => Restart::Always,
                    "on-success" => Restart::OnSuccess,
                    "on-failure" => Restart::OnFailure,
                    "on-abnormal" | "on-abort" | "on-watchdog" => Restart::OnAbnormal,
                    _ => return Err(wrong()),
                }
            }
            ("Service", "RestartSec") => self.restart_pause = span()?,
            ("Service", "TimeoutStartSec") => self.start_time = Some(span()?),
            ("Service", "TimeoutStopSec") => self.stop_time = Some(span()?),
            ("Service", "TimeoutSec") => {
                (self.start_time, self.stop_time) = (Some(span()?), Some(span()?))
            }
            ("Service", "KillMode") => {
                self.kill = match value {
                    "control-group" => Kill::All,
                    "process" => Kill::Main,
                    "mixed" => Kill::Mixed,
                    "none" => Kill::Nothing,
                    _ => return Err(wrong()),
                }
            }
            ("Service", "KillSignal") => {
                let name = value.strip_prefix("SIG").unwrap_or(value);
                self.signal = ristux_programs::signals::number(name).ok_or_else(wrong)?;
            }
            ("Service", "User") => self.user = text(),
            ("Service", "Group") => self.group = text(),
            ("Service", "WorkingDirectory") => self.directory = text(),
            ("Service", "RuntimeDirectory") => list(&mut self.runtime_directories),
            ("Service", "StateDirectory") => list(&mut self.state_directories),
            ("Service", "Environment") => {
                if value.is_empty() {
                    self.environment.clear();
                }
                for word in words(value) {
                    let (name, value) = word.split_once('=').ok_or_else(wrong)?;
                    self.environment.push((name.to_owned(), value.to_owned()));
                }
            }
            ("Service", "EnvironmentFile") => match value {
                "" => self.environment_files.clear(),
                _ => self.environment_files.push(value.to_owned()),
            },
            ("Service", "StandardOutput") => self.output = value.to_owned(),
            ("Service", "StandardError") => self.errors = value.to_owned(),
            ("Service", "RemainAfterExit") => self.stays = truth(value).ok_or_else(wrong)?,
            ("Service", "SuccessExitStatus") => self.fine_statuses.extend(numbers()),
            ("Service", "RestartPreventExitStatus") => self.last_statuses.extend(numbers()),
            ("Service", "UMask") => {
                self.mask = Some(u32::from_str_radix(value, 8).map_err(|_| wrong())?)
            }
            ("Service", "Nice") => {
                let nice = value.parse().ok().filter(|nice| (-20..=19).contains(nice));
                self.nice = Some(nice.ok_or_else(wrong)?);
            }
            ("Service", "MemoryMax" | "MemoryLimit") => {
                self.most_memory = limit(value, all_memory).ok_or_else(wrong)?
            }
            ("Service", "TasksMax") => {
                /// So many processes can exist, by the numbers of Linux.
                const ALL: u64 = 32768;
                self.most_tasks = limit(value, || Some(ALL)).ok_or_else(wrong)?
            }
            ("Service", "AllowedCPUs" | "CPUAffinity") => {
                self.cpus = match value {
                    "" => None,
                    _ => Some(processors(value).ok_or_else(wrong)?),
                }
            }
            (
                "Service",
                "LimitCPU" | "LimitFSIZE" | "LimitDATA" | "LimitSTACK" | "LimitCORE"
                | "LimitNOFILE" | "LimitAS" | "LimitNPROC" | "LimitMEMLOCK",
            ) => {
                let what = match key {
                    "LimitCPU" => libc::RLIMIT_CPU,
                    "LimitFSIZE" => libc::RLIMIT_FSIZE,
                    "LimitDATA" => libc::RLIMIT_DATA,
                    "LimitSTACK" => libc::RLIMIT_STACK,
                    "LimitCORE" => libc::RLIMIT_CORE,
                    "LimitNOFILE" => libc::RLIMIT_NOFILE,
                    "LimitAS" => libc::RLIMIT_AS,
                    "LimitNPROC" => libc::RLIMIT_NPROC,
                    _ => libc::RLIMIT_MEMLOCK,
                } as i32;
                // The first one of two is only what programs begin with.
                let value = value.rsplit(':').next().unwrap_or_default();
                let most = match key {
                    "LimitCPU" if value != "infinity" => Some(span_of(value).ok_or_else(wrong)?),
                    _ => limit(value, || None).ok_or_else(wrong)?,
                };
                self.limits.retain(|(own, _)| *own != what);
                self.limits.push((what, most));
            }
            ("Service", "SyslogIdentifier" | "StandardInput" | "PIDFile") => {}
            ("Timer", "OnBootSec" | "OnStartupSec") => {
                add(&mut self.timer.after_boot, value, span)?
            }
            ("Timer", "OnActiveSec") => add(&mut self.timer.after_begin, value, span)?,
            ("Timer", "OnUnitActiveSec") => add(&mut self.timer.after_start, value, span)?,
            ("Timer", "OnUnitInactiveSec") => add(&mut self.timer.after_end, value, span)?,
            ("Timer", "OnCalendar") => add(&mut self.timer.dates, value, || {
                Calendar::read(value).ok_or_else(wrong)
            })?,
            ("Timer", "Persistent") => self.timer.is_persistent = truth(value).ok_or_else(wrong)?,
            ("Timer", "RandomizedDelaySec") => self.timer.delay = span()?,
            ("Timer", "Unit") => self.timer.target = text().map(|name| with_kind(&name)),
            // Timers are always exact here, which costs nothing.
            ("Timer", "AccuracySec" | "RemainAfterElapse") => {}
            ("Install", "WantedBy" | "RequiredBy") => list(&mut self.wanted_by),
            ("Install", "Alias") => list(&mut self.aliases),
            ("Install", _) => {}
            (section, _) if section.starts_with("X-") => {}
            // What limits a program must not be left out without a word.
            _ => {
                return Err(format!(
                    "{key} in [{section}] is not supported, and has no effect"
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Unit {
        let mut unit = Unit {
            name: "web@one.service".into(),
            ..Unit::default()
        };
        unit.read(text, "one");
        unit
    }

    #[test]
    fn descriptions_are_read() {
        let unit = read(
            "# comment\n[Unit]\nDescription=A server for %i\nAfter=network.target a.service\n\n\
             [Service]\nType=oneshot\nExecStart=-/bin/web --name \"%i two\" \\\n  -x\n\
             Environment=A=1 \"B=2 3\"\nRestart=on-failure\nRestartSec=1min 500ms\nKillSignal=SIGINT\n\
             ExecStartPre=/bin/true ; /bin/echo 'a;b'\nProtectSystem=strict\n[Install]\nWantedBy=multi-user.target\n",
        );
        assert_eq!(unit.description, "A server for one");
        assert_eq!(unit.after, ["network.target", "a.service"]);
        assert_eq!(unit.start[0].words, ["/bin/web", "--name", "one two", "-x"]);
        assert!(unit.start[0].may_fail && unit.kind == Kind::Once);
        assert_eq!(unit.before_start[1].words, ["/bin/echo", "a;b"]);
        assert_eq!(unit.environment[1], ("B".into(), "2 3".into()));
        assert_eq!(unit.restart_pause, Duration::from_millis(60_500));
        assert_eq!(unit.signal, libc::SIGINT);
        assert_eq!(unit.wanted_by, ["multi-user.target"]);
        assert_eq!(
            unit.problems,
            ["ProtectSystem in [Service] is not supported, and has no effect"]
        );
    }

    #[test]
    fn lists_can_be_replaced() {
        let unit = read("[Service]\nExecStart=/bin/a\nExecStart=\nExecStart=/bin/b\nType=forking");
        assert_eq!(unit.start.len(), 1);
        assert_eq!(unit.start[0].words, ["/bin/b"]);
        assert_eq!(unit.problems.len(), 1);
    }

    #[test]
    fn limits_are_read() {
        let unit = read(
            "[Service]\nMemoryMax=1.5G\nTasksMax=10%\nAllowedCPUs=0-2,5 7\nNice=-5\n\
             LimitNOFILE=1024:65536\nLimitCORE=infinity\nLimitCPU=1min\n",
        );
        assert_eq!(unit.most_memory, Some(3 << 29));
        assert_eq!(
            (unit.most_tasks, unit.cpus),
            (Some(3276), Some(0b1010_0111))
        );
        let expected = [
            (libc::RLIMIT_NOFILE as i32, Some(65536)),
            (libc::RLIMIT_CORE as i32, None),
            (libc::RLIMIT_CPU as i32, Some(60)),
        ];
        assert_eq!((unit.nice, &unit.limits[..]), (Some(-5), &expected[..]));
        assert!(unit.problems.is_empty(), "{:?}", unit.problems);
        let unit = read("[Service]\nMemoryMax=infinity\nTasksMax=many\nAllowedCPUs=3-1\nNice=20");
        assert_eq!((unit.most_memory, unit.problems.len()), (None, 3));
        assert_eq!(unit.stop_time(false), Duration::from_secs(90));
        assert_eq!(unit.stop_time(true), Duration::from_secs(10));
    }

    #[test]
    fn timers_are_read() {
        let unit = read(
            "[Timer]\nOnBootSec=2min\nOnUnitActiveSec=1h\nOnUnitActiveSec=\nOnUnitActiveSec=1d\n\
             OnCalendar=Mon 8:00\nOnCalendar=sometimes\nPersistent=yes\nUnit=other\n",
        );
        let timer = &unit.timer;
        assert_eq!(timer.after_boot, [Duration::from_secs(120)]);
        assert_eq!(timer.after_start, [Duration::from_secs(86400)]);
        assert!(timer.is_persistent && timer.dates.len() == 1);
        assert_eq!(timer.target.as_deref(), Some("other.service"));
        assert_eq!(unit.problems, ["OnCalendar: 'sometimes' is not known"]);
        assert_eq!(wanted_place("a.timer"), "timers.target.wants");
    }

    #[test]
    fn names_and_times() {
        assert_eq!(whole_name("ssh"), "ssh.service");
        assert_eq!(whole_name("multi-user.target"), "multi-user.target");
        assert!(is_name("a@b.service") && !is_name("../a.service") && !is_name(".a"));
        assert_eq!(time("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(time("5"), Some(Duration::from_secs(5)));
        assert_eq!((time("5x"), time("")), (None, None));
    }
}
