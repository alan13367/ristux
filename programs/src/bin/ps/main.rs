//! Shows processes, like the `ps` of procps: with the options of UNIX (`-ef`), of BSD
//! (`aux`), and long ones.

use std::{env, io::IsTerminal, process::ExitCode};

use ristux_programs::{
    end_with_reader,
    format::width_of,
    processes::{self, Names, Process},
};

mod columns;

use columns::{Column, Key, System, as_tree, find};
use serde_json::Value;

const USAGE: &str = "
Usage:
 ps [options]

 Try 'ps --help <simple|list|output|threads|misc|all>'
  or 'ps --help <s|l|o|t|m|a>'
 for additional help text.

For more details see ps(1).
";

const HELP: &str = "
Usage:
 ps [options]

Basic options:
 -A, -e               all processes
 -a                   all with tty, except session leaders
  a                   all with tty, including other users
 -d                   all except session leaders
 -N, --deselect       negate selection
  r                   only running processes
  T                   all processes on this terminal
  x                   processes without controlling ttys

Selection by list:
 -C <command>         command name
 -G, --Group <GID>    real group id or name
 -g, --group <group>  session or effective group name
 -p, p, --pid <PID>   process id
        --ppid <PID>  parent process id
 -q, q, --quick-pid <PID>
                      process id
 -s, --sid <session>  session id
 -t, t, --tty <tty>   terminal
 -u, U, --user <UID>  effective user id or name
 -U, --User <UID>     real user id or name

Output formats:
 -F                   extra full
 -f                   full-format, including command lines
  f, --forest         ascii art process tree
     --json           as JSON, with the names of the columns
 -H                   show process hierarchy
 -j                   jobs format
  j                   BSD job control format
 -l                   long format
  l                   BSD long format
 -o, o, --format <format>
                      user-defined format
  s                   signal format
  u                   user-oriented format
  v                   virtual memory format
 -y                   do not show flags, show rss vs. addr (used with -l)
 -L, -T               show threads

Miscellaneous options:
 -c                   show scheduling class with -l option
  c                   show true command name
  e                   show the environment after command
  k, --sort           specify sort order as: [+|-]key[,[+|-]key[,...]]
  L                   show format specifiers
  S, --cumulative     include some dead child process data
 -w, w                unlimited output width
     --cols, --columns, --width <num>
                      set screen width
  h, --no-headers     no header at all
 -V, V, --version     display version information and exit
     --help           display this help and exit

For more details see ps(1).
";

/// Processes with one of these are shown.
enum Wanted {
    Pid(Vec<i64>),
    Parent(Vec<i64>),
    Session(Vec<i64>),
    Name(Vec<String>),
    User(Vec<u32>),
    RealUser(Vec<u32>),
    Group(Vec<u32>),
    RealGroup(Vec<u32>),
    /// Without one for `?`.
    Terminal(Vec<Option<String>>),
}

impl Wanted {
    fn has(&self, process: &Process) -> bool {
        match self {
            Self::Pid(list) => list.contains(&process.pid),
            Self::Parent(list) => list.contains(&process.parent),
            Self::Session(list) => list.contains(&process.session),
            // The kernel keeps only 15 letters.
            Self::Name(list) => list.iter().any(|name| {
                let short: String = name.chars().take(15).collect();
                process.name == short
            }),
            Self::User(list) => list.contains(&process.users[1]),
            Self::RealUser(list) => list.contains(&process.users[0]),
            Self::Group(list) => list.contains(&process.groups[1]),
            Self::RealGroup(list) => list.contains(&process.groups[0]),
            Self::Terminal(list) => list.contains(&processes::terminal_name(process.terminal)),
        }
    }
}

