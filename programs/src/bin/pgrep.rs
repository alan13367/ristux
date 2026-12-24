//! Finds processes by their names and more, like the `pgrep`, `pkill`, and `pidof` of
//! procps. The name of the program says which one it is.

use std::{env, fs, process::ExitCode};

use ristux_programs::{
    args::{self, Known},
    end_with_reader,
    processes::{self, Names, Process, TICKS},
    regex::{Options, Regex, Syntax},
};

const HELP_START: &str = " -f, --full                use full process name to match
 -g, --pgroup <PGID,...>   match listed process group IDs
 -G, --group <GID,...>     match real group IDs
 -i, --ignore-case         match case insensitively
 -n, --newest              select most recently started
 -o, --oldest              select least recently started
 -O, --older <seconds>     select where older than seconds
 -P, --parent <PPID,...>   match only child processes of the given parent
 -s, --session <SID,...>   match session IDs
     --signal <sig>        signal to send (either number or name)
 -t, --terminal <tty,...>  match by controlling terminal
 -u, --euid <ID,...>       match by effective IDs
 -U, --uid <ID,...>        match by real IDs
 -x, --exact               match exactly with the command name
 -F, --pidfile <file>      read PIDs from file
 -L, --logpidfile          fail if PID file is not locked
 -r, --runstates <state>   match runstates [D,S,Z,...]
 -A, --ignore-ancestors    exclude our ancestors from results

 -h, --help     display this help and exit
 -V, --version  output version information and exit
";

const HELP_FIND: &str = " -d, --delimiter <string>  specify output delimiter
 -l, --list-name           list PID and process name
 -a, --list-full           list PID and full command line
 -v, --inverse             negates the matching
 -w, --lightweight         list all TID
 -c, --count               count of matching processes
";

const HELP_END: &str = " -<sig>                    signal to send (either number or name)
 -H, --require-handler     match only if signal handler is present
 -q, --queue <value>       integer value to be sent with the signal
 -e, --echo                display what is killed
 -c, --count               count of matching processes
";

const KNOWN: Known = Known {
    short: "d:lavwcfg:G:inoO:P:s:t:u:U:xF:Lr:AhVeHq:",
    long: &[
        ("delimiter=", 'd'),
        ("list-name", 'l'),
        ("list-full", 'a'),
        ("inverse", 'v'),
        ("lightweight", 'w'),
        ("count", 'c'),
        ("full", 'f'),
        ("pgroup=", 'g'),
        ("group=", 'G'),
        ("ignore-case", 'i'),
        ("newest", 'n'),
        ("oldest", 'o'),
        ("older=", 'O'),
        ("parent=", 'P'),
        ("session=", 's'),
        ("signal=", 'S'),
        ("terminal=", 't'),
        ("euid=", 'u'),
        ("uid=", 'U'),
        ("exact", 'x'),
        ("pidfile=", 'F'),
        ("logpidfile", 'L'),
        ("runstates=", 'r'),
        ("ignore-ancestors", 'A'),
        ("echo", 'e'),
        ("require-handler", 'H'),
        ("queue=", 'q'),
        ("help", 'h'),
        ("version", 'V'),
    ],
    stops_early: false,
};

const SIGNALS: [&str; 31] = [
    "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2",
    "PIPE", "ALRM", "TERM", "STKFLT", "CHLD", "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG",
    "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "POLL", "PWR", "SYS",
];

fn signal_number(name: &str) -> Option<i32> {
    if let Ok(number) = name.parse() {
        return (0..=64).contains(&number).then_some(number);
    }
    let name = name.to_uppercase();
    let name = match name.strip_prefix("SIG").unwrap_or(&name) {
        "IO" => "POLL",
        "CLD" => "CHLD",
        "IOT" => "ABRT",
        name => name,
    };
    let found = SIGNALS.iter().position(|known| *known == name);
    found.map(|index| index as i32 + 1)
}

/// Everything that a process has to meet.
#[derive(Default)]
struct Wanted {
    groups: Option<Vec<i64>>,
    sessions: Option<Vec<i64>>,
    parents: Option<Vec<i64>>,
    pids: Option<Vec<i64>>,
    users: Option<Vec<u32>>,
    real_users: Option<Vec<u32>>,
    real_groups: Option<Vec<u32>>,
    terminals: Option<Vec<String>>,
    states: Option<String>,
    older: Option<u64>,
    pattern: Option<Regex>,
    is_full: bool,
}

