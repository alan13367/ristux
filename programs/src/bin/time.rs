//! Runs a command, and says how much it has used. The shell has its own `time`.

use std::{
    env,
    ffi::OsString,
    fs::File,
    io::Write,
    os::unix::process::{CommandExt, ExitStatusExt},
    process::{Command, ExitCode},
    time::Instant,
};

use ristux_programs::{
    args::{self, Known},
    describe, path,
};

const KNOWN: Known = Known {
    short: "af:o:pvqVh",
    long: &[
        ("append", 'a'),
        ("format=", 'f'),
        ("output=", 'o'),
        ("portability", 'p'),
        ("verbose", 'v'),
        ("quiet", 'q'),
        ("version", 'V'),
        ("help", 'h'),
    ],
    stops_early: true,
};

const HELP: &str = "\
Usage: time [OPTION]... COMMAND [ARGUMENT]...
Run a command, and write how much time and memory it has used.

  -p, --portability    the three lines of POSIX
  -v, --verbose        everything that is known
  -f, --format=FORMAT  %e %E real time, %U user, %S system, %P share of a CPU,
                       %M largest memory in KiB, %x status, %C command
  -o, --output=FILE    write that to FILE; with -a, --append at its end
  -q, --quiet          do not say that the command has failed
";

const VERBOSE: &str = "\tCommand being timed: \"%C\"
\tUser time (seconds): %U
\tSystem time (seconds): %S
\tPercent of CPU this job got: %P
\tElapsed (wall clock) time (h:mm:ss or m:ss): %E
\tAverage shared text size (kbytes): %X
\tAverage unshared data size (kbytes): %D
\tAverage stack size (kbytes): %p
\tAverage total size (kbytes): %K
\tMaximum resident set size (kbytes): %M
\tAverage resident set size (kbytes): %t
\tMajor (requiring I/O) page faults: %F
\tMinor (reclaiming a frame) page faults: %R
\tVoluntary context switches: %w
\tInvoluntary context switches: %c
\tSwaps: %W
\tFile system inputs: %I
\tFile system outputs: %O
\tSocket messages sent: %s
\tSocket messages received: %r
\tSignals delivered: %k
\tPage size (bytes): %Z
\tExit status: %x";

fn main() -> ExitCode {
    let fail = |message: String| {
        eprintln!("time: {message}\nTry 'time --help' for more information.");
        ExitCode::from(125)
    };
    let found = match KNOWN.parse(args::all()) {
        Ok(found) => found,
        Err(message) => return fail(message),
    };
    let mut format = env::var("TIME").unwrap_or_else(|_| {
        String::from("%Uuser %Ssystem %Eelapsed %PCPU (%Xavgtext+%Davgdata %Mmaxresident)k\n%Iinputs+%Ooutputs (%Fmajor+%Rminor)pagefaults %Wswaps")
    });
    let (mut output, mut appends, mut is_quiet) = (None, false, false);
    for (letter, value) in found.options {
        match letter {
            'a' => appends = true,
            'f' => format = String::from_utf8_lossy(&value.unwrap_or_default()).into_owned(),
            'o' => output = value,
            'p' => format = String::from("real %e\nuser %U\nsys %S"),
            'v' => format = VERBOSE.to_owned(),
            'q' => is_quiet = true,
            'h' => {
                print!("{HELP}");
                return ExitCode::SUCCESS;
            }
            _ => {
                println!("time (ristux) {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
        }
    }
    let words: Vec<OsString> = found
        .rest
        .iter()
        .map(|word| path(word).into_os_string())
        .collect();
    let Some((name, arguments)) = words.split_first() else {
        return fail("missing program to run".into());
    };
    let mut command = Command::new(name);
    command.args(arguments);
    // SAFETY: Only `signal` is called in the new process.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            Ok(())
        });
    }
    let start = Instant::now();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            eprintln!(
                "time: cannot run {}: {}",
                name.to_string_lossy(),
                describe(&err)
            );
            return ExitCode::from(if err.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            });
        }
    };
    // The command decides what keys such as Ctrl-C do.
    // SAFETY: Ignoring signals needs no memory.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    let status = match child.wait() {
        Ok(status) => status,
        Err(err) => return fail(describe(&err)),
    };
    let real = start.elapsed();
    // SAFETY: The structure has room for the answer.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage);
        usage
    };
    let mut text = String::new();
    match (status.signal(), status.code()) {
        (Some(signal), _) => text += &format!("Command terminated by signal {signal}\n"),
        (_, Some(code)) if code != 0 && !is_quiet => {
            text += &format!("Command exited with non-zero status {code}\n")
        }
        _ => {}
    }
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    let (user, system) = (seconds(usage.ru_utime), seconds(usage.ru_stime));
    let real = real.as_secs_f64();
    let mut chars = format.chars();
    while let Some(char) = chars.next() {
        if char == '\\' {
            text.push(match chars.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                Some(other) => other,
                None => '\\',
            });
            continue;
        }
        if char != '%' {
            text.push(char);
            continue;
        }
        text += &match chars.next() {
            Some('e') => format!("{real:.2}"),
            Some('E') => {
                let whole = real as u64;
                match whole / 3600 {
                    0 => format!("{}:{:05.2}", whole / 60, real % 60.0),
                    hours => format!("{hours}:{:02}:{:02}", whole / 60 % 60, whole % 60),
                }
            }
            Some('U') => format!("{user:.2}"),
            Some('S') => format!("{system:.2}"),
            Some('P') if real > 0.0 => format!("{:.0}%", (user + system) / real * 100.0),
            Some('P') => String::from("?%"),
            Some('M') => usage.ru_maxrss.to_string(),
            Some('F') => usage.ru_majflt.to_string(),
            Some('R') => usage.ru_minflt.to_string(),
            Some('w') => usage.ru_nvcsw.to_string(),
            Some('c') => usage.ru_nivcsw.to_string(),
            Some('I') => usage.ru_inblock.to_string(),
            Some('O') => usage.ru_oublock.to_string(),
            // These are not measured, neither elsewhere.
            Some('X' | 'D' | 'p' | 'K' | 't' | 'W' | 's' | 'r' | 'k') => String::from("0"),
            Some('Z') => String::from("4096"),
            Some('x') => status.code().unwrap_or(0).to_string(),
            Some('C') => words
                .iter()
                .map(|word| word.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" "),
            Some('%') => String::from("%"),
            Some(other) => format!("?{other}"),
            None => String::from("?"),
        };
    }
    text.push('\n');
    let result = match output {
        None => std::io::stderr().write_all(text.as_bytes()),
        Some(name) => {
            let file = File::options()
                .write(true)
                .create(true)
                .append(appends)
                .truncate(!appends)
                .open(path(&name));
            file.and_then(|mut file| file.write_all(text.as_bytes()))
        }
    };
    if let Err(err) = result {
        return fail(describe(&err));
    }
    let code = status
        .signal()
        .map_or(status.code().unwrap_or(1), |signal| 128 + signal);
    ExitCode::from(code as u8)
}