#[derive(Default)]
struct Request {
    wanted: Vec<Wanted>,
    all: bool,
    with_terminal: bool,
    no_leaders: bool,
    of_others: bool,
    without_terminal: bool,
    is_inverse: bool,
    only_running: bool,
    /// `f`, `F`, `j`, `l` of UNIX, and `u`, `j`, `l`, `v`, `s` of BSD.
    unix: Vec<char>,
    bsd: Option<char>,
    /// Whether there is any option of BSD, which changes what is usual.
    is_bsd: bool,
    chosen: Vec<(Column, Option<String>, String)>,
    has_threads: bool,
    is_short_long: bool,
    has_class: bool,
    is_tree: bool,
    is_indented: bool,
    no_titles: bool,
    order: Vec<(bool, Column)>,
    wide: usize,
    width: Option<usize>,
    adds_children: bool,
    shows_environment: bool,
    only_names: bool,
    is_json: bool,
}

/// A message, and whether the usage follows it.
struct Failure(String);

type Answer<T> = Result<T, Failure>;

fn failure<T>(message: impl Into<String>) -> Answer<T> {
    Err(Failure(message.into()))
}

fn split(list: &str) -> impl Iterator<Item = &str> {
    list.split([',', ' ', '\t', '\n'])
        .filter(|part| !part.is_empty())
}

fn numbers(list: &str) -> Answer<Vec<i64>> {
    let numbers: Option<Vec<i64>> = split(list).map(|part| part.parse().ok()).collect();
    match numbers {
        Some(numbers) if !numbers.is_empty() => Ok(numbers),
        Some(_) => failure("list of process IDs must follow -p"),
        None => failure("process ID list syntax error"),
    }
}

fn ids(list: &str, names: &Names, kind: &str) -> Answer<Vec<u32>> {
    let ids: Option<Vec<u32>> = split(list).map(|part| names.id(part)).collect();
    ids.ok_or_else(|| Failure(format!("{kind} name does not exist")))
}

fn terminals(list: &str) -> Answer<Vec<Option<String>>> {
    let names = split(list).map(|name| match name.strip_prefix("/dev/").unwrap_or(name) {
        "?" | "-" => None,
        name if name.bytes().all(|byte| byte.is_ascii_digit()) => Some(format!("tty{name}")),
        name => Some(name.into()),
    });
    let names: Vec<Option<String>> = names.collect();
    let exists = |name: &String| std::path::Path::new("/dev").join(name).exists();
    match names.iter().flatten().all(exists) {
        true => Ok(names),
        false => failure("TTY could not be found"),
    }
}

impl Request {
    /// Reads such as `pid,comm=NAME`, or `user:20`. A title goes on until the end.
    fn choose(&mut self, format: &str) -> Answer<()> {
        let mut rest = format;
        while !rest.is_empty() {
            let end = rest.find([',', ' ', '\t', '=']).unwrap_or(rest.len());
            let (name, after) = rest.split_at(end);
            let title = after.strip_prefix('=');
            rest = if title.is_some() {
                ""
            } else {
                after.get(1..).unwrap_or("")
            };
            if name.is_empty() {
                continue;
            }
            // `-o pid=,comm=` has titles that are empty and not `,comm=`.
            let title = match title {
                Some(title) if title.starts_with(',') => {
                    rest = &title[1..];
                    Some("")
                }
                title => title,
            };
            let (name, width) = match name.split_once(':') {
                Some((name, width)) => (name, width.parse().ok()),
                None => (name, None),
            };
            let Some(mut column) = find(name) else {
                return failure(format!("unknown user-defined format specifier \"{name}\""));
            };
            let title = title.map(String::from);
            column.width = width.unwrap_or(column.width.max(title.as_ref().map_or(0, String::len)));
            self.chosen.push((column, title, name.into()));
        }
        Ok(())
    }

    fn sort_by(&mut self, keys: &str) -> Answer<()> {
        for key in split(keys) {
            let is_reverse = key.starts_with('-');
            let name = key.trim_start_matches(['+', '-']);
            // The letters that BSD has for some.
            let name = match name {
                "p" => "pid",
                "P" => "ppid",
                "u" => "user",
                "U" => "uid",
                "r" => "rss",
                "v" => "vsz",
                "T" => "start_time",
                "C" => "pcpu",
                "t" => "tty",
                name => name,
            };
            let Some(column) = find(name) else {
                return failure("unknown sort specifier");
            };
            self.order.push((is_reverse, column));
        }
        Ok(())
    }