fn is_in<T: PartialEq>(list: &Option<Vec<T>>, value: T) -> bool {
    list.as_ref().is_none_or(|list| list.contains(&value))
}

impl Wanted {
    fn has_any(&self) -> bool {
        self.groups.is_some()
            || self.sessions.is_some()
            || self.parents.is_some()
            || self.pids.is_some()
            || self.users.is_some()
            || self.real_users.is_some()
            || self.real_groups.is_some()
            || self.terminals.is_some()
            || self.states.is_some()
            || self.older.is_some()
            || self.pattern.is_some()
    }

    fn accepts(&self, process: &Process, uptime: f64) -> bool {
        let terminal = || processes::terminal_name(process.terminal).unwrap_or_default();
        let age = (uptime - process.started as f64 / TICKS as f64).max(0.0) as u64;
        is_in(&self.groups, process.group)
            && is_in(&self.sessions, process.session)
            && is_in(&self.parents, process.parent)
            && is_in(&self.pids, process.pid)
            && is_in(&self.users, process.users[1])
            && is_in(&self.real_users, process.users[0])
            && is_in(&self.real_groups, process.groups[0])
            && (self.terminals.is_none() || is_in(&self.terminals, terminal()))
            && self
                .states
                .as_ref()
                .is_none_or(|states| states.contains(process.state))
            && self.older.is_none_or(|older| age >= older)
            && self
                .pattern
                .as_ref()
                .is_none_or(|pattern| match self.is_full {
                    true => {
                        pattern.is_match(process.command_line().trim_matches(['[', ']']).as_bytes())
                    }
                    false => pattern.is_match(process.name.as_bytes()),
                })
    }
}

