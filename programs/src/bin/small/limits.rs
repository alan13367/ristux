//! What processes may use: `taskset`, `chrt`, `ionice`, `prlimit`, and `renice`.

use std::{io, os::unix::process::CommandExt};

use ristux_programs::{
    args::Known,
    describe,
    processes::{self, Names},
};

use crate::{Outcome, command, options, shown};

/// As many as the masks of the kernel have.
const CPUS: usize = 1024;

/// Becomes another program.
fn become_command(words: &[Vec<u8>]) -> (u8, String) {
    let err = command(words).exec();
    let status = if err.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    };
    let name = words.first().map(|word| shown(word)).unwrap_or_default();
    (
        status,
        format!("failed to execute {name}: {}", describe(&err)),
    )
}

fn last_error() -> String {
    describe(&io::Error::last_os_error())
}

fn number(text: &[u8], what: &str) -> Result<i32, (u8, String)> {
    let text = shown(text);
    let parsed = text.trim().parse();
    parsed.map_err(|_| (1, format!("invalid {what} argument: '{text}'")))
}

/// The threads of a process, for `-a`.
fn threads(pid: i32, all: bool) -> Vec<i32> {
    if !all {
        return vec![pid];
    }
    let entries = std::fs::read_dir(format!("/proc/{pid}/task"));
    let names = entries.into_iter().flatten().flatten();
    let mut all: Vec<i32> = names
        .filter_map(|it| it.file_name().to_str()?.parse().ok())
        .collect();
    all.sort_unstable();
    if all.is_empty() { vec![pid] } else { all }
}

const TASKSET_HELP: &str = "\
Usage: taskset [OPTION]... MASK|LIST COMMAND [ARGUMENT]...
       taskset [OPTION]... -p [MASK|LIST] PID
Show or set on which CPUs a process may run.

  -a, --all-tasks  all threads of the process
  -c, --cpu-list   the CPUs are a list such as 0,2-3 instead of a mask such as 0xd
  -p, --pid        a process that runs already
";

