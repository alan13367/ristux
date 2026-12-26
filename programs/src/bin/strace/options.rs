//! What the user asks for.

use std::{
    collections::HashSet,
    ffi::OsString,
    fs::File,
    os::fd::OwnedFd,
    process::{Child, Command, Stdio},
};

use crate::{
    filter::{self, Fault, Paths, Set},
    print::Style,
    trace,
};

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Stamp {
    None,
    Seconds,
    Micros,
    Unix,
}

/// Which results are shown.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Status {
    Any,
    Successful,
    Failed,
}

/// What this program does not say.
#[derive(Default)]
pub struct Quiet {
    pub attach: bool,
    pub exit: bool,
    pub paths: bool,
}

pub struct Options {
    pub command: Vec<String>,
    pub pids: Vec<i32>,
    /// `NAME=VALUE`, or `NAME` to remove it.
    pub environment: Vec<String>,
    pub follows: bool,
    pub output: Option<String>,
    pub appends: bool,
    pub is_separate: bool,
    pub stamp: Stamp,
    pub is_relative: bool,
    pub has_times: bool,
    pub has_places: bool,
    pub has_numbers: bool,
    pub has_summary: bool,
    /// Calls are printed together with the summary.
    has_both: bool,
    pub counts_real_time: bool,
    pub order: String,
    /// Where results are.
    pub column: usize,
    pub calls: Set,
    pub raw: Option<Set>,
    pub signals: HashSet<i32>,
    pub status: Status,
    pub paths: Paths,
    pub faults: Vec<Fault>,
    pub quiet: Quiet,
    pub style: Style,
}

const HELP: &str = "\
Usage: strace [-ACcdfinqrtTvwxyzZ] [-e EXPR]... [-a COLUMN] [-o FILE] [-s STRSIZE]
              [-S SORTBY] [-P PATH]... { -p PID | [-E VAR=VAL]... PROG [ARGS] }

Shows the system calls that a program makes, and its signals.

  -p PID          watch a process that runs already; can be repeated
  -E VAR=VAL      put VAR=VAL in the environment, or remove VAR
  -f              follow new threads and processes; -ff writes to FILE.PID with -o
  -o FILE         write to FILE instead of stderr; -A appends
  -e trace=SET    show only these calls: names, /PATTERN, all, none, or groups:
                  %file %desc %process %network %signal %memory %creds %clock %ipc
                  %stat %lstat %fstat %statfs %fstatfs %pure; ! before them inverts
  -e signal=SET   show only these signals
  -e status=SET   show only calls that are successful or failed
  -e inject=SET[:error=ERRNO|:retval=VALUE][:signal=SIG][:delay_enter=TIME]
            [:delay_exit=TIME][:when=FIRST[..LAST][+[STEP]]]
                  let calls fail or do something else
  -e fault=SET[:error=ERRNO][:when=...]
                  let calls fail, with ENOSYS if nothing else is given
  -e raw=SET      show the arguments of these calls as numbers
  -e quiet=SET    leave out messages: attach, exit, path-resolution, all
  -P PATH         show only calls that have to do with PATH
  -z, -Z          show only calls that worked, or that failed
  -s STRSIZE      longest text, 32 by default
  -a COLUMN       column for results, 40 by default
  -v              show all of each structure
  -x, -xx         show texts in hexadecimal if they need it, or always
  -y              show the paths of files
  -t, -tt, -ttt   show the time, with microseconds, or since 1970
  -r              show the time since the call before
  -T              show how long each call took
  -i, -n          show the address of each call, or its number
  -c              count calls, errors, and time; -C also shows the calls
  -S SORTBY       sort that by time, calls, errors, avg-time, or name
  -w              count the time that passes instead of that on a processor
  -q, -qq, -qqq   leave out messages: about attaching, also about ends, all
  -h, -V          show this, or the version
";

const HINT: &str = "Try 'strace -h' for more information.";

