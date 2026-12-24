//! Commands about processes: `killall`, `pstree`, and `watch`.

use std::{
    collections::HashMap,
    io::{self, IsTerminal, Write},
    os::unix::process::ExitStatusExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use ristux_programs::{
    args::{self, Known},
    dates, describe,
    format::width_of,
    processes::{self, Names, Process},
    regex, signals, terminal,
};

use crate::{Outcome, command, options, shown};

const KILLALL_HELP: &str = "\
Usage: killall [OPTION]... [-SIGNAL] NAME...
Send a signal (TERM) to all processes with one of the names.

  -e, --exact          compare all of a long name
  -I, --ignore-case    do not tell capital letters from small ones
  -g, --process-group  the groups of the processes
  -l, --list           the names of the signals
  -q, --quiet          say nothing when there is no such process
  -r, --regexp         the names are regular expressions
  -s, --signal SIGNAL  the signal to send
  -u, --user USER      only processes of USER
  -v, --verbose        say which processes got the signal
  -w, --wait           wait until they have ended
";

const KILLALL: Known = Known {
    short: "eIgi:lqrs:u:vwV",
    long: &[
        ("exact", 'e'),
        ("ignore-case", 'I'),
        ("process-group", 'g'),
        ("list", 'l'),
        ("quiet", 'q'),
        ("regexp", 'r'),
        ("signal=", 's'),
        ("user=", 'u'),
        ("verbose", 'v'),
        ("wait", 'w'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

fn unknown_signal(name: &str) -> (u8, String) {
    eprintln!("{name}: unknown signal; killall -l lists signals.");
    (1, String::new())
}

pub fn killall() -> Outcome {
    let mut signal = libc::SIGTERM;
    let mut words = args::all();
    // `-9` and `-KILL` name a signal, unless they are options.
    if let Some(at) = words.iter().position(|word| {
        let text = shown(word);
        let name = text.strip_prefix('-').unwrap_or_default();
        name.len() > 1
            && name
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
            || name.parse::<u8>().is_ok()
    }) {
        let name = shown(&words.remove(at)[1..]);
        signal = signals::number(&name).ok_or_else(|| unknown_signal(&name))?;
    }
    let found = KILLALL
        .parse(words)
        .map_err(|err| (1, format!("{err}\n{}", KILLALL_HELP.trim_end())))?;
    let (mut ignores_case, mut is_quiet, mut is_pattern) = (false, false, false);
    let (mut of_group, mut is_verbose, mut waits, mut user) = (false, false, false, None);
    for (letter, value) in found.options {
        let value = shown(&value.unwrap_or_default());
        match letter {
            '\u{1}' => {
                print!("{KILLALL_HELP}");
                return Ok(0);
            }
            '\u{2}' | 'V' => {
                println!("killall (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            'l' => {
                println!("{}", signals::NAMES.join(" "));
                return Ok(0);
            }
            'I' => ignores_case = true,
            'g' => of_group = true,
            'q' => is_quiet = true,
            'r' => is_pattern = true,
            's' => {
                signal = signals::number(&value).ok_or_else(|| unknown_signal(&value))?;
            }
            'u' => {
                let id = Names::users().id(&value);
                user = Some(id.ok_or_else(|| (1, format!("Cannot find user {value}")))?);
            }
            'v' => is_verbose = true,
            'w' => waits = true,
            _ => {}
        }
    }
    let mut names: Vec<String> = found.rest.iter().map(|name| shown(name)).collect();
    if names.is_empty() {
        if user.is_none() {
            return Err((
                1,
                format!("no process name given\n{}", KILLALL_HELP.trim_end()),
            ));
        }
        names.push(String::new());
    }
    let own = i64::from(std::process::id());
    let all = processes::all();
    let (mut status, mut hit) = (0, Vec::new());
    for name in &names {
        let pattern = match is_pattern {
            true => {
                let options = regex::Options {
                    ignore_case: ignores_case,
                    ..Default::default()
                };
                let pattern = regex::Regex::new(name.as_bytes(), options);
                Some(pattern.map_err(|_| (1, format!("Bad regular expression: {name}")))?)
            }
            false => None,
        };
        let is_meant = |process: &Process| {
            let program = process.arguments.first().map(|path| shown(path));
            let program = program.unwrap_or_default();
            let program = program.rsplit('/').next().unwrap_or_default();
            // The system keeps only the first 15 letters.
            let full = match program.starts_with(&process.name) {
                true => program,
                false => &process.name,
            };
            match &pattern {
                Some(pattern) => pattern.is_match(full.as_bytes()),
                None if name.is_empty() => true,
                None if ignores_case => full.eq_ignore_ascii_case(name),
                None => full == name || process.name == *name,
            }
        };
        let mut has_any = false;
        for process in &all {
            if process.pid == own
                || user.is_some_and(|user| process.users[0] != user)
                || !is_meant(process)
            {
                continue;
            }
            has_any = true;
            let target = match of_group {
                true => -process.group,
                false => process.pid,
            };
            // SAFETY: The call uses no memory.
            if unsafe { libc::kill(target as i32, signal) } < 0 {
                let err = describe(&io::Error::last_os_error());
                eprintln!("{}({}): {err}", process.name, process.pid);
                status = 1;
                continue;
            }
            if is_verbose {
                eprintln!(
                    "Killed {}({}) with signal {signal}",
                    process.name, process.pid
                );
            }
            hit.push(process.pid);
        }
        if !has_any {
            if !is_quiet {
                eprintln!("{name}: no process found");
            }
            status = 1;
        }
    }
    while waits && !hit.is_empty() {
        // SAFETY: The call uses no memory.
        hit.retain(|pid| unsafe { libc::kill(*pid as i32, 0) } == 0);
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(status)
}

const PSTREE_HELP: &str = "\
Usage: pstree [OPTION]... [PID | USER]
Show the processes as a tree.

  -a, --arguments     with their arguments
  -A, --ascii         lines of ASCII characters
  -c, --compact-not   do not join branches that are the same
  -l, --long          do not cut off long lines
  -n, --numeric-sort  sort by number instead of by name
  -p, --show-pids     with their numbers
  -s, --show-parents  also the parents of the process
  -u, --uid-changes   the user, where it changes
  -U, --unicode       lines of Unicode characters
";

const PSTREE: Known = Known {
    short: "aAclnpsuUTthgGZV",
    long: &[
        ("arguments", 'a'),
        ("ascii", 'A'),
        ("compact-not", 'c'),
        ("compact", 'c'),
        ("long", 'l'),
        ("numeric-sort", 'n'),
        ("show-pids", 'p'),
        ("show-parents", 's'),
        ("uid-changes", 'u'),
        ("unicode", 'U'),
        ("hide-threads", 'T'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

struct Branches {
    children: HashMap<i64, Vec<Process>>,
    arguments: bool,
    numbers: bool,
    joins: bool,
    changes: Option<Names>,
    /// What stands before the only, the first, a middle, the last branch, and beside them.
    lines: [&'static str; 5],
}

impl Branches {
    fn name(&self, process: &Process, parent_user: u32) -> String {
        let mut name = process.name.clone();
        let mut notes = Vec::new();
        if self.numbers && !self.arguments {
            notes.push(process.pid.to_string());
        } else if self.numbers {
            name += &format!(",{}", process.pid);
        }
        let user = process.users[1];
        if let Some(names) = self.changes.as_ref().filter(|_| user != parent_user) {
            notes.push(names.name(user));
        }
        if !notes.is_empty() {
            name += &format!("({})", notes.join(","));
        }
        if self.arguments {
            for argument in process.arguments.iter().skip(1) {
                name += &format!(" {}", shown(argument));
            }
        }
        name
    }

    /// The lines of a process and everything below it, without what stands before them.
    fn draw(&self, process: &Process, parent_user: u32) -> Vec<String> {
        let name = self.name(process, parent_user);
        let none = Vec::new();
        let children = self.children.get(&process.pid).unwrap_or(&none);
        let mut drawn: Vec<(usize, Vec<String>)> = Vec::new();
        for child in children {
            let lines = self.draw(child, process.users[1]);
            let same = drawn.iter_mut().find(|(_, known)| *known == lines);
            match same.filter(|_| self.joins) {
                Some((count, _)) => *count += 1,
                None => drawn.push((1, lines)),
            }
        }
        for (count, lines) in &mut drawn {
            if *count < 2 {
                continue;
            }
            let start = format!("{count}*[");
            let gap = " ".repeat(start.len());
            for (index, line) in lines.iter_mut().enumerate() {
                *line = format!("{}{line}", if index == 0 { &start } else { &gap });
            }
            if let Some(line) = lines.last_mut() {
                *line += "]";
            }
        }
        let [only, first, middle, last, beside] = self.lines;
        let mut lines = Vec::new();
        if self.arguments {
            lines.push(name);
            let total = drawn.len();
            for (index, (_, inside)) in drawn.into_iter().enumerate() {
                let is_last = index + 1 == total;
                let sign = if is_last { last } else { middle };
                let sign: String = sign.chars().skip(1).collect();
                let beside: String = beside.chars().skip(1).collect();
                for (index, line) in inside.into_iter().enumerate() {
                    let start = match (index, is_last) {
                        (0, _) => sign.clone(),
                        (_, true) => " ".repeat(width_of(&beside)),
                        _ => beside.clone(),
                    };
                    lines.push(format!("  {start}{line}"));
                }
            }
            return lines;
        }
        let gap = " ".repeat(width_of(&name));
        let total = drawn.len();
        for (index, (_, inside)) in drawn.into_iter().enumerate() {
            let is_last = index + 1 == total;
            for (row, line) in inside.into_iter().enumerate() {
                let sign = match (row, index) {
                    (0, 0) if total == 1 => only,
                    (0, 0) => first,
                    (0, _) if is_last => last,
                    (0, _) => middle,
                    _ if is_last => "   ",
                    _ => beside,
                };
                let before = if row == 0 && index == 0 { &name } else { &gap };
                lines.push(format!("{before}{sign}{line}"));
            }
        }
        if lines.is_empty() {
            lines.push(name);
        }
        lines
    }
}

pub fn pstree() -> Outcome {
    let Some(found) = options(&PSTREE, "pstree", PSTREE_HELP)? else {
        return Ok(0);
    };
    let has = |wanted| found.options.iter().any(|(letter, _)| *letter == wanted);
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()));
    let is_plain =
        has('A') || !has('U') && locale.is_some_and(|name| name == "C" || name == "POSIX");
    let all = processes::all();
    let mut children: HashMap<i64, Vec<Process>> = HashMap::new();
    for process in &all {
        children
            .entry(process.parent)
            .or_default()
            .push(process.clone());
    }
    if !has('n') {
        for list in children.values_mut() {
            list.sort_by(|a, b| a.name.cmp(&b.name).then(a.pid.cmp(&b.pid)));
        }
    }
    let mut branches = Branches {
        children,
        arguments: has('a'),
        numbers: has('p'),
        joins: !has('c') && !has('p') && !has('a'),
        changes: has('u').then(Names::users),
        lines: match is_plain {
            true => ["---", "-+-", " |-", " `-", " | "],
            false => ["───", "─┬─", " ├─", " └─", " │ "],
        },
    };
    let wanted = found.rest.first().map(|word| shown(word));
    let roots: Vec<Process> = match &wanted {
        None => all
            .iter()
            .filter(|process| process.pid == 1)
            .cloned()
            .collect(),
        Some(text) => match text.parse::<i64>() {
            Ok(pid) => {
                let mut top = all.iter().find(|process| process.pid == pid).cloned();
                while has('s')
                    && let Some(process) = &top
                    && let Some(parent) = all.iter().find(|other| other.pid == process.parent)
                {
                    branches.children.insert(parent.pid, vec![process.clone()]);
                    top = Some(parent.clone());
                }
                top.into_iter().collect()
            }
            Err(_) => {
                let id = Names::users().id(text);
                let id = id.ok_or_else(|| (1, format!("No such user name: {text}")))?;
                let is_own = |pid| {
                    all.iter()
                        .any(|process| process.pid == pid && process.users[0] == id)
                };
                all.iter()
                    .filter(|process| process.users[0] == id && !is_own(process.parent))
                    .cloned()
                    .collect()
            }
        },
    };
    if roots.is_empty() {
        println!("No processes found.");
        return Ok(1);
    }
    let width = match io::stdout().is_terminal() && !has('l') {
        true => terminal::width(),
        false => usize::MAX,
    };
    for (index, root) in roots.iter().enumerate() {
        if index > 0 {
            println!();
        }
        for line in branches.draw(root, root.users[1]) {
            println!("{}", cut(&line, width));
        }
    }
    Ok(0)
}

/// The start of a line that fits into so many columns.
pub fn cut(line: &str, width: usize) -> &str {
    if line.len() <= width {
        return line;
    }
    let mut used = 0;
    for (at, char) in line.char_indices() {
        used += width_of(char.encode_utf8(&mut [0; 4]));
        if used > width {
            return &line[..at];
        }
    }
    line
}

const WATCH_HELP: &str = "\
Usage: watch [OPTION]... COMMAND
Run COMMAND again and again, and show what it writes.

  -b, --beep             a sound when it fails
  -c, --color            show colors
  -d, --differences      highlight what changed
  -e, --errexit          stop when COMMAND fails
  -g, --chgexit          stop when the output changes
  -n, --interval=SECONDS time between two runs (2)
  -q, --equexit=COUNT    stop when the output was the same COUNT times
  -t, --no-title         no line at the top
  -x, --exec             run COMMAND without a shell
";

const WATCH: Known = Known {
    short: "bcCdegn:pq:rtwxhv",
    long: &[
        ("beep", 'b'),
        ("color", 'c'),
        ("no-color", 'C'),
        ("differences", 'd'),
        ("errexit", 'e'),
        ("chgexit", 'g'),
        ("interval=", 'n'),
        ("precise", 'p'),
        ("equexit=", 'q'),
        ("no-rerun", 'r'),
        ("no-title", 't'),
        ("no-wrap", 'w'),
        ("exec", 'x'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: true,
};

/// Removes the sequences for colors.
fn without_colors(text: &str) -> String {
    let mut plain = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("\x1b[") {
        plain += &rest[..at];
        let after = &rest[at + 2..];
        let end = after.find(|char: char| char.is_ascii_alphabetic());
        rest = end.map_or("", |end| &after[end + 1..]);
    }
    plain + rest
}

pub fn watch() -> Outcome {
    let Some(found) = options(&WATCH, "watch", WATCH_HELP)? else {
        return Ok(0);
    };
    let has = |wanted| found.options.iter().any(|(letter, _)| *letter == wanted);
    let value = |wanted| {
        let mut all = found.options.iter().rev();
        let found = all.find(|(letter, _)| *letter == wanted);
        found.map(|(_, value)| shown(value.as_deref().unwrap_or_default()))
    };
    let seconds = match value('n') {
        Some(text) => text
            .replace(',', ".")
            .parse::<f64>()
            .ok()
            .filter(|seconds| seconds.is_finite())
            .ok_or_else(|| (1, format!("failed to parse argument: '{text}'")))?
            .clamp(0.1, 2_678_400.0),
        None => 2.0,
    };
    let limit = value('q').and_then(|text| text.parse::<u64>().ok());
    if found.rest.is_empty() {
        return Err((1, format!("no command given\n{}", WATCH_HELP.trim_end())));
    }
    if !std::env::var("TERM").is_ok_and(|name| !name.is_empty()) {
        eprintln!("Error opening terminal: unknown.");
        return Ok(1);
    }
    let text = shown(&found.rest.join(&b' '));
    let keys = terminal::Keys::new().ok();
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let (mut before, mut same) = (None::<String>, 0);
    loop {
        let started = Instant::now();
        let mut child = match has('x') {
            true => command(&found.rest),
            false => {
                let mut shell = Command::new("sh");
                shell.arg("-c").arg(&text);
                shell
            }
        };
        let output = child
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|err| {
                (
                    127,
                    format!("unable to execute '{text}': {}", describe(&err)),
                )
            })?;
        let mut answer = shown(&output.stdout) + &shown(&output.stderr);
        if !has('c') {
            answer = without_colors(&answer);
        }
        let (rows, columns) = terminal::size(1).unwrap_or((24, 80));
        let mut screen = String::from("\x1b[H\x1b[2J");
        let mut room = rows;
        if !has('t') {
            let now = dates::now();
            let date = dates::format(b"%a %b %e %H:%M:%S %Y", now, &dates::parts(now, false));
            let right = format!("{}: {}", host.trim(), shown(&date));
            let left = format!("Every {seconds:.1}s: {text}");
            let left = cut(&left, columns.saturating_sub(right.len() + 1));
            let gap = columns.saturating_sub(width_of(left) + right.len());
            screen += &format!("{left}{}{right}\r\n\r\n", " ".repeat(gap));
            room = room.saturating_sub(2);
        }
        let old: Vec<&str> = before.as_deref().unwrap_or_default().lines().collect();
        let shown_lines: Vec<String> = answer
            .lines()
            .take(room)
            .enumerate()
            .map(|(index, line)| {
                let line = match has('c') {
                    true => line,
                    false => cut(line, columns),
                };
                let is_new = before.is_some() && old.get(index).is_none_or(|old| *old != line);
                match has('d') && is_new {
                    true => format!("\x1b[7m{line}\x1b[27m"),
                    false => line.to_owned(),
                }
            })
            .collect();
        screen += &shown_lines.join("\r\n");
        let mut out = io::stdout().lock();
        let written = out.write_all(screen.as_bytes()).and_then(|()| out.flush());
        written.map_err(|err| (1, describe(&err)))?;
        drop(out);
        if !output.status.success() {
            if has('b') {
                print!("\x07");
            }
            if has('e') {
                println!();
                let status = output.status;
                let code = status.code().or(status.signal().map(|signal| 128 + signal));
                return Ok(code.unwrap_or(1) as u8);
            }
        }
        let is_same = before.as_ref() == Some(&answer);
        same = if is_same { same + 1 } else { 0 };
        if has('g') && before.is_some() && !is_same || limit.is_some_and(|limit| same >= limit) {
            println!();
            return Ok(0);
        }
        before = Some(answer);
        let end = started + Duration::from_secs_f64(seconds);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let Some(keys) = &keys else {
                std::thread::sleep(left);
                break;
            };
            match keys.next(left.as_millis() as u64) {
                Some(b'q') => {
                    println!();
                    return Ok(0);
                }
                Some(b' ') => break,
                Some(_) => {}
                None if Instant::now() >= end => break,
                // The input has ended.
                None => std::thread::sleep(end.saturating_duration_since(Instant::now())),
            }
        }
    }
}
