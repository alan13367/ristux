//! What `ps` can show about a process.

use std::{cmp::Ordering, collections::HashMap, fs};

use ristux_programs::{
    dates,
    processes::{self, Names, Process, TICKS},
};

const PAGE: u64 = 4096;

pub struct Column {
    pub title: &'static str,
    pub width: usize,
    pub is_right: bool,
    pub value: Value,
}

/// How to order by a column.
#[derive(Debug, PartialEq, PartialOrd)]
pub enum Key {
    Number(f64),
    Text(String),
}

impl Key {
    pub fn compare(&self, other: &Self) -> Ordering {
        self.partial_cmp(other).unwrap_or(Ordering::Equal)
    }
}

type Value = fn(&Process, &System) -> (String, Key);

pub struct System {
    pub users: Names,
    pub groups: Names,
    /// In KiB.
    memory: u64,
    uptime: f64,
    boot: i64,
    now: i64,
    pub adds_children: bool,
    pub shows_environment: bool,
    /// Whether to show the name of the program instead of its arguments.
    pub only_names: bool,
}

impl System {
    pub fn new() -> Self {
        let memory = processes::numbers_in("/proc/meminfo").unwrap_or_default();
        Self {
            users: Names::users(),
            groups: Names::groups(),
            memory: memory.get("MemTotal").copied().unwrap_or(0).max(1),
            uptime: processes::uptime(),
            boot: processes::boot_time(),
            now: dates::now(),
            adds_children: false,
            shows_environment: false,
            only_names: false,
        }
    }

    fn elapsed(&self, process: &Process) -> f64 {
        (self.uptime - process.started as f64 / TICKS as f64).max(0.0)
    }

    fn ticks(&self, process: &Process) -> u64 {
        match self.adds_children {
            true => process.ticks() + process.children_ticks,
            false => process.ticks(),
        }
    }

    /// The part of a CPU that it used since it began, in percent.
    fn cpu_use(&self, process: &Process) -> f64 {
        let elapsed = self.elapsed(process);
        match elapsed > 0.0 {
            true => self.ticks(process) as f64 / TICKS as f64 / elapsed * 100.0,
            false => 0.0,
        }
    }

    fn started(&self, process: &Process) -> i64 {
        self.boot + (process.started / TICKS) as i64
    }

    fn date(&self, format: &str, time: i64) -> String {
        let parts = dates::parts(time, false);
        String::from_utf8_lossy(&dates::format(format.as_bytes(), time, &parts)).into_owned()
    }
}

fn number(value: impl Into<i128>) -> (String, Key) {
    let value = value.into();
    (value.to_string(), Key::Number(value as f64))
}

fn text(value: impl Into<String>) -> (String, Key) {
    let value = value.into();
    (value.clone(), Key::Text(value))
}

/// Control characters would change the terminal.
fn cleaned(text: &str) -> String {
    let clean = |letter: char| if letter.is_control() { '?' } else { letter };
    text.chars().map(clean).collect()
}

fn name(process: &Process) -> String {
    let end = if process.state == 'Z' {
        " <defunct>"
    } else {
        ""
    };
    cleaned(&process.name) + end
}

fn command(process: &Process, system: &System) -> (String, Key) {
    if system.only_names {
        return text(name(process));
    }
    let end = if process.state == 'Z' {
        " <defunct>"
    } else {
        ""
    };
    let mut line = cleaned(&process.command_line()) + end;
    if system.shows_environment
        && let Ok(environment) = fs::read(format!("/proc/{}/environ", process.pid))
    {
        let environment = String::from_utf8_lossy(&environment).replace('\0', " ");
        line = format!("{line} {}", cleaned(environment.trim_end()));
    }
    text(line)
}

fn state(process: &Process) -> String {
    let mut state = String::from(process.state);
    match process.nice {
        ..0 => state.push('<'),
        0 => {}
        _ => state.push('N'),
    }
    if process.pid == process.session {
        state.push('s');
    }
    if process.threads > 1 {
        state.push('l');
    }
    if process.foreground == process.group {
        state.push('+');
    }
    state
}

fn terminal(process: &Process, _: &System) -> (String, Key) {
    text(processes::terminal_name(process.terminal).unwrap_or_else(|| "?".into()))
}