    fn read(&mut self, args: &[String], system: &System) -> Answer<Option<ExitCode>> {
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if let Some(long) = arg.strip_prefix("--") {
                let (name, own) = match long.split_once('=') {
                    Some((name, value)) => (name, Some(String::from(value))),
                    None => (long, None),
                };
                let mut value = || {
                    let value = own.clone().or_else(|| args.next().cloned());
                    value.ok_or_else(|| Failure("option requires an argument".into()))
                };
                match name {
                    "help" => {
                        print!("{HELP}");
                        return Ok(Some(ExitCode::SUCCESS));
                    }
                    "version" | "info" => {
                        println!("ps from Ristux {}", env!("CARGO_PKG_VERSION"));
                        return Ok(Some(ExitCode::SUCCESS));
                    }
                    "pid" | "quick-pid" => self.wanted.push(Wanted::Pid(numbers(&value()?)?)),
                    "ppid" => self.wanted.push(Wanted::Parent(numbers(&value()?)?)),
                    "sid" => self.wanted.push(Wanted::Session(numbers(&value()?)?)),
                    "tty" => self.wanted.push(Wanted::Terminal(terminals(&value()?)?)),
                    "user" => {
                        let users = ids(&value()?, &system.users, "user")?;
                        self.wanted.push(Wanted::User(users));
                    }
                    "User" => {
                        let users = ids(&value()?, &system.users, "user")?;
                        self.wanted.push(Wanted::RealUser(users));
                    }
                    "group" => {
                        let groups = ids(&value()?, &system.groups, "group")?;
                        self.wanted.push(Wanted::Group(groups));
                    }
                    "Group" => {
                        let groups = ids(&value()?, &system.groups, "group")?;
                        self.wanted.push(Wanted::RealGroup(groups));
                    }
                    "format" => self.choose(&value()?)?,
                    "sort" => self.sort_by(&value()?)?,
                    "cols" | "columns" | "width" => self.width = value()?.parse().ok(),
                    "rows" | "lines" => drop(value()?),
                    "deselect" => self.is_inverse = true,
                    "json" => self.is_json = true,
                    "forest" => self.is_tree = true,
                    "cumulative" => self.adds_children = true,
                    "headers" | "heading" | "headings" => self.no_titles = false,
                    "no-headers" | "no-heading" | "no-headings" | "noheaders" | "noheader"
                    | "noheading" | "noheadings" => self.no_titles = true,
                    _ => return failure("unknown gnu long option"),
                }
                continue;
            }
            if let Some(letters) = arg.strip_prefix('-')
                && !letters.is_empty()
            {
                if letters.bytes().all(|byte| byte.is_ascii_digit()) {
                    self.wanted.push(Wanted::Pid(numbers(letters)?));
                    continue;
                }
                self.read_unix(letters, &mut args, system)?;
                continue;
            }
            if arg.starts_with(|first: char| first.is_ascii_digit()) {
                self.is_bsd = true;
                self.wanted.push(Wanted::Pid(numbers(arg)?));
                continue;
            }
            if let Some(code) = self.read_bsd(arg, &mut args, system)? {
                return Ok(Some(code));
            }
        }
        Ok(None)
    }

    fn read_unix<'a>(
        &mut self,
        letters: &str,
        args: &mut impl Iterator<Item = &'a String>,
        system: &System,
    ) -> Answer<()> {
        for (at, letter) in letters.char_indices() {
            let mut value = |what: &str| {
                let own = &letters[at + letter.len_utf8()..];
                match own.is_empty() {
                    false => Ok(String::from(own)),
                    true => args.next().cloned().ok_or_else(|| Failure(what.into())),
                }
            };
            match letter {
                'A' | 'e' => self.all = true,
                'a' => self.with_terminal = true,
                'd' => self.no_leaders = true,
                'N' => self.is_inverse = true,
                'f' | 'F' | 'j' | 'l' => self.unix.push(letter),
                'y' => self.is_short_long = true,
                'c' => self.has_class = true,
                'L' | 'T' => self.has_threads = true,
                'H' => self.is_indented = true,
                'w' => self.wide += 1,
                'm' | 'M' | 'P' | 'Z' => {}
                'V' => {
                    println!("ps from Ristux {}", env!("CARGO_PKG_VERSION"));
                    std::process::exit(0);
                }
                'p' | 'q' => {
                    let list = value("list of process IDs must follow -p")?;
                    self.wanted.push(Wanted::Pid(numbers(&list)?));
                    return Ok(());
                }
                's' => {
                    let list = value("list of session IDs must follow -s")?;
                    self.wanted.push(Wanted::Session(numbers(&list)?));
                    return Ok(());
                }
                'C' => {
                    let list = value("list of command names must follow -C")?;
                    let names = split(&list).map(String::from).collect();
                    self.wanted.push(Wanted::Name(names));
                    return Ok(());
                }
                'u' | 'U' => {
                    let list = value("list of users must follow -u")?;
                    let users = ids(&list, &system.users, "user")?;
                    self.wanted.push(match letter {
                        'u' => Wanted::User(users),
                        _ => Wanted::RealUser(users),
                    });
                    return Ok(());
                }
                'G' => {
                    let list = value("list of real groups must follow -G")?;
                    let groups = ids(&list, &system.groups, "group")?;
                    self.wanted.push(Wanted::RealGroup(groups));
                    return Ok(());
                }
                'g' => {
                    let list =
                        value("list of session leaders OR effective group names must follow -g")?;
                    self.wanted.push(match numbers(&list) {
                        Ok(sessions) => Wanted::Session(sessions),
                        Err(_) => Wanted::Group(ids(&list, &system.groups, "group")?),
                    });
                    return Ok(());
                }
                't' => {
                    let list = value("list of terminals (pty, tty...) must follow -t")?;
                    self.wanted.push(Wanted::Terminal(terminals(&list)?));
                    return Ok(());
                }
                'o' | 'O' => {
                    let list = value("format specification must follow -o")?;
                    return self.choose_with(letter, &list);
                }
                _ => return failure("unsupported SysV option"),
            }
        }
        Ok(())
    }

    fn choose_with(&mut self, letter: char, list: &str) -> Answer<()> {
        if letter == 'O' {
            self.choose("pid")?;
        }
        self.choose(list)?;
        if letter == 'O' {
            self.choose("s,tname,time,command")?;
        }
        Ok(())
    }

    fn read_bsd<'a>(
        &mut self,
        letters: &str,
        args: &mut impl Iterator<Item = &'a String>,
        system: &System,
    ) -> Answer<Option<ExitCode>> {
        self.is_bsd = true;
        for (at, letter) in letters.char_indices() {
            let mut value = |what: &str| {
                let own = &letters[at + letter.len_utf8()..];
                match own.is_empty() {
                    false => Ok(String::from(own)),
                    true => args.next().cloned().ok_or_else(|| Failure(what.into())),
                }
            };
            match letter {
                'a' => self.of_others = true,
                'x' => self.without_terminal = true,
                'g' => {}
                'r' => self.only_running = true,
                'u' | 'j' | 'l' | 'v' | 's' | 'X' => self.bsd = Some(letter),
                'f' => self.is_tree = true,
                'c' => self.only_names = true,
                'e' => self.shows_environment = true,
                'S' => self.adds_children = true,
                'h' => self.no_titles = true,
                'w' => self.wide += 1,
                'n' | 'm' | 'H' | 'Z' | 'M' => {}
                'T' => {
                    let own = Process::read("self").map_or(0, |own| own.terminal);
                    let name = processes::terminal_name(own);
                    self.wanted.push(Wanted::Terminal(vec![name]));
                }
                'V' => {
                    println!("ps from Ristux {}", env!("CARGO_PKG_VERSION"));
                    return Ok(Some(ExitCode::SUCCESS));
                }
                'L' => {
                    for name in NAMES.split_whitespace() {
                        if let Some(column) = find(name) {
                            println!("{name:<12} {:<8}", column.title);
                        }
                    }
                    return Ok(Some(ExitCode::SUCCESS));
                }
                'p' | 'q' => {
                    let list = value("list of process IDs must follow p")?;
                    self.wanted.push(Wanted::Pid(numbers(&list)?));
                    return Ok(None);
                }
                'U' => {
                    let list = value("list of users must follow U")?;
                    let users = ids(&list, &system.users, "user")?;
                    self.wanted.push(Wanted::User(users));
                    return Ok(None);
                }
                't' => {
                    let list = value("list of terminals must follow t")?;
                    self.wanted.push(Wanted::Terminal(terminals(&list)?));
                    return Ok(None);
                }
                'k' => {
                    self.sort_by(&value("long sort specification must follow 'k'")?)?;
                    return Ok(None);
                }
                'o' | 'O' => {
                    let list = value("format specification must follow o")?;
                    self.choose_with(letter, &list)?;
                    return Ok(None);
                }
                _ => return failure("unsupported option (BSD syntax)"),
            }
        }
        Ok(None)
    }

    fn selects(&self, process: &Process, own: &Process) -> bool {
        let is_simple = self.wanted.is_empty()
            && !(self.all || self.with_terminal || self.no_leaders)
            && !(self.of_others || self.without_terminal);
        let is_leader = process.pid == process.session;
        let is_own = process.users[1] == own.users[1];
        let is_selected = if is_simple && !self.is_bsd {
            is_own && process.terminal == own.terminal
        } else if is_simple {
            is_own && process.terminal != 0
        } else {
            self.all
                || self.with_terminal && process.terminal != 0 && !is_leader
                || self.no_leaders && !is_leader
                || self.wanted.iter().any(|wanted| wanted.has(process))
                || (self.of_others || self.without_terminal)
                    && (self.of_others || is_own)
                    && (self.without_terminal || process.terminal != 0)
        };
        is_selected != self.is_inverse && (!self.only_running || matches!(process.state, 'R' | 'D'))
    }

    /// The names of the columns, if the user did not choose any.
    fn usual(&self) -> String {
        if let Some(letter) = self.bsd {
            return String::from(match letter {
                'u' => "user,pid,pcpu,pmem,vsz,rss,tname,stat,start_time,bsdtime,args",
                'j' => "ppid,pid,pgid,sid,tname,tpgid,stat,uid,bsdtime,args",
                'l' => "f,uid,pid,ppid,priority,ni,vsz,rss,wchan,stat,tname,bsdtime,args",
                'v' => "pid,tname,stat,bsdtime,maj_flt,trs,drs,rss,pmem,args",
                's' => "uid,pid,pending,blocked,ignored,caught,stat,tname,bsdtime,args",
                _ => "pid,tname,stat,bsdtime,args",
            });
        }
        if self.unix.is_empty() {
            return String::from(match (self.is_bsd, self.has_threads, self.has_class) {
                (true, ..) => "pid,tname,stat,bsdtime,args",
                (_, true, _) => "pid,lwp,tname,time,ucmd",
                (_, _, true) => "pid,class,pri,tname,time,ucmd",
                _ => "pid,tname,time,ucmd",
            });
        }
        let has = |letter| self.unix.contains(&letter);
        let (is_long, is_extra) = (has('l'), has('F'));
        let is_full = has('f') || is_extra;
        let mut names = Vec::new();
        if is_long {
            names.extend(if self.is_short_long {
                &["s"][..]
            } else {
                &["f", "s"]
            });
        }
        if is_long || is_full {
            names.push(if is_full { "UID" } else { "uid" });
        }
        names.push("pid");
        if is_long || is_full {
            names.push("ppid");
        }
        if has('j') {
            names.extend(["pgid", "sid"]);
        }
        if self.has_threads {
            names.push("lwp");
        }
        if is_long || is_full {
            names.push(if self.has_class { "class" } else { "c" });
        }
        if self.has_threads && is_full {
            names.push("nlwp");
        }
        if is_long {
            names.extend(["opri", "ni"]);
            names.extend(if self.is_short_long {
                &["rss", "sz"][..]
            } else {
                &["addr_sz"]
            });
            names.push("wchan");
        }
        if is_extra {
            names.extend(if is_long {
                &["rss", "psr"][..]
            } else {
                &["sz", "rss", "psr"]
            });
        }
        if is_full {
            names.push("stime");
        }
        names.extend(["tname", "time", if is_full { "cmd" } else { "ucmd" }]);
        names.join(",")
    }
}