/// Long names, and the letter that means the same.
const LONG: [(&str, char); 28] = [
    ("absolute-timestamps", 't'),
    ("argv0", '\u{1}'),
    ("attach", 'p'),
    ("columns", 'a'),
    ("decode-fds", 'y'),
    ("env", 'E'),
    ("failed-only", 'Z'),
    ("fault", '\u{2}'),
    ("follow-forks", 'f'),
    ("help", 'h'),
    ("inject", '\u{3}'),
    ("instruction-pointer", 'i'),
    ("no-abbrev", 'v'),
    ("output", 'o'),
    ("output-append-mode", 'A'),
    ("output-separately", '\u{4}'),
    ("quiet", '\u{5}'),
    ("raw", '\u{6}'),
    ("relative-timestamps", 'r'),
    ("signal", '\u{7}'),
    ("status", '\u{8}'),
    ("string-limit", 's'),
    ("successful-only", 'z'),
    ("summary", 'C'),
    ("summary-only", 'c'),
    ("syscall-times", 'T'),
    ("trace", '\u{9}'),
    ("version", 'V'),
];
const WITH_VALUE: &str = "aeEopPsSuIbOX\u{1}\u{2}\u{3}\u{6}\u{7}\u{8}\u{9}";
/// Names for `-e` by the letters above.
const EXPRESSIONS: [(char, &str); 7] = [
    ('\u{2}', "fault"),
    ('\u{3}', "inject"),
    ('\u{5}', "quiet"),
    ('\u{6}', "raw"),
    ('\u{7}', "signal"),
    ('\u{8}', "status"),
    ('\u{9}', "trace"),
];

/// Where the output goes. `|` or `!` before it mean that it is a command, which reads it.
pub fn create(path: &str, appends: bool) -> Result<(File, Option<Child>), String> {
    if let Some(command) = path.strip_prefix(['|', '!']) {
        let child = Command::new("/bin/sh")
            .args(["-c", command])
            .stdin(Stdio::piped())
            .spawn();
        let mut child = child.map_err(|err| format!("popen: {}", crate::meaning(&err)))?;
        let input = child.stdin.take().map(OwnedFd::from);
        let input = input.ok_or("popen: no pipe")?;
        return Ok((input.into(), Some(child)));
    }
    let mut options = File::options();
    options.write(true).create(true);
    options.append(appends).truncate(!appends);
    let file = options.open(path);
    let file = file.map_err(|err| format!("Can't fopen '{path}': {}", crate::meaning(&err)))?;
    Ok((file, None))
}

impl Options {
    fn new() -> Result<Self, String> {
        Ok(Self {
            command: Vec::new(),
            pids: Vec::new(),
            environment: Vec::new(),
            follows: false,
            output: None,
            appends: false,
            is_separate: false,
            stamp: Stamp::None,
            is_relative: false,
            has_times: false,
            has_places: false,
            has_numbers: false,
            has_summary: false,
            has_both: false,
            counts_real_time: false,
            order: "time".into(),
            column: 40,
            calls: Set::parse("all")?,
            raw: None,
            signals: filter::signal_set("all")?,
            status: Status::Any,
            paths: Paths::default(),
            faults: Vec::new(),
            quiet: Quiet::default(),
            style: Style {
                limit: 32,
                hex: 0,
                has_paths: false,
                is_complete: false,
            },
        })
    }

    pub fn prints_calls(&self) -> bool {
        !self.has_summary || self.has_both
    }

    pub fn trace_options(&self) -> i32 {
        match self.follows {
            true => trace::OPTIONS | trace::FOLLOW,
            false => trace::OPTIONS,
        }
    }