/// `pidof`: processes that run a program, the last ones first.
fn find_programs(args: Vec<Vec<u8>>) -> ExitCode {
    const KNOWN: Known = Known {
        short: "schnqwxo:tS:V",
        long: &[
            ("single-shot", 's'),
            ("omit-pid=", 'o'),
            ("separator=", 'S'),
            ("help", 'h'),
            ("version", 'V'),
        ],
        stops_early: false,
    };
    const USAGE: &str = "
Usage:
 pidof [options] [program [...]]

Options:
 -s, --single-shot         return one PID only
 -x                        also find shells running the named scripts
 -o, --omit-pid <PID,...>  omit processes with PID
 -S, --separator SEP       use SEP as separator put between PIDs
 -h, --help     display this help and exit
 -V, --version  output version information and exit

For more details see pidof(1).
";
    let found = match KNOWN.parse(args) {
        Ok(found) => found,
        Err(message) => {
            eprint!("pidof: {message}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let (mut only_one, mut has_scripts, mut omitted) = (false, false, Vec::new());
    let mut separator = String::from(" ");
    for (letter, value) in found.options {
        let value = String::from_utf8_lossy(&value.unwrap_or_default()).into_owned();
        match letter {
            's' => only_one = true,
            'x' => has_scripts = true,
            'S' => separator = value,
            'o' => omitted.extend(value.split(',').filter_map(|pid| match pid {
                "%PPID" => Some(i64::from(std::os::unix::process::parent_id())),
                pid => pid.parse().ok(),
            })),
            'h' => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            'V' => {
                println!("pidof from Ristux {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
    }
    let last_part = |path: &str| String::from(path.rsplit('/').next().unwrap_or(path));
    let mut pids = Vec::new();
    for name in &found.rest {
        let name = String::from_utf8_lossy(name);
        let is_same = |argument: &[u8]| {
            let argument = String::from_utf8_lossy(argument);
            let argument = argument.strip_prefix('-').unwrap_or(&argument);
            argument == name || !name.contains('/') && last_part(argument) == name
        };
        let runs = |process: &Process| {
            let program = process
                .arguments
                .first()
                .is_some_and(|program| is_same(program));
            let script = has_scripts
                && process
                    .arguments
                    .get(1)
                    .is_some_and(|script| is_same(script));
            let path = || fs::read_link(format!("/proc/{}/exe", process.pid));
            program || script || path().is_ok_and(|path| path.to_string_lossy() == name)
        };
        let all = processes::all().into_iter().rev().filter(runs);
        pids.extend(all.map(|process| process.pid));
    }
    pids.retain(|pid| !omitted.contains(pid));
    if only_one {
        pids.truncate(1);
    }
    if pids.is_empty() {
        return ExitCode::FAILURE;
    }
    let shown: Vec<String> = pids.iter().map(i64::to_string).collect();
    println!("{}", shown.join(&separator));
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    end_with_reader();
    let own_name = env::args().next().unwrap_or_default();
    let own_name = own_name.rsplit('/').next().unwrap_or_default().to_owned();
    let mut args = args::all();
    if own_name == "pidof" {
        return find_programs(args);
    }
    let kills = own_name == "pkill";
    let program = if kills { "pkill" } else { "pgrep" };
    let fail = |message: &str| {
        eprintln!("{program}: {message}");
        ExitCode::from(2)
    };
    let hint = format!("Try `{program} --help' for more information.");
    let mut signal = 15;
    if kills {
        // The first argument like `-9` or `-HUP`. Letters of options are never signals.
        let given = args.iter().enumerate().find_map(|(index, arg)| {
            let name = std::str::from_utf8(arg.strip_prefix(b"-")?).ok()?;
            Some((index, signal_number(name)?))
        });
        if let Some((index, number)) = given {
            signal = number;
            args.remove(index);
        }
    }
    let found = match KNOWN.parse(args) {
        Ok(found) => found,
        Err(message) => {
            eprintln!("{program}: {message}\n{hint}");
            return ExitCode::from(2);
        }
    };
    let own = Process::read("self").unwrap_or_default();
    let (users, group_names) = (Names::users(), Names::groups());
    let mut wanted = Wanted::default();
    let mut delimiter = String::from("\n");
    let (mut has_names, mut has_lines, mut only_count, mut echoes) = (false, false, false, false);
    let (mut is_inverse, mut is_exact, mut ignores_case) = (false, false, false);
    let (mut only_newest, mut only_oldest, mut skips_ancestors) = (false, false, false);
    for (letter, value) in found.options {
        let value = String::from_utf8_lossy(&value.unwrap_or_default()).into_owned();
        let parts = || value.split(',').filter(|part| !part.is_empty());
        // Zero stands for the own group or session.
        let numbers = |own: i64| {
            let numbers = parts().map(|part| match part.parse::<i64>() {
                Ok(0) => Some(own),
                number => number.ok(),
            });
            numbers.collect::<Option<Vec<i64>>>()
        };
        let ids = |names: &Names| {
            parts()
                .map(|part| names.id(part))
                .collect::<Option<Vec<u32>>>()
        };
        let is_valid = match letter {
            'd' => {
                delimiter.clone_from(&value);
                true
            }
            'l' => {
                has_names = true;
                true
            }
            'a' => {
                has_lines = true;
                true
            }
            'v' if !kills => {
                is_inverse = true;
                true
            }
            'c' => {
                only_count = true;
                true
            }
            'f' => {
                wanted.is_full = true;
                true
            }
            'i' => {
                ignores_case = true;
                true
            }
            'n' => {
                only_newest = true;
                true
            }
            'o' => {
                only_oldest = true;
                true
            }
            'x' => {
                is_exact = true;
                true
            }
            'e' => {
                echoes = true;
                true
            }
            'A' => {
                skips_ancestors = true;
                true
            }
            'g' => {
                wanted.groups = numbers(own.group);
                wanted.groups.is_some()
            }
            's' => {
                wanted.sessions = numbers(own.session);
                wanted.sessions.is_some()
            }
            'P' => {
                wanted.parents = numbers(0);
                wanted.parents.is_some()
            }
            'u' => {
                wanted.users = ids(&users);
                if wanted.users.is_none() {
                    return fail(&format!("invalid user name: {value}"));
                }
                true
            }
            'U' => {
                wanted.real_users = ids(&users);
                if wanted.real_users.is_none() {
                    return fail(&format!("invalid user name: {value}"));
                }
                true
            }
            'G' => {
                wanted.real_groups = ids(&group_names);
                if wanted.real_groups.is_none() {
                    return fail(&format!("invalid group name: {value}"));
                }
                true
            }
            't' => {
                let names = parts().map(|name| name.strip_prefix("/dev/").unwrap_or(name));
                let names = names.map(|name| if name == "-" { "" } else { name });
                wanted.terminals = Some(names.map(String::from).collect());
                true
            }
            'r' => {
                wanted.states = Some(value.clone());
                true
            }
            'O' => {
                wanted.older = value.parse().ok();
                wanted.older.is_some()
            }
            'F' => {
                let text = fs::read_to_string(&value).unwrap_or_default();
                let pid = text
                    .split_whitespace()
                    .next()
                    .and_then(|pid| pid.parse().ok());
                wanted.pids = pid.map(|pid| vec![pid]);
                if wanted.pids.is_none() {
                    return fail("pidfile not valid");
                }
                true
            }
            'S' => match signal_number(&value) {
                Some(number) => {
                    signal = number;
                    true
                }
                None => return fail(&format!("Unknown signal \"{value}\".")),
            },
            'h' => {
                let own_options = if kills { HELP_END } else { HELP_FIND };
                print!(
                    "\nUsage:\n {program} [options] <pattern>\n\nOptions:\n{own_options}{HELP_START}\n\
                     For more details see pgrep(1).\n"
                );
                return ExitCode::SUCCESS;
            }
            'V' => {
                println!("{program} from Ristux {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            _ => true,
        };
        if !is_valid {
            return fail(&format!("not a number: {value}"));
        }
    }
    let pattern = match &found.rest[..] {
        [] => None,
        [pattern] => Some(pattern),
        _ => {
            eprintln!("{program}: only one pattern can be provided\n{hint}");
            return ExitCode::from(2);
        }
    };
    if let Some(pattern) = pattern {
        let text = match is_exact {
            true => [b"^(", &pattern[..], b")$"].concat(),
            false => pattern.clone(),
        };
        let options = Options {
            syntax: Syntax::Extended,
            ignore_case: ignores_case,
            ..Options::default()
        };
        match Regex::new(&text, options) {
            Ok(regex) => wanted.pattern = Some(regex),
            Err(message) => return fail(&message),
        }
    }
    if !wanted.has_any() {
        eprintln!("{program}: no matching criteria specified\n{hint}");
        return ExitCode::from(2);
    }
    let everything = processes::all();
    let mut ancestors = vec![own.pid];
    if skips_ancestors {
        while let Some(process) = everything
            .iter()
            .find(|process| ancestors.last() == Some(&process.pid) && process.parent != 0)
        {
            ancestors.push(process.parent);
        }
    }
    let uptime = processes::uptime();
    let mut matching: Vec<Process> = everything
        .into_iter()
        .filter(|process| !ancestors.contains(&process.pid))
        .filter(|process| wanted.accepts(process, uptime) != is_inverse)
        .collect();
    let when = |process: &Process| (process.started, process.pid);
    let one = match (only_newest, only_oldest) {
        (true, _) => matching.iter().map(when).max(),
        (_, true) => matching.iter().map(when).min(),
        _ => None,
    };
    if let Some(one) = one {
        matching.retain(|process| when(process) == one);
    }
    let long_name = pattern.filter(|pattern| pattern.len() > 15 && !wanted.is_full);
    if matching.is_empty() && long_name.is_some() {
        eprintln!(
            "{program}: pattern that searches for process name longer than 15 characters will \
             result in zero matches\nTry `{program} -f' option to match against the complete \
             command line."
        );
    }
    let mut count = 0;
    let mut shown = Vec::new();
    for process in &matching {
        if kills {
            // SAFETY: The call uses no memory.
            if unsafe { libc::kill(process.pid as i32, signal) } != 0 {
                let err = std::io::Error::last_os_error();
                let message = ristux_programs::describe(&err);
                if err.raw_os_error() != Some(libc::ESRCH) {
                    eprintln!("{program}: killing pid {} failed: {message}", process.pid);
                }
                continue;
            }
            if echoes {
                println!("{} killed (pid {})", process.name, process.pid);
            }
        }
        count += 1;
        shown.push(match (has_lines, has_names) {
            (true, _) => format!("{} {}", process.pid, process.command_line()),
            (_, true) => format!("{} {}", process.pid, process.name),
            _ => process.pid.to_string(),
        });
    }
    if only_count {
        println!("{count}");
    } else if !kills && !shown.is_empty() {
        println!("{}", shown.join(&delimiter));
    }
    ExitCode::from(u8::from(count == 0))
}