/// `days-hours:minutes:seconds`, without the hours if they are not needed and may be left out.
fn duration(seconds: u64, needs_hours: bool) -> String {
    let (days, hours) = (seconds / 86400, seconds / 3600 % 24);
    let rest = format!("{:02}:{:02}", seconds / 60 % 60, seconds % 60);
    match (days, hours) {
        (0, 0) if !needs_hours => rest,
        (0, _) => format!("{hours:02}:{rest}"),
        _ => format!("{days}-{hours:02}:{rest}"),
    }
}

fn percent(value: f64) -> String {
    match value {
        99.95.. => format!("{value:.0}"),
        _ => format!("{value:.1}"),
    }
}

fn policy(process: &Process, _: &System) -> (String, Key) {
    text(match process.policy {
        0 => "TS",
        1 => "FF",
        2 => "RR",
        3 => "B",
        5 => "IDL",
        _ => "?",
    })
}

const NONE: Value = |_, _| text("-");
const TIME: Value = |process, system| {
    let seconds = system.ticks(process) / TICKS;
    (duration(seconds, true), Key::Number(seconds as f64))
};
const PRIORITY: Value = |process, _| number(process.priority);
const RESIDENT: Value = |process, _| number(process.resident);
const SIZE: Value = |process, _| number(process.size / 1024);
const PAGES: Value = |process, _| number(process.size / PAGE);
const STATE: Value = |process, _| text(process.state);
const GROUP: Value = |process, _| number(process.group);
const SESSION: Value = |process, _| number(process.session);
const PID: Value = |process, _| number(process.pid);
const USER: Value = |process, system| text(system.users.name(process.users[1]));
const REAL_USER: Value = |process, system| text(system.users.name(process.users[0]));
const EFFECTIVE_GROUP: Value = |process, system| text(system.groups.name(process.groups[1]));
const CPU: Value = |process, system| {
    let part = system.cpu_use(process);
    (percent(part), Key::Number(part))
};

