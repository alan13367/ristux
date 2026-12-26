//! Commands about files and the system: `chvt`, `flock`, `setsid`, `mountpoint`, `getent`, `lscpu`, and
//! `strings`.

use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    net::{IpAddr, ToSocketAddrs},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, OpenOptionsExt},
            process::{CommandExt, ExitStatusExt},
        },
    },
    process::ExitStatus,
    time::{Duration, Instant},
};

use ristux_programs::{args::Known, describe, path};

use crate::{Outcome, command, options, shown};

fn code_of(status: ExitStatus) -> u8 {
    let code = status.code().or(status.signal().map(|signal| 128 + signal));
    code.unwrap_or(1) as u8
}

/// The message of a command that could not start.
fn not_started(words: &[Vec<u8>], err: &io::Error) -> String {
    let name = words.first().map(|word| shown(word)).unwrap_or_default();
    format!("failed to execute {name}: {}", describe(err))
}

const FLOCK_HELP: &str = "\
Usage: flock [OPTION]... FILE|DIRECTORY COMMAND [ARGUMENT]...
       flock [OPTION]... FILE|DIRECTORY -c COMMAND
       flock [OPTION]... NUMBER
Lock a file while a command runs, or lock an open file of the shell.

  -s, --shared             others can have a shared lock too
  -x, -e, --exclusive      nobody else has a lock (default)
  -u, --unlock             remove a lock
  -n, --nonblock           fail instead of waiting
  -w, --timeout SECONDS    wait only so long
  -E, --conflict-exit-code NUMBER  the exit status when that fails (1)
  -o, --close              the command does not get the open file
  -c, --command COMMAND    run COMMAND with the shell
  -F, --no-fork            become the command instead of starting it
      --verbose            say more
";