const NAMES: &str = "%cpu %mem args blocked bsdstart bsdtime c caught cgroup class cls cmd comm \
    command cp cpuid cputime cputimes drs egid egroup etime etimes euid euser exe f flag flags \
    fname fsuid fuid gid group ignored intpri label longtname lstart lwp maj_flt majflt min_flt \
    minflt ni nice nlwp opri pagein pcpu pending pgid pgrp pid pmem policy ppid pri priority psr \
    rgid rgroup rss rssize rsz rtprio ruid ruser s sched sess session sgid sid sig sigcatch \
    sigignore sigmask size spid start start_time stat state stime suid svgid svuid sz tgid \
    thcount tid time times tname tpgid trs tt tty tty8 ucmd ucomm uid uname user util vsize vsz \
    wchan";

/// At most `width` letters.
fn cut(text: &str, width: usize) -> &str {
    text.char_indices()
        .nth(width)
        .map_or(text, |(end, _)| &text[..end])
}

fn print(request: &mut Request, system: &System, found: Vec<Process>) {
    let columns = std::mem::take(&mut request.chosen);
    let rows: Vec<(Process, Vec<bool>)> = match request.is_tree || request.is_indented {
        true => as_tree(found, request.is_tree),
        false => found.into_iter().map(|process| (process, vec![])).collect(),
    };
    // Users with long names, sockets, and big numbers move the rest of the line, as elsewhere.
    let terminal_width = || {
        // SAFETY: The call fills in the size, for which there is room.
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        let is_known = unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut size) } == 0;
        if is_known && size.ws_col > 0 {
            size.ws_col.into()
        } else {
            80
        }
    };
    let chosen = request
        .width
        .or_else(|| env::var("COLUMNS").ok()?.parse().ok());
    let width = match (chosen, request.wide) {
        (_, 2..) => usize::MAX,
        (Some(width), 1) => width.max(132),
        (Some(width), _) => width,
        (None, _) if !std::io::stdout().is_terminal() => usize::MAX,
        (None, 1) => terminal_width().max(132),
        (None, _) => terminal_width(),
    };
    let mut lines = Vec::new();
    let show = |cells: Vec<String>| {
        let mut line = String::new();
        let count = columns.len();
        for (index, ((column, _, _), cell)) in columns.iter().zip(cells).enumerate() {
            let room = column.width.saturating_sub(width_of(&cell));
            let fill = " ".repeat(room);
            if index > 0 {
                line.push(' ');
            }
            if column.is_right {
                line += &fill;
            }
            line += &cell;
            if !column.is_right && index + 1 < count {
                line += &fill;
            }
        }
        String::from(cut(&line, width))
    };
    let title = |(column, title, _): &(Column, Option<String>, String)| match title {
        Some(title) => title.clone(),
        None => column.title.into(),
    };
    if request.is_json {
        let object = |(process, _): &(Process, _)| {
            let field = |(column, title, name): &(Column, Option<String>, String)| {
                let (text, key) = (column.value)(process, system);
                let title = title.clone().filter(|title| !title.is_empty());
                (title.unwrap_or_else(|| name.clone()), as_json(&text, &key))
            };
            columns.iter().map(field).collect::<serde_json::Map<_, _>>()
        };
        let list: Vec<_> = rows.iter().map(object).collect();
        println!("{}", serde_json::json!(list));
        return;
    }
    let titles: Vec<String> = columns.iter().map(title).collect();
    if !request.no_titles && titles.iter().any(|title| !title.is_empty()) {
        lines.push(show(titles));
    }
    for (process, levels) in &rows {
        let prefix = match levels.split_last() {
            None => String::new(),
            Some(_) if !request.is_tree => "  ".repeat(levels.len()),
            Some((_, above)) => {
                let above = above
                    .iter()
                    .map(|goes_on| if *goes_on { " |  " } else { "    " });
                above.collect::<String>() + " \\_ "
            }
        };
        let cells = columns
            .iter()
            .enumerate()
            .map(|(index, (column, _, name))| {
                let (mut cell, _) = (column.value)(process, system);
                let is_name = matches!(
                    name.as_str(),
                    "args" | "command" | "cmd" | "comm" | "ucmd" | "ucomm"
                );
                if is_name {
                    cell = format!("{prefix}{cell}");
                }
                let is_last = index + 1 == columns.len();
                let is_user = matches!(
                    name.as_str(),
                    "user" | "uname" | "euser" | "ruser" | "UID" | "group" | "egroup" | "rgroup"
                );
                if is_user && width_of(&cell) > column.width {
                    cell = format!("{}+", cut(&cell, column.width - 1));
                } else if !is_last && !column.is_right {
                    cell = cut(&cell, column.width).into();
                }
                cell
            });
        lines.push(show(cells.collect()));
    }
    for line in lines {
        println!("{line}");
    }
}