    /// `-e NAME=VALUE`, or only a value for calls.
    fn express(&mut self, text: &str) -> Result<(), String> {
        let (name, value) = match text.split_once('=') {
            Some((name, value)) if !name.contains(['!', '/', '%', ',']) => (name, value),
            _ => ("trace", text),
        };
        let has = |known: &str| value.split(',').any(|it| it == known || it == "all");
        match name {
            "trace" | "t" => self.calls = Set::parse(value)?,
            "signal" | "signals" | "s" => self.signals = filter::signal_set(value)?,
            "raw" | "x" => self.raw = Some(Set::parse(value)?),
            "abbrev" | "a" => self.style.is_complete = matches!(value, "none" | "!all"),
            "inject" => self.faults.push(Fault::parse(value, false)?),
            "fault" => self.faults.push(Fault::parse(value, true)?),
            "quiet" | "silent" | "silence" | "q" => {
                self.quiet = Quiet {
                    attach: has("attach"),
                    exit: has("exit"),
                    paths: has("path-resolution"),
                };
            }
            "decode-fds" | "decode-fd" => self.style.has_paths = value != "none",
            "status" => {
                self.status = match (has("successful"), has("failed")) {
                    (true, true) => Status::Any,
                    (true, false) => Status::Successful,
                    (false, true) => Status::Failed,
                    _ => return Err(format!("invalid status '{value}'")),
                };
            }
            "verbose" | "v" | "read" | "write" | "kvm" | "trace-fds" => {
                return Err(format!("-e {name}= is not supported"));
            }
            _ => return Err(format!("invalid system call '{text}'")),
        }
        Ok(())
    }

    fn set(&mut self, letter: char, value: &str) -> Result<(), String> {
        let wrong = || format!("invalid -{letter} argument: '{value}'\n{HINT}");
        let count = |value: &str| value.parse::<usize>().map_err(|_| wrong());
        match letter {
            'a' => self.column = count(value)?,
            'A' => self.appends = true,
            'c' => self.has_summary = true,
            'C' => (self.has_summary, self.has_both) = (true, true),
            // Those that change nothing here
            'd' | 'I' | 'O' | 'X' => {}
            'e' => self.express(value)?,
            'E' => self.environment.push(value.into()),
            'f' if self.follows => self.is_separate = true,
            'f' => self.follows = true,
            '\u{4}' => self.is_separate = true,
            'i' => self.has_places = true,
            'n' => self.has_numbers = true,
            'o' => self.output = Some(value.into()),
            'p' => {
                for pid in value
                    .split([',', ' ', '\n', '\t'])
                    .filter(|pid| !pid.is_empty())
                {
                    let pid = pid.parse().ok().filter(|pid| *pid > 0);
                    self.pids
                        .push(pid.ok_or_else(|| format!("Invalid process id: '{value}'"))?);
                }
            }
            'P' => {
                if let Some(real) = self.paths.add(value)
                    && !self.quiet.paths
                {
                    let real = real.display();
                    crate::complain(&format!(
                        "Requested path \"{value}\" resolved into \"{real}\""
                    ));
                }
            }
            'q' if self.quiet.exit => self.quiet.paths = true,
            'q' if self.quiet.attach => self.quiet.exit = true,
            'q' => self.quiet.attach = true,
            'r' => self.is_relative = true,
            's' => self.style.limit = count(value)?,
            'S' => {
                const ORDERS: [(&str, &str); 14] = [
                    ("time", "time"),
                    ("time-total", "time"),
                    ("total-time", "time"),
                    ("time-percent", "time"),
                    ("calls", "calls"),
                    ("count", "calls"),
                    ("errors", "errors"),
                    ("error", "errors"),
                    ("name", "name"),
                    ("syscall", "name"),
                    ("avg-time", "avg-time"),
                    ("time-avg", "avg-time"),
                    ("nothing", "nothing"),
                    ("none", "nothing"),
                ];
                let order = ORDERS.iter().find(|(name, _)| *name == value);
                let (_, order) =
                    order.ok_or_else(|| format!("invalid sortby: '{value}'\n{HINT}"))?;
                self.order = (*order).into();
            }
            't' => {
                self.stamp = match (value, self.stamp) {
                    ("unix" | "format:unix", _) => Stamp::Unix,
                    ("none" | "format:none", _) => Stamp::None,
                    (_, Stamp::None) => Stamp::Seconds,
                    (_, Stamp::Seconds) => Stamp::Micros,
                    _ => Stamp::Unix,
                }
            }
            'T' => self.has_times = true,
            'v' => self.style.is_complete = true,
            'w' => self.counts_real_time = true,
            'x' => self.style.hex = (self.style.hex + 1).min(2),
            'y' => self.style.has_paths = true,
            'z' => self.status = Status::Successful,
            'Z' => self.status = Status::Failed,
            '\u{5}' if value.is_empty() => self.set('q', "")?,
            letter => match EXPRESSIONS.iter().find(|(known, _)| *known == letter) {
                Some((_, name)) => self.express(&format!("{name}={value}"))?,
                None => return Err(format!("invalid option -- '{letter}'\n{HINT}")),
            },
        }
        Ok(())
    }
}