/// The column with a name.
pub fn find(wanted: &str) -> Option<Column> {
    let right = |title, width, value| Column {
        title,
        width,
        is_right: true,
        value,
    };
    let left = |title, width, value| Column {
        title,
        width,
        is_right: false,
        value,
    };
    Some(match wanted {
        "%cpu" | "pcpu" => right("%CPU", 4, CPU),
        "%mem" | "pmem" => right("%MEM", 4, |process, system| {
            let part = process.resident as f64 / system.memory as f64 * 100.0;
            let shown = (part * 10.0).floor() / 10.0;
            (format!("{:.1}", shown.min(99.9)), Key::Number(part))
        }),
        "args" | "command" => left("COMMAND", 27, command),
        "cmd" => left("CMD", 27, command),
        "comm" | "ucomm" => left("COMMAND", 15, |process, _| text(name(process))),
        "ucmd" => left("CMD", 15, |process, _| text(name(process))),
        "fname" => left("COMMAND", 8, |process, _| text(&process.name[..])),
        "exe" => left("EXE", 27, |process, _| {
            let path = fs::read_link(format!("/proc/{}/exe", process.pid));
            text(path.map_or("-".into(), |path| path.to_string_lossy().into_owned()))
        }),
        "pid" => right("PID", 7, PID),
        "tgid" => right("TGID", 7, PID),
        "tid" => right("TID", 7, PID),
        "lwp" => right("LWP", 7, PID),
        "spid" => right("SPID", 7, PID),
        "ppid" => right("PPID", 7, |process, _| number(process.parent)),
        "pgid" => right("PGID", 7, GROUP),
        "pgrp" => right("PGRP", 7, GROUP),
        "sid" => right("SID", 7, SESSION),
        "sess" | "session" => right("SESS", 7, SESSION),
        "tpgid" => right("TPGID", 7, |process, _| number(process.foreground)),
        "uid" | "euid" => {
            let title = if wanted == "uid" { "UID" } else { "EUID" };
            right(title, 5, |process, _| number(process.users[1]))
        }
        "ruid" => right("RUID", 5, |process, _| number(process.users[0])),
        "suid" | "svuid" => {
            let title = if wanted == "suid" { "SUID" } else { "SVUID" };
            right(title, 5, |process, _| number(process.users[2]))
        }
        "fsuid" | "fuid" => right("FSUID", 5, |process, _| number(process.users[3])),
        "gid" | "egid" => {
            let title = if wanted == "gid" { "GID" } else { "EGID" };
            right(title, 5, |process, _| number(process.groups[1]))
        }
        "rgid" => right("RGID", 5, |process, _| number(process.groups[0])),
        "sgid" | "svgid" => {
            let title = if wanted == "sgid" { "SGID" } else { "SVGID" };
            right(title, 5, |process, _| number(process.groups[2]))
        }
        "user" | "uname" => left("USER", 8, USER),
        "euser" => left("EUSER", 8, USER),
        "ruser" => left("RUSER", 8, REAL_USER),
        // Its title in `-f`.
        "UID" => left("UID", 8, USER),
        "group" => left("GROUP", 8, EFFECTIVE_GROUP),
        "egroup" => left("EGROUP", 8, EFFECTIVE_GROUP),
        "rgroup" => left("RGROUP", 8, |process, system| {
            text(system.groups.name(process.groups[0]))
        }),
        "tty" | "tt" => left("TT", 8, terminal),
        "tname" | "longtname" | "tty8" => left("TTY", 8, terminal),
        "stat" => left("STAT", 4, |process, _| text(state(process))),
        "s" | "state" => left("S", 1, STATE),
        "f" | "flag" | "flags" => right("F", 1, |process, _| number(process.flags >> 6 & 7)),
        "c" => right("C", 2, |process, system| {
            let part = system.cpu_use(process) as u64;
            number(part.min(99))
        }),
        "cp" => right("CP", 3, |process, system| {
            number((system.cpu_use(process) * 10.0) as u64)
        }),
        "util" => right("C", 2, |process, system| {
            number(system.cpu_use(process).min(99.0) as u64)
        }),
        "ni" | "nice" => right("NI", 3, |process, _| match process.policy {
            1 | 2 => text("-"),
            _ => number(process.nice),
        }),
        "pri" => right("PRI", 3, |process, _| number(19 - (process.priority - 20))),
        "opri" => right("PRI", 3, |process, _| number(process.priority + 60)),
        "priority" | "intpri" => right("PRI", 3, PRIORITY),
        "rtprio" => right("RTPRIO", 6, |process, _| match process.real_time_priority {
            0 => text("-"),
            priority => number(priority),
        }),
        "class" | "cls" => left("CLS", 3, policy),
        "policy" => left("POL", 3, policy),
        "sched" => right("SCH", 3, |process, _| number(process.policy)),
        "psr" | "cpuid" => {
            let title = if wanted == "psr" { "PSR" } else { "CPUID" };
            right(title, title.len(), |process, _| number(process.cpu))
        }
        "nlwp" => right("NLWP", 4, |process, _| number(process.threads)),
        "thcount" => right("THCNT", 5, |process, _| number(process.threads)),
        "rss" | "rssize" | "rsz" => {
            let title = if wanted == "rss" || wanted == "rssize" {
                "RSS"
            } else {
                "RSZ"
            };
            right(title, 5, RESIDENT)
        }
        "vsz" | "vsize" => right("VSZ", 6, SIZE),
        "size" => right("SIZE", 5, SIZE),
        "sz" => right("SZ", 5, PAGES),
        "addr_sz" => Column {
            title: "ADDR SZ",
            width: 7,
            is_right: true,
            value: |process, _| {
                let pages = process.size / PAGE;
                (format!("- {pages:>5}"), Key::Number(pages as f64))
            },
        },
        "maj_flt" | "majflt" | "pagein" => {
            right("MAJFLT", 6, |process, _| number(process.major_faults))
        }
        "min_flt" | "minflt" => right("MINFLT", 6, |process, _| number(process.minor_faults)),
        "trs" => right("TRS", 4, |_, _| number(0)),
        "drs" => right("DRS", 5, SIZE),
        "time" | "cputime" => right("TIME", 8, TIME),
        "times" | "cputimes" => right("TIME", 8, |process, system| {
            number(system.ticks(process) / TICKS)
        }),
        "bsdtime" => right("TIME", 6, |process, system| {
            let seconds = system.ticks(process) / TICKS;
            let shown = format!("{}:{:02}", seconds / 60, seconds % 60);
            (shown, Key::Number(seconds as f64))
        }),
        "etime" => right("ELAPSED", 11, |process, system| {
            let seconds = system.elapsed(process);
            (duration(seconds as u64, false), Key::Number(seconds))
        }),
        "etimes" => right("ELAPSED", 7, |process, system| {
            number(system.elapsed(process) as u64)
        }),
        "start_time" | "stime" => {
            let title = if wanted == "stime" { "STIME" } else { "START" };
            right(title, 5, |process, system| {
                let start = system.started(process);
                let day = |time| system.date("%Y %j", time);
                let format = if day(start) == day(system.now) {
                    "%H:%M"
                } else if day(start)[..4] == day(system.now)[..4] {
                    "%b%d"
                } else {
                    "%Y"
                };
                (
                    system.date(format, start),
                    Key::Number(process.started as f64),
                )
            })
        }
        "start" => right("STARTED", 8, |process, system| {
            let start = system.started(process);
            let is_recent = system.now - start < 86400;
            let format = if is_recent { "%H:%M:%S" } else { "  %b %d" };
            (
                system.date(format, start),
                Key::Number(process.started as f64),
            )
        }),
        "bsdstart" => right("START", 6, |process, system| {
            let start = system.started(process);
            let is_recent = system.now - start < 86400;
            let format = if is_recent { " %H:%M" } else { "%b %d" };
            (
                system.date(format, start),
                Key::Number(process.started as f64),
            )
        }),
        "lstart" => right("STARTED", 24, |process, system| {
            let start = system.started(process);
            let shown = system.date("%a %b %e %H:%M:%S %Y", start);
            (shown, Key::Number(process.started as f64))
        }),
        "wchan" => left("WCHAN", 6, NONE),
        "pending" | "sig" => signals("PENDING", 0),
        "blocked" | "sigmask" => signals("BLOCKED", 1),
        "ignored" | "sigignore" => signals("IGNORED", 2),
        "caught" | "sigcatch" => signals("CAUGHT", 3),
        "label" | "context" => left("LABEL", 31, NONE),
        "cgroup" => left("CGROUP", 27, |process, _| {
            let text_of = fs::read_to_string(format!("/proc/{}/cgroup", process.pid));
            text(text_of.unwrap_or_default().trim())
        }),
        _ => return None,
    })
}