/// Numbers as such, and nothing where the table has a sign for it.
fn as_json(text: &str, key: &Key) -> Value {
    let text = text.trim();
    let is_number = matches!(key, Key::Number(_));
    match (text, text.parse::<i64>(), text.parse::<f64>()) {
        ("?" | "-" | "", ..) => Value::Null,
        (_, Ok(number), _) if is_number => number.into(),
        (_, _, Ok(number)) if is_number => number.into(),
        _ => text.into(),
    }
}

fn main() -> ExitCode {
    end_with_reader();
    let mut system = System::new();
    let args: Vec<String> = env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let mut request = Request::default();
    match request.read(&args, &system) {
        Ok(None) => {}
        Ok(Some(code)) => return code,
        Err(Failure(message)) => {
            eprint!("error: {message}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    }
    if request.chosen.is_empty() {
        let usual = match request.is_json {
            true => "pid,ppid,user,stat,pcpu,pmem,rss,etimes,tty,args".to_owned(),
            false => request.usual(),
        };
        if let Err(Failure(message)) = request.choose(&usual) {
            eprintln!("error: {message}");
            return ExitCode::FAILURE;
        }
    }
    system.adds_children = request.adds_children;
    system.shows_environment = request.shows_environment;
    system.only_names = request.only_names;
    let own = Process::read("self").unwrap_or_default();
    let mut found = processes::all();
    found.retain(|process| request.selects(process, &own));
    let order = std::mem::take(&mut request.order);
    found.sort_by(|one, other| {
        let mut orders = order.iter().map(|(is_reverse, column)| {
            let key = |process| (column.value)(process, &system).1;
            let order = key(one).compare(&key(other));
            if *is_reverse { order.reverse() } else { order }
        });
        orders
            .find(|order| order.is_ne())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let is_empty = found.is_empty();
    print(&mut request, &system, found);
    ExitCode::from(u8::from(is_empty))
}