/// Returns nothing if the user only wanted to read something.
pub fn parse(args: impl Iterator<Item = OsString>) -> Result<Option<Options>, String> {
    let mut options = Options::new()?;
    let mut args = args.map(|arg| arg.to_string_lossy().into_owned());
    while let Some(arg) = args.next() {
        if arg == "--" {
            options.command = args.by_ref().collect();
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (long, None),
            };
            let known = LONG.iter().find(|(known, _)| *known == name);
            let (_, letter) =
                known.ok_or_else(|| format!("unrecognized option '--{name}'\n{HINT}"))?;
            let value = match value {
                None if WITH_VALUE.contains(*letter) => Some(
                    args.next()
                        .ok_or_else(|| format!("option '--{name}' requires an argument\n{HINT}"))?,
                ),
                value => value,
            };
            if tell(*letter) {
                return Ok(None);
            }
            options.set(*letter, value.as_deref().unwrap_or(""))?;
            continue;
        }
        let Some(letters) = arg.strip_prefix('-').filter(|letters| !letters.is_empty()) else {
            options.command = [arg].into_iter().chain(args.by_ref()).collect();
            break;
        };
        for (index, letter) in letters.char_indices() {
            if tell(letter) {
                return Ok(None);
            }
            if !WITH_VALUE.contains(letter) {
                if !letter.is_ascii_alphabetic() {
                    return Err(format!("invalid option -- '{letter}'\n{HINT}"));
                }
                options.set(letter, "")?;
                continue;
            }
            let rest = &letters[index + 1..];
            let value = match rest {
                "" => args
                    .next()
                    .ok_or_else(|| format!("option requires an argument -- '{letter}'\n{HINT}"))?,
                rest => rest.into(),
            };
            options.set(letter, &value)?;
            break;
        }
    }
    if options.command.is_empty() && options.pids.is_empty() {
        return Err(format!("must have PROG [ARGS] or -p PID\n{HINT}"));
    }
    if options.is_separate && options.output.is_none() {
        options.is_separate = false;
    }
    Ok(Some(options))
}

/// Prints the help or the version, if a letter asks for it.
fn tell(letter: char) -> bool {
    match letter {
        'h' => print!("{HELP}"),
        'V' => println!(
            "strace -- version 6.13\nThis is the one of Ristux, which works in the same way."
        ),
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Result<Options, String> {
        parse(line.split(' ').map(OsString::from)).map(Option::unwrap)
    }

    #[test]
    fn letters() {
        let options = parsed("-ffttTo out -s100 -e trace=read -p 1,2 ls -l").unwrap();
        assert!(options.follows && options.is_separate && options.has_times);
        assert!(options.stamp == Stamp::Micros && options.style.limit == 100);
        assert_eq!(options.output.as_deref(), Some("out"));
        assert_eq!((options.command.len(), options.pids), (2, vec![1, 2]));
        assert!(options.calls.has(Some(0)) && !options.calls.has(Some(1)));
        assert!(parsed("-qq true").unwrap().quiet.exit);
        assert!(!parsed("-ff true").unwrap().is_separate);
    }

    #[test]
    fn names() {
        let options = parsed("--trace=write --string-limit 5 --env A=1 -- -x").unwrap();
        assert!(!options.calls.has(Some(0)) && options.calls.has(Some(1)));
        assert_eq!(
            (options.style.limit, options.command),
            (5, vec!["-x".into()])
        );
        assert!(parsed("-e write true").unwrap().calls.has(Some(1)));
        assert!(parsed("-e status=failed true").unwrap().status == Status::Failed);
    }

    #[test]
    fn mistakes() {
        for line in [
            "-e trace=foo true",
            "-p x",
            "-s",
            "--what",
            "-e what=1 true",
            "-c",
        ] {
            assert!(parsed(line).is_err(), "{line}");
        }
    }
}