const FLOCK: Known = Known {
    short: "sxeunw:E:oc:FhV",
    long: &[
        ("shared", 's'),
        ("exclusive", 'x'),
        ("unlock", 'u'),
        ("nonblock", 'n'),
        ("nb", 'n'),
        ("timeout=", 'w'),
        ("wait=", 'w'),
        ("conflict-exit-code=", 'E'),
        ("close", 'o'),
        ("command=", 'c'),
        ("no-fork", 'F'),
        ("verbose", '\u{3}'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: true,
};

pub fn flock() -> Outcome {
    const BAD_USAGE: u8 = 64;
    const BAD_FILE: u8 = 65;
    const NO_INPUT: u8 = 66;
    const NOT_AVAILABLE: u8 = 69;
    let more = "Try 'flock --help' for more information.";
    let Some(found) = options(&FLOCK, "flock", FLOCK_HELP).map_err(|(_, err)| (BAD_USAGE, err))?
    else {
        return Ok(0);
    };
    let (mut kind, mut waits, mut limit, mut conflict) = (libc::LOCK_EX, true, None, 1);
    let (mut closes, mut becomes, mut is_verbose) = (false, false, false);
    for (letter, value) in found.options {
        let text = shown(&value.unwrap_or_default());
        match letter {
            's' => kind = libc::LOCK_SH,
            'x' | 'e' => kind = libc::LOCK_EX,
            'u' => kind = libc::LOCK_UN,
            'n' => waits = false,
            'w' => {
                let seconds = text.parse::<f64>().ok();
                let seconds = seconds.filter(|seconds| (0.0..1e9).contains(seconds));
                let seconds = seconds
                    .ok_or_else(|| (BAD_USAGE, format!("invalid timeout value: '{text}'")))?;
                limit = Some(Duration::from_secs_f64(seconds));
            }
            'E' => {
                conflict = text
                    .parse()
                    .map_err(|_| (BAD_USAGE, format!("invalid exit code: '{text}'")))?;
            }
            'o' => closes = true,
            'F' => becomes = true,
            'c' => return Err((BAD_USAGE, format!("-c needs a file before it\n{more}"))),
            '\u{3}' => is_verbose = true,
            _ => {}
        }
    }
    let Some((name, words)) = found.rest.split_first() else {
        return Err((BAD_USAGE, format!("not enough arguments\n{more}")));
    };
    let mut words = words.to_vec();
    let mut opened = None;
    let file = if words.is_empty() {
        let text = shown(name);
        let number = text.parse::<i32>().ok().filter(|number| *number >= 0);
        number.ok_or_else(|| (BAD_USAGE, format!("bad file descriptor: '{text}'")))?
    } else {
        if words[0] == b"-c" || words[0] == b"--command" {
            if words.len() != 2 {
                let text = format!("{} requires exactly one command argument", shown(&words[0]));
                return Err((BAD_USAGE, text));
            }
            let shell = std::env::var("SHELL")
                .ok()
                .filter(|shell| !shell.is_empty());
            let shell = shell.unwrap_or_else(|| String::from("/bin/sh"));
            words = vec![shell.into_bytes(), b"-c".to_vec(), words[1].clone()];
        }
        let place = path(name);
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CREAT | libc::O_NOCTTY)
            .mode(0o666)
            .open(&place)
            // A directory exists already.
            .or_else(|_| fs::File::open(&place))
            .map_err(|err| {
                let text = format!("cannot open lock file {}: {}", shown(name), describe(&err));
                (NO_INPUT, text)
            })?;
        opened.insert(file).as_raw_fd()
    };
    let started = Instant::now();
    loop {
        // Waiting with a limit means asking again and again.
        let flag = match waits && limit.is_none() {
            true => 0,
            false => libc::LOCK_NB,
        };
        // SAFETY: The call uses no memory.
        if unsafe { libc::flock(file, kind | flag) } == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => {
                if !waits || limit.is_none_or(|limit| started.elapsed() >= limit) {
                    if is_verbose {
                        let text = match waits {
                            true => "timeout while waiting to get lock",
                            false => "failed to get lock",
                        };
                        eprintln!("flock: {text}");
                    }
                    return Ok(conflict);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => return Err((BAD_FILE, format!("{}: {}", shown(name), describe(&err)))),
        }
    }
    if is_verbose {
        let seconds = started.elapsed().as_secs_f64();
        println!("flock: getting lock took {seconds:.6} seconds");
    }
    if words.is_empty() {
        return Ok(0);
    }
    if is_verbose {
        println!("flock: executing {}", shown(&words[0]));
    }
    if !closes {
        // SAFETY: The call uses no memory. The command keeps the lock with the file.
        unsafe { libc::fcntl(file, libc::F_SETFD, 0) };
    }
    let mut command = command(&words);
    if becomes {
        let err = command.exec();
        return Err((NOT_AVAILABLE, not_started(&words, &err)));
    }
    let status = command.status();
    let status = status.map_err(|err| (NOT_AVAILABLE, not_started(&words, &err)))?;
    Ok(code_of(status))
}

const CHVT_HELP: &str = "\
Usage: chvt [OPTION] N
Bring virtual console N to the front. 1 to 6 are terminals, and 7 is the desktop.

  -w, --wait       wait until it is there
  -h, --help       show this help
  -V, --version    show the version

Ctrl+Alt+F1 and so on do the same. Everybody can do it from the console in front, and
root from everywhere.
";

const CHVT: Known = Known {
    short: "whV",
    long: &[("wait", 'w'), ("help", '\u{1}'), ("version", '\u{2}')],
    stops_early: false,
};

pub fn chvt() -> Outcome {
    const VT_ACTIVATE: libc::c_ulong = 0x5606;
    const VT_WAITACTIVE: libc::c_ulong = 0x5607;
    let Some(found) = options(&CHVT, "chvt", CHVT_HELP)? else {
        return Ok(0);
    };
    let [number] = &*found.rest else {
        let more = "Try 'chvt --help' for more information.";
        return Err((1, format!("this needs the number of a console\n{more}")));
    };
    let number = shown(number);
    let console: libc::c_ulong = number
        .parse()
        .map_err(|_| (1, format!("not a number: '{number}'")))?;
    // In a window or over the network, the own terminal is no console.
    let mut result = Err(io::Error::from_raw_os_error(libc::ENOTTY));
    for place in ["/dev/tty", "/dev/tty0"] {
        result = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY)
            .open(place)
            .and_then(|terminal| {
                let ask = |request: libc::c_ulong| {
                    // SAFETY: These requests take a number.
                    match unsafe { libc::ioctl(terminal.as_raw_fd(), request as _, console) } {
                        0.. => Ok(()),
                        _ => Err(io::Error::last_os_error()),
                    }
                };
                ask(VT_ACTIVATE)?;
                match found.options.iter().any(|(letter, _)| *letter == 'w') {
                    true => ask(VT_WAITACTIVE),
                    false => Ok(()),
                }
            });
        if !matches!(&result, Err(err) if err.raw_os_error() == Some(libc::ENOTTY)) {
            break;
        }
    }
    result.map_err(|err| (1, format!("console {number}: {}", describe(&err))))?;
    Ok(0)
}

const SETSID_HELP: &str = "\
Usage: setsid [OPTION]... COMMAND [ARGUMENT]...
Run a command in a session of its own.

  -c, --ctty  the terminal here becomes that of the session
  -f, --fork  always start a process
  -w, --wait  wait until the command ends, and give its exit status
";

const SETSID: Known = Known {
    short: "cfwhV",
    long: &[
        ("ctty", 'c'),
        ("fork", 'f'),
        ("wait", 'w'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: true,
};

pub fn setsid() -> Outcome {
    let Some(found) = options(&SETSID, "setsid", SETSID_HELP)? else {
        return Ok(0);
    };
    let has = |wanted| found.options.iter().any(|(letter, _)| *letter == wanted);
    if found.rest.is_empty() {
        let more = "Try 'setsid --help' for more information.";
        return Err((1, format!("no command specified\n{more}")));
    }
    let takes_terminal = has('c');
    let start = move || {
        // SAFETY: Both calls use no memory.
        unsafe {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if takes_terminal && libc::ioctl(0, libc::TIOCSCTTY as _, 1) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    };
    let mut command = command(&found.rest);
    // SAFETY: The calls use no memory.
    let is_leader = unsafe { libc::getpgrp() == libc::getpid() };
    let failed = |err: io::Error| {
        let status = match err.kind() {
            io::ErrorKind::NotFound => 127,
            _ => 126,
        };
        (status, not_started(&found.rest, &err))
    };
    if !is_leader && !has('f') {
        start().map_err(|err| (1, format!("setsid failed: {}", describe(&err))))?;
        return Err(failed(command.exec()));
    }
    // SAFETY: What runs between fork and exec only makes system calls.
    let mut child = unsafe { command.pre_exec(start) }.spawn().map_err(failed)?;
    match has('w') {
        true => child.wait().map(code_of).map_err(|err| (1, describe(&err))),
        false => Ok(0),
    }
}

const MOUNTPOINT_HELP: &str = "\
Usage: mountpoint [-qd] DIRECTORY
       mountpoint -x DEVICE
Tell whether something is mounted on a directory.

  -q, --quiet    say nothing
  -d, --fs-devno the numbers of the device
  -x, --devno    the numbers of a block device
";

const MOUNTPOINT: Known = Known {
    short: "qdxhV",
    long: &[
        ("quiet", 'q'),
        ("nofollow", '\u{3}'),
        ("fs-devno", 'd'),
        ("devno", 'x'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn mountpoint() -> Outcome {
    let Some(found) = options(&MOUNTPOINT, "mountpoint", MOUNTPOINT_HELP)? else {
        return Ok(0);
    };
    let has = |wanted| found.options.iter().any(|(letter, _)| *letter == wanted);
    let [name] = found.rest.as_slice() else {
        let more = "Try 'mountpoint --help' for more information.";
        return Err((1, format!("bad usage\n{more}")));
    };
    let place = path(name);
    let name = shown(name);
    let info = match fs::metadata(&place) {
        Ok(info) => info,
        Err(_) if has('q') => return Ok(1),
        Err(err) => return Err((1, format!("{name}: {}", describe(&err)))),
    };
    let numbers =
        |device: u64| format!("{}:{}", libc::major(device as _), libc::minor(device as _));
    if has('x') {
        if info.mode() & libc::S_IFMT as u32 != libc::S_IFBLK as u32 {
            return Err((32, format!("{name}: not a block device")));
        }
        println!("{}", numbers(info.rdev()));
        return Ok(0);
    }
    let real = fs::canonicalize(&place).unwrap_or_default();
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let is_listed = mounts.lines().any(|line| {
        let place = line.split(' ').nth(4).unwrap_or_default();
        place.replace("\\040", " ") == real.to_string_lossy()
    });
    if !is_listed {
        if !has('q') {
            println!("{name} is not a mountpoint");
        }
        return Ok(32);
    }
    if has('d') {
        println!("{}", numbers(info.dev()));
    } else if !has('q') {
        println!("{name} is a mountpoint");
    }
    Ok(0)
}

const GETENT_HELP: &str = "\
Usage: getent DATABASE [KEY]...
Show entries of ahosts, ahostsv4, group, hosts, networks, passwd, protocols, services, or shadow.
";

const GETENT: Known = Known {
    short: "is:",
    long: &[
        ("no-idn", 'i'),
        ("service=", 's'),
        ("help", '\u{1}'),
        ("usage", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn getent() -> Outcome {
    const NOT_FOUND: u8 = 2;
    let more = "Try `getent --help' or `getent --usage' for more information.";
    let Some(found) = options(&GETENT, "getent", GETENT_HELP)? else {
        return Ok(0);
    };
    let words: Vec<String> = found.rest.iter().map(|word| shown(word)).collect();
    let Some((database, keys)) = words.split_first() else {
        return Err((1, format!("wrong number of arguments\n{more}")));
    };
    let read = |name: &str| {
        let text = fs::read(format!("/etc/{name}")).unwrap_or_default();
        shown(&text)
    };
    let mut status = 0;
    match database.as_str() {
        "passwd" | "group" | "shadow" | "gshadow" => {
            let text = read(database);
            let lines = || text.lines().filter(|line| line.contains(':'));
            if keys.is_empty() {
                lines().for_each(|line| println!("{line}"));
            }
            let has_numbers = matches!(database.as_str(), "passwd" | "group");
            for key in keys {
                let is_number = has_numbers && key.parse::<u32>().is_ok();
                let field = if is_number { 2 } else { 0 };
                match lines().find(|line| line.split(':').nth(field) == Some(key)) {
                    Some(line) => println!("{line}"),
                    None => status = NOT_FOUND,
                }
            }
        }
        "hosts" | "ahosts" | "ahostsv4" | "ahostsv6" if !keys.is_empty() => {
            for key in keys {
                if !show_host(database, key, &read("hosts")) {
                    status = NOT_FOUND;
                }
            }
        }
        "hosts" | "ahosts" | "networks" | "protocols" | "services" => {
            let name = if database == "ahosts" {
                "hosts"
            } else {
                database
            };
            let text = read(name);
            let entries = || {
                text.lines()
                    .map(|line| line.split('#').next().unwrap_or_default())
                    .map(|line| line.split_whitespace().collect::<Vec<_>>())
                    .filter(|words| words.len() > 1)
            };
            let show = |words: &[&str]| {
                let width = if name == "hosts" { 15 } else { 21 };
                println!("{:<width$} {}", words[0], words[1..].join(" "));
            };
            if keys.is_empty() {
                entries().for_each(|words| show(&words));
            }
            for key in keys {
                let (wanted, kind) = match key.split_once('/') {
                    Some((wanted, kind)) => (wanted, Some(kind)),
                    None => (key.as_str(), None),
                };
                let found = entries().find(|words| {
                    let (number, its_kind) = match words[1].split_once('/') {
                        Some((number, kind)) => (number, Some(kind)),
                        None => (words[1], None),
                    };
                    let is_named = words[0] == wanted || words[2..].contains(&wanted);
                    (is_named || number == wanted) && (kind.is_none() || kind == its_kind)
                });
                match found {
                    Some(words) => show(&words),
                    None => status = NOT_FOUND,
                }
            }
        }
        _ => {
            eprintln!("Unknown database: {database}\n{more}");
            return Ok(1);
        }
    }
    Ok(status)
}

/// Shows the addresses of a host. An address leads to its names in `/etc/hosts`.
fn show_host(database: &str, key: &str, hosts: &str) -> bool {
    let is_wanted = |ip: &IpAddr| match database {
        "ahostsv4" => ip.is_ipv4(),
        "ahostsv6" => ip.is_ipv6(),
        _ => true,
    };
    if database == "hosts" {
        let lines = hosts.lines();
        let lines = lines.map(|line| line.split('#').next().unwrap_or_default());
        for line in lines {
            let words: Vec<&str> = line.split_whitespace().collect();
            if words.len() > 1 && words.contains(&key) {
                println!("{:<15} {}", words[0], words[1..].join(" "));
                return true;
            }
        }
        if key.parse::<IpAddr>().is_ok() {
            return false;
        }
    }
    let found = (key, 0).to_socket_addrs().into_iter().flatten();
    let mut ips: Vec<IpAddr> = Vec::new();
    for ip in found.map(|place| place.ip()).filter(is_wanted) {
        // The first ones are the best.
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    for (index, ip) in ips.iter().enumerate() {
        let ip = ip.to_string();
        if database == "hosts" {
            println!("{ip:<15} {key}");
            continue;
        }
        println!("{ip:<15} STREAM {}", if index == 0 { key } else { "" });
        println!("{ip:<15} DGRAM  ");
        println!("{ip:<15} RAW    ");
    }
    !ips.is_empty()
}

const LSCPU_HELP: &str = "\
Usage: lscpu [-J]
Show what kind of processors this computer has.

  -J, --json  as JSON
";

const LSCPU: Known = Known {
    short: "JhV",
    long: &[("json", 'J'), ("help", '\u{1}'), ("version", '\u{2}')],
    stops_early: false,
};

pub fn lscpu() -> Outcome {
    let Some(found) = options(&LSCPU, "lscpu", LSCPU_HELP)? else {
        return Ok(0);
    };
    let text = fs::read_to_string("/proc/cpuinfo").map_err(|err| (1, describe(&err)))?;
    let count = text
        .lines()
        .filter(|line| {
            line.split(':')
                .next()
                .is_some_and(|key| key.trim() == "processor")
        })
        .count()
        .max(1);
    let get = |name: &str| {
        text.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == name).then(|| value.trim().to_owned())
        })
    };
    let number = |name: &str| get(name).and_then(|text| text.parse::<usize>().ok());
    let cores = number("cpu cores").unwrap_or(1).max(1);
    let siblings = number("siblings").unwrap_or(cores).max(1);
    let online = match count {
        1 => String::from("0"),
        count => format!("0-{}", count - 1),
    };
    let mut rows = vec![
        ("Architecture", std::env::consts::ARCH.to_owned()),
        ("CPU op-mode(s)", String::from("32-bit, 64-bit")),
        ("Address sizes", get("address sizes").unwrap_or_default()),
        ("Byte Order", String::from("Little Endian")),
        ("CPU(s)", count.to_string()),
        ("On-line CPU(s) list", online),
        ("Vendor ID", get("vendor_id").unwrap_or_default()),
        ("Model name", get("model name").unwrap_or_default()),
        ("CPU family", get("cpu family").unwrap_or_default()),
        ("Model", get("model").unwrap_or_default()),
        ("Thread(s) per core", (siblings / cores).max(1).to_string()),
        ("Core(s) per socket", cores.to_string()),
        ("Socket(s)", count.div_ceil(siblings).to_string()),
        ("Stepping", get("stepping").unwrap_or_default()),
        ("BogoMIPS", get("bogomips").unwrap_or_default()),
        ("Flags", get("flags").unwrap_or_default()),
    ];
    rows.retain(|(_, value)| !value.is_empty());
    if found.options.iter().any(|(letter, _)| *letter == 'J') {
        let rows: Vec<String> = rows
            .iter()
            .map(|(name, value)| {
                format!("      {{\n         \"field\": \"{name}:\",\n         \"data\": \"{value}\"\n      }}")
            })
            .collect();
        println!("{{\n   \"lscpu\": [\n{}\n   ]\n}}", rows.join(",\n"));
        return Ok(0);
    }
    for (name, value) in rows {
        println!("{:<40} {value}", format!("{name}:"));
    }
    Ok(0)
}

const STRINGS_HELP: &str = "\
Usage: strings [OPTION]... [FILE]...
Show the pieces of text in files that contain more than text.

  -a, --all                  all of the file, which is always so
  -f, --print-file-name      the name of the file before each piece
  -n, -NUMBER, --bytes=NUMBER  only pieces of at least so many characters (4)
  -o                         like -t o
  -t, --radix=o|d|x          where each piece begins, in this base
  -w, --include-all-whitespace  also the ends of lines belong to a piece
  -s, --output-separator=TEXT  what stands after each piece
";

const STRINGS: Known = Known {
    short: "adfn:ot:we:s:T:U:hvV",
    long: &[
        ("all", 'a'),
        ("data", 'd'),
        ("print-file-name", 'f'),
        ("bytes=", 'n'),
        ("radix=", 't'),
        ("include-all-whitespace", 'w'),
        ("encoding=", 'e'),
        ("output-separator=", 's'),
        ("target=", 'T'),
        ("unicode=", 'U'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn strings() -> Outcome {
    // `-8` is the old way to write `-n 8`.
    let words = ristux_programs::args::all().into_iter().map(|word| {
        let is_number =
            word.len() > 1 && word[0] == b'-' && word[1..].iter().all(u8::is_ascii_digit);
        match is_number {
            true => [b"-n", &word[1..]].concat(),
            false => word,
        }
    });
    let found = STRINGS.parse(words).map_err(|err| (1, err))?;
    let (mut least, mut radix, mut has_names, mut spans_lines) = (4, None, false, false);
    let mut separator = b"\n".to_vec();
    for (letter, value) in found.options {
        let value = value.unwrap_or_default();
        let text = shown(&value);
        match letter {
            '\u{1}' | 'h' => {
                print!("{STRINGS_HELP}");
                return Ok(0);
            }
            '\u{2}' | 'v' | 'V' => {
                println!("strings (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            'n' => {
                let number = text.parse::<usize>().ok().filter(|number| *number > 0);
                least =
                    number.ok_or_else(|| (1, format!("invalid minimum string length {text}")))?;
            }
            'o' => radix = Some('o'),
            't' => {
                let letter = text.chars().next().filter(|letter| "odx".contains(*letter));
                radix = Some(letter.ok_or_else(|| (1, String::from("invalid radix")))?);
            }
            'f' => has_names = true,
            'w' => spans_lines = true,
            's' => separator = value,
            _ => {}
        }
    }
    let mut status = 0;
    let mut out = io::BufWriter::new(io::stdout().lock());
    let mut names = found.rest;
    let reads_input = names.is_empty();
    if reads_input {
        names.push(b"{standard input}".to_vec());
    }
    for name in names {
        let mut bytes = Vec::new();
        let read = match reads_input {
            true => io::stdin().lock().read_to_end(&mut bytes).map(|_| ()),
            false => fs::read(path(&name)).map(|read| bytes = read),
        };
        if let Err(err) = read {
            let name = shown(&name);
            match err.kind() {
                io::ErrorKind::NotFound => eprintln!("strings: '{name}': No such file"),
                io::ErrorKind::IsADirectory => {
                    eprintln!("strings: Warning: '{name}' is a directory");
                }
                _ => eprintln!("strings: {name}: {}", describe(&err)),
            }
            status = 1;
            continue;
        }
        let is_text = |byte: u8| {
            matches!(byte, b' '..=b'~' | b'\t') || spans_lines && byte.is_ascii_whitespace()
        };
        let mut start = 0;
        while start < bytes.len() {
            let length = bytes[start..]
                .iter()
                .take_while(|byte| is_text(**byte))
                .count();
            if length >= least {
                let place = match radix {
                    Some('o') => format!("{start:>7o} "),
                    Some('d') => format!("{start:>7} "),
                    Some(_) => format!("{start:>7x} "),
                    None => String::new(),
                };
                let mut line = Vec::new();
                if has_names {
                    line.extend(&name);
                    line.extend(b": ");
                }
                line.extend(place.as_bytes());
                line.extend(&bytes[start..start + length]);
                line.extend(&separator);
                out.write_all(&line).map_err(|err| (1, describe(&err)))?;
            }
            start += length + 1;
        }
    }
    out.flush().map_err(|err| (1, describe(&err)))?;
    Ok(status)
}