fn signals(title: &'static str, which: usize) -> Column {
    const VALUES: [Value; 4] = [
        |process, _| text(&process.signals[0][..]),
        |process, _| text(&process.signals[1][..]),
        |process, _| text(&process.signals[2][..]),
        |process, _| text(&process.signals[3][..]),
    ];
    Column {
        title,
        width: 16,
        is_right: true,
        value: VALUES[which],
    }
}

/// Puts children after their parents, and says how deep they are and which of the levels
/// above have more to come.
///
/// In a drawn tree, what nobody else looks after stands beside the first process.
pub fn as_tree(found: Vec<Process>, is_drawn: bool) -> Vec<(Process, Vec<bool>)> {
    let known: Vec<i64> = found.iter().map(|process| process.pid).collect();
    let mut children: HashMap<i64, Vec<Process>> = HashMap::new();
    let mut waiting = Vec::new();
    for process in found {
        let has_parent = !(is_drawn && process.parent == 1) && known.contains(&process.parent);
        match has_parent && process.parent != process.pid {
            true => children.entry(process.parent).or_default().push(process),
            false => waiting.push((process, Vec::new())),
        }
    }
    waiting.reverse();
    let mut ordered = Vec::new();
    while let Some((process, levels)) = waiting.pop() {
        let own = children.remove(&process.pid).unwrap_or_default();
        let count = own.len();
        let own = own.into_iter().enumerate().map(|(index, child)| {
            let mut levels: Vec<bool> = levels.clone();
            levels.push(index + 1 < count);
            (child, levels)
        });
        let own: Vec<_> = own.collect();
        waiting.extend(own.into_iter().rev());
        ordered.push((process, levels));
    }
    ordered
}
