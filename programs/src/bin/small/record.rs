//! `script`, which keeps what happens in a terminal, and `scriptreplay`, which shows it again.

use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::fd::AsRawFd,
    thread,
    time::{Duration, Instant},
};

use ristux_programs::{args::Known, dates, describe, path, terminal};
use ristux_pty::Shell;

use crate::{Outcome, options, shown, size};

const SCRIPT_HELP: &str = "\
Usage: script [OPTION]... [FILE]
Keep everything that a shell or command shows in FILE (typescript).

  -c, --command COMMAND   run COMMAND instead of a shell. It sees a terminal, even if there is none
  -e, --return            end with the status of the command
  -q, --quiet             do not say when it begins and ends
  -a, --append            add to the file
  -f, --flush             (has no effect: nothing waits in memory)
  -O, --log-out FILE      keep what is shown there
  -I, --log-in FILE       keep what is typed there
  -B, --log-io FILE       keep both there
  -T, --log-timing FILE   keep when it happened, for scriptreplay
  -m, --logging-format F  classic or advanced
  -o, --output-limit N    end when that much was kept
  -E, --echo WHEN         whether the terminal shows what is typed: always, never, or auto
";

const SCRIPT: Known = Known {
    short: "c:eqafO:I:B:T:t::m:o:E:hV",
    long: &[
        ("command=", 'c'),
        ("return", 'e'),
        ("quiet", 'q'),
        ("append", 'a'),
        ("flush", 'f'),
        ("force", 'f'),
        ("log-out=", 'O'),
        ("log-in=", 'I'),
        ("log-io=", 'B'),
        ("log-timing=", 'T'),
        ("timing=?", 't'),
        ("logging-format=", 'm'),
        ("output-limit=", 'o'),
        ("echo=", 'E'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

fn date() -> String {
    let now = dates::now();
    let text = dates::format(b"%Y-%m-%d %H:%M:%S%z", now, &dates::parts(now, false));
    let mut text = String::from_utf8_lossy(&text).into_owned();
    text.insert(text.len() - 2, ':');
    text
}

/// The files that are written, and when something last happened.
struct Logs {
    output: Option<File>,
    input: Option<File>,
    /// One with all of it.
    both: Option<File>,
    timing: Option<File>,
    is_advanced: bool,
    started: Instant,
    last: Instant,
    written: u64,
}

impl Logs {
    fn add(&mut self, bytes: &[u8], is_input: bool) -> io::Result<()> {
        let own = if is_input {
            &mut self.input
        } else {
            &mut self.output
        };
        for file in [own, &mut self.both].into_iter().flatten() {
            file.write_all(bytes)?;
            self.written += bytes.len() as u64;
        }
        let Some(timing) = &mut self.timing else {
            return Ok(());
        };
        let passed = self.last.elapsed();
        self.last = Instant::now();
        let time = format!("{}.{:06}", passed.as_secs(), passed.subsec_micros());
        let kind = match (self.is_advanced, is_input) {
            (true, true) => "I ",
            (true, false) => "O ",
            (false, _) => "",
        };
        writeln!(timing, "{kind}{time} {}", bytes.len())
    }

    fn note(&mut self, name: &str, value: &str) {
        if let Some(timing) = self.timing.as_mut().filter(|_| self.is_advanced) {
            let _ = writeln!(timing, "H 0.000000 {name} {value}");
        }
    }
}

/// Gives each key to the other terminal, until it is dropped.
struct Raw(Option<libc::termios>);

impl Raw {
    fn new(is_terminal: bool) -> Self {
        let mut old = std::mem::MaybeUninit::uninit();
        // SAFETY: The structure is filled if the call works, and only then used.
        unsafe {
            if !is_terminal || libc::tcgetattr(0, old.as_mut_ptr()) != 0 {
                return Self(None);
            }
            let old = old.assume_init();
            let mut new = old;
            libc::cfmakeraw(&raw mut new);
            libc::tcsetattr(0, libc::TCSANOW, &raw const new);
            Self(Some(old))
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if let Some(old) = &self.0 {
            // SAFETY: These are the old settings.
            unsafe { libc::tcsetattr(0, libc::TCSADRAIN, old) };
        }
    }
}

extern "C" fn nothing(_: i32) {}

pub fn script() -> Outcome {
    let Some(found) = options(&SCRIPT, "script", SCRIPT_HELP)? else {
        return Ok(0);
    };
    if found.rest.len() > 1 {
        let text = "Try 'script --help' for more information.";
        return Err((1, format!("unexpected number of arguments\n{text}")));
    }
    let given = |letter| found.value(letter).map(shown);
    let limit = match given('o') {
        Some(text) => Some(size(&text).ok_or((1, "failed to parse output limit size".into()))?),
        None => None,
    };
    let is_quiet = found.has('q');
    let command = given('c');
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
    let shell_name = shell.to_string_lossy().into_owned();
    let is_terminal = terminal::size(0).is_some();
    let open = |name: &str| {
        let mut access = OpenOptions::new();
        access
            .create(true)
            .write(true)
            .append(found.has('a'))
            .truncate(!found.has('a'));
        let file = access.open(path(name.as_bytes()));
        file.map_err(|err| (1, format!("cannot open {name}: {}", describe(&err))))
    };
    let (joined, input) = (given('B'), given('I'));
    let output = match (given('O'), found.rest.first()) {
        (Some(name), _) => Some(name),
        (None, Some(name)) => Some(shown(name)),
        (None, None) if joined.is_some() || input.is_some() => None,
        (None, None) => Some("typescript".to_owned()),
    };
    let timing = found.has('T').then(|| given('T')).flatten();
    let timing_file = match (timing.clone(), found.has('t'), given('t')) {
        (Some(name), ..) | (_, true, Some(name)) => Some(open(&name)?),
        // The old form writes to the standard error stream.
        (None, true, None) => OpenOptions::new().write(true).open("/dev/stderr").ok(),
        _ => None,
    };
    let is_advanced = match given('m').as_deref() {
        Some("advanced") => true,
        Some("classic") => false,
        Some(other) => return Err((1, format!("unsupported logging format: '{other}'"))),
        None => joined.is_some() || input.is_some(),
    };
    let now = Instant::now();
    let mut logs = Logs {
        output: output.as_deref().map(open).transpose()?,
        input: input.as_deref().map(open).transpose()?,
        both: joined.as_deref().map(open).transpose()?,
        timing: timing_file,
        is_advanced,
        started: now,
        last: now,
        written: 0,
    };
    let mut program = ristux_pty::command(&[shell], None);
    if let Some(command) = &command {
        program.args([OsString::from("-c"), command.into()]);
    } else {
        program.arg("-i");
    }
    let mut child =
        Shell::start_as_is(program, terminal::size(0).unwrap_or((0, 0))).map_err(|err| {
            (
                1,
                format!("failed to create pseudo-terminal: {}", describe(&err)),
            )
        })?;
    if given('E').as_deref() == Some("never") {
        let mut settings = std::mem::MaybeUninit::uninit();
        let fd = child.terminal().as_raw_fd();
        // SAFETY: As in `Raw::new`.
        unsafe {
            if libc::tcgetattr(fd, settings.as_mut_ptr()) == 0 {
                let mut settings = settings.assume_init();
                settings.c_lflag &= !libc::ECHO;
                libc::tcsetattr(fd, libc::TCSANOW, &raw const settings);
            }
        }
    }
    let start = date();
    let mut about = String::new();
    if let Some(command) = &command {
        about.push_str(&format!("COMMAND=\"{command}\" "));
    }
    match terminal::size(0) {
        Some((rows, columns)) => {
            let kind = std::env::var("TERM").unwrap_or_default();
            let name = std::fs::read_link("/proc/self/fd/0").unwrap_or_default();
            about.push_str(&format!(
                "TERM=\"{kind}\" TTY=\"{}\" COLUMNS=\"{columns}\" LINES=\"{rows}\"",
                name.display()
            ));
        }
        None => about.push_str("<not executed on terminal>"),
    }
    for file in [&mut logs.output, &mut logs.input, &mut logs.both]
        .into_iter()
        .flatten()
    {
        let _ = writeln!(file, "Script started on {start} [{about}]");
    }
    logs.note("START_TIME", &start);
    logs.note("SHELL", &shell_name);
    if let Some(command) = &command {
        logs.note("COMMAND", command);
    }
    for (name, file) in [
        ("TIMING_LOG", &timing),
        ("OUTPUT_LOG", &output),
        ("INPUT_LOG", &input),
    ] {
        if let Some(file) = file
            .as_ref()
            .or(joined.as_ref().filter(|_| name != "TIMING_LOG"))
        {
            logs.note(name, file);
        }
    }
    if !is_quiet && let Some(name) = output.as_ref().or(joined.as_ref()) {
        println!("Script started, output log file is '{name}'.");
    }
    let raw = Raw::new(is_terminal);
    // SAFETY: The handler does nothing. It only makes `poll` return.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = nothing as extern "C" fn(i32) as usize;
        libc::sigaction(libc::SIGWINCH, &raw const action, std::ptr::null_mut());
    }
    let result = pass_on(&mut child, &mut logs, limit);
    drop(raw);
    let status = child.status();
    let end = date();
    for file in [&mut logs.output, &mut logs.input, &mut logs.both]
        .into_iter()
        .flatten()
    {
        let _ = writeln!(
            file,
            "\nScript done on {end} [COMMAND_EXIT_CODE=\"{status}\"]"
        );
    }
    let passed = logs.started.elapsed();
    logs.note(
        "DURATION",
        &format!("{}.{:06}", passed.as_secs(), passed.subsec_micros()),
    );
    logs.note("EXIT_CODE", &status.to_string());
    if !is_quiet {
        println!("Script done.");
    }
    result.map_err(|err| (1, describe(&err)))?;
    Ok(if found.has('e') { status } else { 0 })
}

/// Passes on what is typed and shown, until the program and all that it has started let go of
/// the terminal, or the program ends and nothing is left.
fn pass_on(child: &mut Shell, logs: &mut Logs, limit: Option<u64>) -> io::Result<()> {
    let mut size = terminal::size(0);
    let (mut has_input, mut has_ended) = (true, false);
    let mut bytes = vec![0; 16 * 1024];
    let mut stdout = io::stdout().lock();
    loop {
        let input_events = if has_input && !child.has_input() {
            libc::POLLIN
        } else {
            0
        };
        let output_events = libc::POLLIN | if child.has_input() { libc::POLLOUT } else { 0 };
        let entry = |fd, events| libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let mut wait = [
            entry(child.terminal().as_raw_fd(), output_events),
            entry(if input_events == 0 { -1 } else { 0 }, input_events),
            entry(
                if has_ended {
                    -1
                } else {
                    child.end().as_raw_fd()
                },
                libc::POLLIN,
            ),
        ];
        // What a program has left behind does not keep this one waiting.
        let time = if has_ended { 0 } else { -1 };
        // SAFETY: The array has as many entries as the call is told.
        let count = unsafe { libc::poll(wait.as_mut_ptr(), wait.len() as _, time) };
        if count < 0 {
            let new = terminal::size(0);
            if let Some(new) = new.filter(|_| new != size) {
                child.set_size(new)?;
                size = Some(new);
            }
            continue;
        }
        if wait[0].revents & !libc::POLLOUT != 0 {
            match child.read(&mut bytes) {
                None => return Ok(()),
                Some(len) => {
                    stdout.write_all(&bytes[..len])?;
                    stdout.flush()?;
                    logs.add(&bytes[..len], false)?;
                }
            }
            if limit.is_some_and(|limit| logs.written >= limit) {
                // SAFETY: Only passes numbers.
                unsafe { libc::kill(child.process() as i32, libc::SIGTERM) };
                return Ok(());
            }
        } else if has_ended {
            return Ok(());
        }
        if wait[0].revents & libc::POLLOUT != 0 {
            child.write();
        }
        if wait[1].revents != 0 {
            match io::stdin().read(&mut bytes) {
                Ok(0) | Err(_) => {
                    has_input = false;
                    // The program gets the end of the input as if somebody had typed it.
                    child.type_text(b"\x04");
                }
                Ok(len) => {
                    logs.add(&bytes[..len], true)?;
                    child.type_text(&bytes[..len]);
                }
            }
        }
        has_ended |= wait[2].revents != 0;
    }
}

const REPLAY_HELP: &str = "\
Usage: scriptreplay [OPTION]... TIMING [FILE [DIVISOR]]
Show what script has kept, as fast as it was.

  -t, -T, --log-timing FILE  the file with the times
  -s, --typescript FILE      the file with the output
  -O, --log-out FILE         the same
  -B, --log-io FILE          a file with output and input
  -c, --command COMMAND      (has no effect)
  -d, --divisor N            N times as fast
  -m, --maxdelay N           wait at most N seconds at once
      --summary              only show facts about it
";

const REPLAY: Known = Known {
    short: "t:T:s:O:I:B:c:d:m:x:hV",
    long: &[
        ("timing=", 't'),
        ("log-timing=", 't'),
        ("typescript=", 's'),
        ("log-out=", 'O'),
        ("log-in=", 'I'),
        ("log-io=", 'B'),
        ("command=", 'c'),
        ("divisor=", 'd'),
        ("maxdelay=", 'm'),
        ("stream=", 'x'),
        ("summary", 'y'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn replay() -> Outcome {
    let Some(found) = options(&REPLAY, "scriptreplay", REPLAY_HELP)? else {
        return Ok(0);
    };
    let mut rest = found.rest.iter().map(|it| shown(it));
    let mut value = |letters: &str| {
        let given = letters.chars().find_map(|letter| found.value(letter));
        given.map(shown).or_else(|| rest.next())
    };
    let timing = value("tT").ok_or((1, "timing file not specified".to_owned()))?;
    let is_summary = found.has('y');
    let name = value("sOB").unwrap_or_else(|| "typescript".into());
    let number = |text: String| {
        let number: Result<f64, _> = text.parse();
        number.map_err(|_| (1, format!("failed to parse number: '{text}'")))
    };
    let divisor = value("d").map(number).transpose()?.unwrap_or(1.0);
    let most = value("m").map(number).transpose()?;
    let open = |name: &str| {
        let bytes = std::fs::read(path(name.as_bytes()));
        bytes.map_err(|err| (1, format!("cannot open {name}: {}", describe(&err))))
    };
    let times = shown(&open(&timing)?);
    if is_summary {
        for line in times.lines() {
            let mut parts = line.splitn(4, ' ');
            if parts.next() == Some("H")
                && let (_, Some(name), Some(value)) = (parts.next(), parts.next(), parts.next())
            {
                println!("{name:>25}: {value}");
            }
        }
        return Ok(0);
    }
    let data = open(&name)?;
    // The first line says when it was made.
    let start = data
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    let mut data = &data[start..];
    let is_joined = found.has('B');
    let mut stdout = io::stdout().lock();
    for (index, line) in times.lines().enumerate() {
        let words: Vec<&str> = line.split(' ').collect();
        let (kind, time, len) = match words[..] {
            [time, len] => ("O", time, len),
            ["H" | "S", ..] => continue,
            [kind, time, len] => (kind, time, len),
            _ => ("", "", ""),
        };
        let (Ok(time), Ok(len)) = (time.parse::<f64>(), len.parse::<usize>()) else {
            let text = "unexpected data in the timing file";
            return Err((1, format!("{timing}: {}: {text}", index + 1)));
        };
        let time = most.map_or(time, |most| time.min(most)) / divisor;
        thread::sleep(Duration::try_from_secs_f64(time).unwrap_or_default());
        if kind == "I" && !is_joined {
            continue;
        }
        let (part, rest) = data.split_at(len.min(data.len()));
        data = rest;
        if kind == "O" {
            let result = stdout.write_all(part).and_then(|()| stdout.flush());
            result.map_err(|err| (1, format!("write failed: {}", describe(&err))))?;
        }
    }
    let _ = writeln!(stdout);
    Ok(0)
}