const TASKSET: Known = Known {
    short: "acphV",
    long: &[
        ("all-tasks", 'a'),
        ("cpu-list", 'c'),
        ("pid", 'p'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: true,
};

fn parse_mask(text: &str) -> Option<Vec<usize>> {
    let digits = text.trim_start_matches("0x").replace(',', "");
    if digits.is_empty() {
        return None;
    }
    let mut cpus = Vec::new();
    for (index, digit) in digits.chars().rev().enumerate() {
        let digit = digit.to_digit(16)?;
        cpus.extend(
            (0..4)
                .filter(|bit| digit >> bit & 1 != 0)
                .map(|bit| index * 4 + bit),
        );
    }
    Some(cpus)
}

fn parse_list(text: &str) -> Option<Vec<usize>> {
    let mut cpus = Vec::new();
    for part in text.split(',') {
        let (range, step) = part.split_once(':').unwrap_or((part, "1"));
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        let (first, last): (usize, usize) = (first.parse().ok()?, last.parse().ok()?);
        let step = step.parse().ok().filter(|step| *step > 0)?;
        if last < first || last >= CPUS {
            return None;
        }
        cpus.extend((first..=last).step_by(step));
    }
    Some(cpus)
}

fn show_mask(cpus: &[usize]) -> String {
    let digits = cpus.iter().max().map_or(1, |last| last / 4 + 1);
    let digit = |index: usize| {
        let bits = (0..4).filter(|bit| cpus.contains(&(index * 4 + bit)));
        char::from_digit(bits.map(|bit| 1 << bit).sum(), 16).unwrap_or('0')
    };
    (0..digits).rev().map(digit).collect()
}

fn show_list(cpus: &[usize]) -> String {
    let mut parts = Vec::new();
    let mut at = 0;
    while at < cpus.len() {
        let mut end = at;
        while end + 1 < cpus.len() && cpus[end + 1] == cpus[end] + 1 {
            end += 1;
        }
        match end - at {
            0 => parts.push(cpus[at].to_string()),
            1 => parts.extend([cpus[at].to_string(), cpus[end].to_string()]),
            _ => parts.push(format!("{}-{}", cpus[at], cpus[end])),
        }
        at = end + 1;
    }
    parts.join(",")
}

fn affinity(pid: i32) -> Option<Vec<usize>> {
    let mut set = [0_u8; CPUS / 8];
    // SAFETY: The kernel writes at most the size that is given.
    let result = unsafe { libc::sched_getaffinity(pid, set.len(), set.as_mut_ptr().cast()) };
    let has = |cpu: &usize| set[cpu / 8] >> (cpu % 8) & 1 != 0;
    (result >= 0).then(|| (0..CPUS).filter(has).collect())
}

fn set_affinity(pid: i32, cpus: &[usize]) -> bool {
    let mut set = [0_u8; CPUS / 8];
    for cpu in cpus.iter().filter(|cpu| **cpu < CPUS) {
        set[cpu / 8] |= 1 << (cpu % 8);
    }
    // SAFETY: The kernel reads at most the size that is given.
    unsafe { libc::sched_setaffinity(pid, set.len(), set.as_ptr().cast()) == 0 }
}

pub fn taskset() -> Outcome {
    let Some(found) = options(&TASKSET, "taskset", TASKSET_HELP)? else {
        return Ok(0);
    };
    let is_list = found.has('c');
    let usage = || {
        (
            1,
            "bad usage\nTry 'taskset --help' for more information.".into(),
        )
    };
    let parse = |text: &[u8]| {
        let text = shown(text);
        let cpus = if is_list {
            parse_list(&text)
        } else {
            parse_mask(&text)
        };
        let what = if is_list { "CPU list" } else { "CPU mask" };
        cpus.ok_or_else(|| (1, format!("failed to parse {what}: {text}")))
    };
    let (kind, show): (_, fn(&[usize]) -> String) = if is_list {
        ("list", show_list)
    } else {
        ("mask", show_mask)
    };
    if !found.has('p') {
        let (cpus, words) = found.rest.split_first().ok_or_else(usage)?;
        if words.is_empty() {
            return Err(usage());
        }
        if !set_affinity(0, &parse(cpus)?) {
            return Err((
                1,
                format!(
                    "failed to set pid {}'s affinity: {}",
                    std::process::id(),
                    last_error()
                ),
            ));
        }
        return Err(become_command(words));
    }
    let (cpus, pid) = match &found.rest[..] {
        [pid] => (None, pid),
        [cpus, pid] => (Some(parse(cpus)?), pid),
        _ => return Err(usage()),
    };
    let pid = number(pid, "PID")?;
    if pid <= 0 {
        return Err(usage());
    }
    for pid in threads(pid, found.has('a')) {
        let get = || {
            let cpus = affinity(pid);
            cpus.ok_or_else(|| {
                (
                    1,
                    format!("failed to get pid {pid}'s affinity: {}", last_error()),
                )
            })
        };
        println!("pid {pid}'s current affinity {kind}: {}", show(&get()?));
        if let Some(cpus) = &cpus {
            if !set_affinity(pid, cpus) {
                return Err((
                    1,
                    format!("failed to set pid {pid}'s affinity: {}", last_error()),
                ));
            }
            println!("pid {pid}'s new affinity {kind}: {}", show(&get()?));
        }
    }
    Ok(0)
}

const CHRT_HELP: &str = "\
Usage: chrt [OPTION]... PRIORITY COMMAND [ARGUMENT]...
       chrt [OPTION]... -p [PRIORITY] PID
Show or set how the scheduler treats a process.

  -b, --batch          SCHED_BATCH
  -f, --fifo           SCHED_FIFO
  -i, --idle           SCHED_IDLE
  -o, --other          SCHED_OTHER
  -r, --rr             SCHED_RR (default)
  -R, --reset-on-fork  children do not get it
  -T, --sched-runtime NS  how long it runs at a time, for the first two
  -a, --all-tasks      all threads of the process
  -m, --max            show the lowest and highest priorities
  -p, --pid            a process that runs already
  -v, --verbose        show what was done
";

const CHRT: Known = Known {
    short: "bfiorRT:ampvhV",
    long: &[
        ("batch", 'b'),
        ("fifo", 'f'),
        ("idle", 'i'),
        ("other", 'o'),
        ("rr", 'r'),
        ("reset-on-fork", 'R'),
        ("sched-runtime=", 'T'),
        ("all-tasks", 'a'),
        ("max", 'm'),
        ("pid", 'p'),
        ("verbose", 'v'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: true,
};

const POLICIES: [(char, &str, i32); 5] = [
    ('o', "SCHED_OTHER", 0),
    ('f', "SCHED_FIFO", 1),
    ('r', "SCHED_RR", 2),
    ('b', "SCHED_BATCH", 3),
    ('i', "SCHED_IDLE", 5),
];
const RESET_ON_FORK: i32 = 0x4000_0000;

/// The call itself, because the C library of Linux refuses the functions for these.
fn scheduler(call: i64, pid: i32, policy: i32, priority: &mut i32) -> i64 {
    // SAFETY: The structure of the kernel is one number.
    unsafe {
        let priority = std::ptr::from_mut(priority);
        if call == i64::from(libc::SYS_sched_setscheduler as i32) {
            libc::syscall(libc::SYS_sched_setscheduler, pid, policy, priority)
        } else if call == i64::from(libc::SYS_sched_getparam as i32) {
            libc::syscall(libc::SYS_sched_getparam, pid, priority)
        } else {
            libc::syscall(libc::SYS_sched_getscheduler, pid)
        }
    }
}

/// What `sched_getattr` and `sched_setattr` use.
#[repr(C)]
#[derive(Default)]
struct Attributes {
    size: u32,
    policy: u32,
    flags: u64,
    nice: i32,
    priority: u32,
    runtime: u64,
    deadline: u64,
    period: u64,
}

fn attributes(pid: i32) -> Attributes {
    let mut found = Attributes::default();
    let size = size_of::<Attributes>();
    // SAFETY: The kernel writes at most that many bytes. Without the call, all stays 0.
    unsafe { libc::syscall(libc::SYS_sched_getattr, pid, &raw mut found, size, 0) };
    found
}

fn show_policy(pid: i32, is_new: bool) -> Result<(), (u8, String)> {
    let mut priority = 0;
    let policy = scheduler(libc::SYS_sched_getscheduler, pid, 0, &mut priority);
    if policy < 0 || scheduler(libc::SYS_sched_getparam, pid, 0, &mut priority) < 0 {
        return Err((
            1,
            format!("failed to get pid {pid}'s policy: {}", last_error()),
        ));
    }
    let when = if is_new { "new" } else { "current" };
    let policy = policy as i32;
    let name = POLICIES.iter().find(|it| it.2 == policy & !RESET_ON_FORK);
    let name = name.map_or("unknown", |it| it.1);
    let reset = if policy & RESET_ON_FORK != 0 {
        "|SCHED_RESET_ON_FORK"
    } else {
        ""
    };
    println!("pid {pid}'s {when} scheduling policy: {name}{reset}");
    println!("pid {pid}'s {when} scheduling priority: {priority}");
    let runtime = attributes(pid).runtime;
    if matches!(policy & !RESET_ON_FORK, 0 | 3) && runtime != 0 {
        println!("pid {pid}'s {when} runtime parameter: {runtime}");
    }
    Ok(())
}

pub fn chrt() -> Outcome {
    let Some(found) = options(&CHRT, "chrt", CHRT_HELP)? else {
        return Ok(0);
    };
    if found.has('m') {
        for (_, name, policy) in POLICIES {
            // SAFETY: Only asks for numbers.
            let (least, most) = unsafe {
                (
                    libc::sched_get_priority_min(policy),
                    libc::sched_get_priority_max(policy),
                )
            };
            println!("{name} min/max priority\t: {least}/{most}");
        }
        return Ok(0);
    }
    let usage = || {
        (
            1,
            "bad usage\nTry 'chrt --help' for more information.".into(),
        )
    };
    let chosen = POLICIES.iter().find(|(letter, ..)| found.has(*letter));
    let (_, _, policy) = chosen.unwrap_or(&POLICIES[2]);
    let may_leave_out = matches!(policy, 0 | 3 | 5);
    let mut rest = &found.rest[..];
    let is_pid = found.has('p');
    let is_only_shown = is_pid && rest.len() == 1 && chosen.is_none();
    let mut priority = 0;
    if !is_only_shown {
        let first = rest.first().ok_or_else(usage)?;
        // These have only one priority, which nobody has to write.
        let is_number = shown(first).parse::<i32>().is_ok();
        let has_priority = if is_pid { rest.len() > 1 } else { is_number };
        if has_priority {
            priority = number(first, "priority")?;
            rest = &rest[1..];
        } else if !may_leave_out {
            return Err(usage());
        }
    }
    let runtime: u64 = match found.value('T') {
        Some(text) => shown(text)
            .parse()
            .map_err(|_| (1, format!("invalid runtime argument: '{}'", shown(text))))?,
        None => 0,
    };
    let policy = policy | if found.has('R') { RESET_ON_FORK } else { 0 };
    let set = |pid: i32| {
        // SAFETY: Only asks for numbers.
        let (least, most) = unsafe {
            let policy = policy & !RESET_ON_FORK;
            (
                libc::sched_get_priority_min(policy),
                libc::sched_get_priority_max(policy),
            )
        };
        if !(least..=most).contains(&priority) {
            let text = "unsupported priority value for the policy";
            return Err((1, format!("{text}: {priority}: see --max for valid range")));
        }
        let mut priority = priority;
        let result = if runtime != 0 && may_leave_out {
            let new = Attributes {
                size: size_of::<Attributes>() as u32,
                policy: (policy & !RESET_ON_FORK) as u32,
                flags: u64::from(policy & RESET_ON_FORK != 0),
                runtime,
                ..attributes(pid)
            };
            // SAFETY: The kernel only reads the structure, which has its size.
            unsafe { libc::syscall(libc::SYS_sched_setattr, pid, &raw const new, 0) }
        } else {
            scheduler(libc::SYS_sched_setscheduler, pid, policy, &mut priority)
        };
        if result < 0 {
            return Err((
                1,
                format!("failed to set pid {pid}'s policy: {}", last_error()),
            ));
        }
        Ok(())
    };
    if is_pid {
        let pid = number(rest.first().ok_or_else(usage)?, "PID")?;
        for pid in threads(pid, found.has('a')) {
            if is_only_shown || found.has('v') {
                show_policy(pid, false)?;
            }
            if !is_only_shown {
                set(pid)?;
                if found.has('v') {
                    show_policy(pid, true)?;
                }
            }
        }
        return Ok(0);
    }
    if rest.is_empty() {
        return Err(usage());
    }
    set(0)?;
    if found.has('v') {
        show_policy(std::process::id().cast_signed(), true)?;
    }
    Err(become_command(rest))
}

const IONICE_HELP: &str = "\
Usage: ionice [OPTION]... COMMAND [ARGUMENT]...
       ionice [OPTION]... -p PID...
Show or set how urgent the disk accesses of a process are.

  -c, --class CLASS      0 or none, 1 or realtime, 2 or best-effort, 3 or idle
  -n, --classdata LEVEL  0 to 7, where 0 is the most urgent
  -p, --pid PID...       processes that run already
  -P, --pgid PGRP...     groups of processes
  -u, --uid USER...      processes of users
  -t, --ignore           go on after errors
";

const IONICE: Known = Known {
    short: "c:n:p:P:u:thV",
    long: &[
        ("class=", 'c'),
        ("classdata=", 'n'),
        ("pid=", 'p'),
        ("pgid=", 'P'),
        ("uid=", 'u'),
        ("ignore", 't'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: true,
};

pub fn ionice() -> Outcome {
    const CLASSES: [&str; 4] = ["none", "realtime", "best-effort", "idle"];
    let Some(found) = options(&IONICE, "ionice", IONICE_HELP)? else {
        return Ok(0);
    };
    let class = match found.value('c') {
        Some(text) => {
            let text = shown(text).to_lowercase();
            let named = CLASSES.iter().position(|name| *name == text);
            let number = text.parse().ok().filter(|it| *it < CLASSES.len());
            let class = named.or(number);
            Some(class.ok_or_else(|| (1, format!("unknown scheduling class: '{text}'")))?)
        }
        None => None,
    };
    let level = match found.value('n') {
        Some(text) => Some(number(text, "class data")?),
        None => None,
    };
    let class_to_set = class.or(level.map(|_| 2));
    let kinds = [('p', 1), ('P', 2), ('u', 3)];
    let kind = kinds.iter().find(|(letter, _)| found.has(*letter));
    let set = |kind: i32, who: i32| {
        let class = class_to_set.unwrap_or(2);
        if matches!(class, 0 | 3) && level.is_some() {
            eprintln!(
                "ionice: ignoring given class data for {} class",
                CLASSES[class]
            );
        }
        let usual = if matches!(class, 1 | 2) {
            level.unwrap_or(4)
        } else {
            7
        };
        let value = (class as i32) << 13 | if class == 0 { 0 } else { usual };
        // SAFETY: Only passes numbers.
        let result = unsafe { libc::syscall(libc::SYS_ioprio_set, kind, who, value) };
        if result == -1 && !found.has('t') {
            return Err((1, format!("ioprio_set failed: {}", last_error())));
        }
        Ok(())
    };
    let show = |kind: i32, who: i32| {
        // SAFETY: Only passes numbers.
        let value = unsafe { libc::syscall(libc::SYS_ioprio_get, kind, who) };
        if value == -1 {
            return Err((1, format!("ioprio_get failed: {}", last_error())));
        }
        let class = (value >> 13) as usize & 3;
        match class {
            3 => println!("idle"),
            class => println!("{}: prio {}", CLASSES[class], value & 7),
        }
        Ok(())
    };
    if let Some((letter, kind)) = kind {
        let first = found.value(*letter).unwrap_or_default().to_vec();
        let names = processes::Names::users();
        for text in std::iter::once(&first).chain(&found.rest) {
            let who = match letter {
                'u' => names.id(&shown(text)).map(u32::cast_signed),
                _ => None,
            };
            let who = match who {
                Some(who) => who,
                None => number(text, "PID")?,
            };
            if class_to_set.is_some() {
                set(*kind, who)?;
            } else {
                show(*kind, who)?;
            }
        }
        return Ok(0);
    }
    if found.rest.is_empty() {
        show(1, 0)?;
        return Ok(0);
    }
    set(1, 0)?;
    Err(become_command(&found.rest))
}

const PRLIMIT_HELP: &str = "\
Usage: prlimit [OPTION]... [--RESOURCE[=LIMITS]]...
       prlimit [OPTION]... [--RESOURCE[=LIMITS]]... COMMAND [ARGUMENT]...
Show or set what a process may use. LIMITS are SOFT:HARD, SOFT:, :HARD, or one for both.

  -p, --pid PID        another process
  -o, --output LIST    the columns: RESOURCE, DESCRIPTION, SOFT, HARD, UNITS
      --noheadings     no names of columns
      --raw            only one space between columns
      --verbose        say more

  -c, --core    -d, --data     -e, --nice        -f, --fsize    -i, --sigpending
  -l, --memlock -m, --rss      -n, --nofile      -q, --msgqueue -r, --rtprio
  -s, --stack   -t, --cpu      -u, --nproc       -v, --as       -x, --locks
  -y, --rttime
";

/// The letter, long name, number, description, and unit, sorted as they are shown.
const RESOURCES: [(char, &str, u32, &str, &str); 16] = [
    ('v', "AS", 9, "address space limit", "bytes"),
    ('c', "CORE", 4, "max core file size", "bytes"),
    ('t', "CPU", 0, "CPU time", "seconds"),
    ('d', "DATA", 2, "max data size", "bytes"),
    ('f', "FSIZE", 1, "max file size", "bytes"),
    ('x', "LOCKS", 10, "max number of file locks held", "locks"),
    (
        'l',
        "MEMLOCK",
        8,
        "max locked-in-memory address space",
        "bytes",
    ),
    ('q', "MSGQUEUE", 12, "max bytes in POSIX mqueues", "bytes"),
    ('e', "NICE", 13, "max nice prio allowed to raise", ""),
    ('n', "NOFILE", 7, "max number of open files", "files"),
    ('u', "NPROC", 6, "max number of processes", "processes"),
    ('m', "RSS", 5, "max resident set size", "bytes"),
    ('r', "RTPRIO", 14, "max real-time priority", ""),
    (
        'y',
        "RTTIME",
        15,
        "timeout for real-time tasks",
        "microsecs",
    ),
    (
        'i',
        "SIGPENDING",
        11,
        "max number of pending signals",
        "signals",
    ),
    ('s', "STACK", 3, "max stack size", "bytes"),
];

const PRLIMIT: Known = Known {
    short: "p:o:c::d::e::f::i::l::m::n::q::r::s::t::u::v::x::y::hV",
    long: &[
        ("pid=", 'p'),
        ("output=", 'o'),
        ("noheadings", '\u{3}'),
        ("raw", '\u{4}'),
        ("verbose", '\u{5}'),
        ("core=?", 'c'),
        ("data=?", 'd'),
        ("nice=?", 'e'),
        ("fsize=?", 'f'),
        ("sigpending=?", 'i'),
        ("memlock=?", 'l'),
        ("rss=?", 'm'),
        ("nofile=?", 'n'),
        ("msgqueue=?", 'q'),
        ("rtprio=?", 'r'),
        ("stack=?", 's'),
        ("cpu=?", 't'),
        ("nproc=?", 'u'),
        ("as=?", 'v'),
        ("locks=?", 'x'),
        ("rttime=?", 'y'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: true,
};

/// `struct rlimit64`.
type Limit = [u64; 2];

fn limit(pid: i32, resource: u32, new: Option<Limit>) -> Result<Limit, String> {
    let mut old: Limit = [0; 2];
    let new = new.as_ref().map_or(std::ptr::null(), |it| it.as_ptr());
    // SAFETY: Both structures are two numbers.
    let result =
        unsafe { libc::syscall(libc::SYS_prlimit64, pid, resource, new, old.as_mut_ptr()) };
    if result < 0 {
        Err(last_error())
    } else {
        Ok(old)
    }
}

pub fn prlimit() -> Outcome {
    let Some(found) = options(&PRLIMIT, "prlimit", PRLIMIT_HELP)? else {
        return Ok(0);
    };
    let pid = match found.value('p') {
        Some(text) => number(text, "PID")?,
        None => 0,
    };
    let mut shown_ones = Vec::new();
    let mut has_changes = false;
    for (letter, value) in &found.options {
        let Some(resource) = RESOURCES.iter().find(|it| it.0 == *letter) else {
            continue;
        };
        let Some(value) = value else {
            shown_ones.push(resource);
            continue;
        };
        let text = shown(value.strip_prefix(b"=").unwrap_or(value));
        let name = resource.1;
        let get = |new| {
            let verb = if new { "set" } else { "get" };
            move |err: String| {
                (
                    1,
                    format!("failed to {verb} the {name} resource limit: {err}"),
                )
            }
        };
        let old = limit(pid, resource.2, None).map_err(get(false))?;
        let one = |text: &str, old: u64| match text {
            "" => Ok(old),
            "unlimited" | "-1" => Ok(u64::MAX),
            text => (text.parse::<u64>())
                .map_err(|_| (1, format!("failed to parse {} limit", name.to_lowercase()))),
        };
        let new = match text.split_once(':') {
            Some((soft, hard)) => [one(soft, old[0])?, one(hard, old[1])?],
            None => [one(&text, old[0])?; 2],
        };
        if new[0] > new[1] {
            return Err((
                1,
                format!("the soft limit {name} cannot exceed the hard limit"),
            ));
        }
        limit(pid, resource.2, Some(new)).map_err(get(true))?;
        has_changes = true;
    }
    if !found.rest.is_empty() {
        return Err(become_command(&found.rest));
    }
    if has_changes && shown_ones.is_empty() {
        return Ok(0);
    }
    if shown_ones.is_empty() {
        shown_ones = RESOURCES.iter().collect();
    }
    const COLUMNS: [&str; 5] = ["RESOURCE", "DESCRIPTION", "SOFT", "HARD", "UNITS"];
    let wanted = found.value('o').map(shown);
    let mut columns = Vec::new();
    for name in wanted
        .as_deref()
        .unwrap_or("RESOURCE,DESCRIPTION,SOFT,HARD,UNITS")
        .split(',')
    {
        let at = COLUMNS.iter().position(|it| it.eq_ignore_ascii_case(name));
        columns.push(at.ok_or_else(|| (1, format!("unknown column: {name}")))?);
    }
    let mut rows = Vec::new();
    if !found.has('\u{3}') {
        rows.push(
            columns
                .iter()
                .map(|at| COLUMNS[*at].to_string())
                .collect::<Vec<_>>(),
        );
    }
    for (_, name, number, description, unit) in shown_ones {
        let get = |err| (1, format!("failed to get the {name} resource limit: {err}"));
        let limits = limit(pid, *number, None).map_err(get)?;
        let text = |value: u64| match value {
            u64::MAX => "unlimited".to_string(),
            value => value.to_string(),
        };
        let all = [
            (*name).to_string(),
            (*description).to_string(),
            text(limits[0]),
            text(limits[1]),
            (*unit).to_string(),
        ];
        rows.push(columns.iter().map(|at| all[*at].clone()).collect());
    }
    let is_raw = found.has('\u{4}');
    print_table(&rows, |at| matches!(columns[at], 2 | 3), is_raw);
    Ok(0)
}

/// Prints rows with columns that are as wide as their longest text.
pub fn print_table(rows: &[Vec<String>], is_right: impl Fn(usize) -> bool, is_raw: bool) {
    let count = rows.first().map_or(0, Vec::len);
    let width = |at: usize| rows.iter().map(|row| row[at].chars().count()).max();
    let widths: Vec<usize> = (0..count).map(|at| width(at).unwrap_or(0)).collect();
    for row in rows {
        let mut line = String::new();
        for (at, text) in row.iter().enumerate() {
            if at > 0 {
                line.push(' ');
            }
            let width = if is_raw { 0 } else { widths[at] };
            if is_right(at) {
                line.push_str(&format!("{text:>width$}"));
            } else if at + 1 == count {
                line.push_str(text);
            } else {
                line.push_str(&format!("{text:<width$}"));
            }
        }
        println!("{line}");
    }
}

const RENICE_HELP: &str = "\
Usage: renice [-n|--priority|--relative] PRIORITY [-p|-g|-u] ID...
Change how nice processes are: from -20, the most urgent, to 19.

  -n, --priority NUMBER  the new value
      --relative NUMBER  how much to add to it
  -p, --pid              the numbers are processes (default)
  -g, --pgrp             they are groups of processes
  -u, --user             they are names or numbers of users
";

pub fn renice() -> Outcome {
    let args: Vec<String> = ristux_programs::args::all()
        .iter()
        .map(|it| shown(it))
        .collect();
    let usage = || {
        (
            1,
            "bad usage\nTry 'renice --help' for more information.".into(),
        )
    };
    let mut value = None;
    let mut is_relative = false;
    let mut kind = 0;
    let mut status = 0;
    let mut has_done = false;
    let mut args = args.into_iter();
    let users = Names::users();
    while let Some(arg) = args.next() {
        match &*arg {
            "--help" | "-h" => {
                print!("{RENICE_HELP}");
                return Ok(0);
            }
            "-V" | "--version" => {
                println!("renice (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            "-p" | "--pid" => kind = 0,
            "-g" | "--pgrp" => kind = 1,
            "-u" | "--user" => kind = 2,
            "-n" | "--priority" | "--relative" => {
                is_relative = arg == "--relative";
                value = Some(args.next().ok_or_else(usage)?);
            }
            _ if value.is_none() => value = Some(arg),
            _ => {
                let given = value.as_deref().unwrap_or_default();
                let Ok(mut new) = given.parse::<i32>() else {
                    return Err((
                        1,
                        format!(
                            "invalid priority '{given}'\nTry 'renice --help' for more information."
                        ),
                    ));
                };
                let names = ["process ID", "process group ID", "user ID"];
                let bad = || (1, format!("bad {} value: {arg}", names[kind]));
                let id = match kind {
                    2 => users
                        .id(&arg)
                        .or_else(|| arg.parse().ok())
                        .ok_or_else(bad)?,
                    _ => arg.parse().map_err(|_| bad())?,
                };
                has_done = true;
                let get = || {
                    // SAFETY: Only passes numbers. The error tells -1 from a value.
                    unsafe {
                        *errno() = 0;
                        let value = libc::getpriority(kind as _, id);
                        (value != -1 || *errno() == 0).then_some(value)
                    }
                };
                let what = names[kind];
                let Some(old) = get() else {
                    eprintln!(
                        "renice: failed to get priority for {id} ({what}): {}",
                        last_error()
                    );
                    status = 1;
                    continue;
                };
                if is_relative {
                    new += old;
                }
                // SAFETY: Only passes numbers.
                if unsafe { libc::setpriority(kind as _, id, new) } != 0 {
                    eprintln!(
                        "renice: failed to set priority for {id} ({what}): {}",
                        last_error()
                    );
                    status = 1;
                    continue;
                }
                let new = get().unwrap_or(new);
                println!("{id} ({what}) old priority {old}, new priority {new}");
            }
        }
    }
    if !has_done {
        eprintln!("renice: not enough arguments\nTry 'renice --help' for more information.");
        return Ok(1);
    }
    Ok(status)
}

fn errno() -> *mut i32 {
    #[cfg(any(target_os = "linux", target_os = "ristux"))]
    // SAFETY: Always works.
    unsafe {
        libc::__errno_location()
    }
    #[cfg(not(any(target_os = "linux", target_os = "ristux")))]
    // SAFETY: Always works.
    unsafe {
        libc::__error()
    }
}
