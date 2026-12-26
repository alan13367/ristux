//! `rsync`: copies files here, or between two computers, and sends only what has changed. The two
//! sides talk with version 31 of the protocol of rsync, so either of them can be the original.

mod files;
mod filter;
mod log;
mod options;
mod receiver;
mod remote;
mod report;
mod sender;
mod sums;
mod tokens;
mod wire;

use std::{
    fs::File,
    io::{self, Write},
    os::{
        fd::OwnedFd,
        unix::{ffi::OsStringExt, net::UnixStream},
    },
    process::ExitCode,
    sync::{Arc, Mutex, Weak, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

use options::{Delete, Options};
use sums::Seed;
use wire::{In, Out, SharedOut, VERSION, locked, tag, wrong};

/// One side of a transfer.
pub struct Session {
    pub out: SharedOut,
    pub seed: Seed,
    /// Whether another `rsync` started this one.
    pub is_server: bool,
    /// Whether both sides are in this process. Then only the receiver counts and says something.
    pub is_local: bool,
}

/// Why this ends before its time.
#[derive(Debug)]
pub struct Failure {
    pub code: u8,
    pub text: String,
}

impl Failure {
    pub fn new(code: u8, text: impl Into<String>) -> Self {
        Self {
            code,
            text: text.into(),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(err: io::Error) -> Self {
        use io::ErrorKind::{BrokenPipe, ConnectionReset, InvalidData, TimedOut, UnexpectedEof};
        match err.kind() {
            TimedOut => Self::new(30, "nothing came for too long"),
            UnexpectedEof | BrokenPipe | ConnectionReset => {
                Self::new(12, "connection unexpectedly closed")
            }
            InvalidData => Self::new(2, err.to_string()),
            _ => Self::new(11, report::described(&err)),
        }
    }
}

fn meaning(code: u8) -> &'static str {
    match code {
        1 => "syntax or usage error",
        2 => "protocol incompatibility",
        3 => "errors selecting input/output files, dirs",
        4 => "requested action not supported",
        5 => "error starting client-server protocol",
        10 => "error in socket IO",
        11 => "error in file IO",
        12 => "error in rsync protocol data stream",
        20 => "received SIGINT, SIGTERM, or SIGHUP",
        23 => "some files/attrs were not transferred (see previous errors)",
        24 => "some files vanished before they could be transferred",
        25 => "the --max-delete limit stopped deletions",
        30 => "timeout in data send/receive",
        126 => "remote command could not be run",
        127 => "remote command not found",
        _ => "unexplained error",
    }
}

/// Removes what is not finished when somebody ends this program.
fn watch_signals() {
    // SAFETY: The set is initialized before it is used, and lives as long as the calls.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        thread::spawn(move || {
            let mut signal = 0;
            if libc::sigwait(&set, &mut signal) == 0 {
                receiver::give_up();
                let _ = writeln!(io::stderr(), "\nrsync error: {} (code 20)", meaning(20));
                libc::_exit(20);
            }
        });
    }
}

/// The other side must not think that this one is gone, only because it has a lot to do.
fn keep_alive(out: &SharedOut, timeout: Option<u64>) {
    let Some(timeout) = timeout else {
        return;
    };
    let out: Weak<Mutex<Out>> = Arc::downgrade(out);
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs((timeout / 3).max(1)));
            let Some(out) = out.upgrade() else {
                return;
            };
            if locked(&out).message(tag::DATA, &[]).is_err() {
                return;
            }
        }
    });
}

/// Connects the two halves of one side.
fn prepare(mut input: In, out: Out, options: &Options) -> (In, SharedOut) {
    let out = Arc::new(Mutex::new(out));
    input.flushes = Some(out.clone());
    input.timeout = options.timeout.map(Duration::from_secs);
    (input, out)
}

/// Finds out what the other side can do. `knows_version` says that this happened already.
fn greet(
    input: &mut In,
    out: &SharedOut,
    options: &Options,
    knows_version: bool,
) -> io::Result<Seed> {
    const HAS_PARTS: i32 = 1;
    const LINK_TIMES: i32 = 1 << 1;
    const SAFE_LIST: i32 = 1 << 3;
    const RIGHT_SEED: i32 = 1 << 5;
    const OTHER_MARKS: i32 = 1 << 7;
    if !knows_version {
        locked(out).int(VERSION)?;
        let version = input.int()?;
        if !(20..=99).contains(&version) {
            return Err(wrong("protocol version mismatch -- is your shell clean?"));
        }
        if version < VERSION {
            let text = format!(
                "the other side knows version {version} of the protocol, but not {VERSION}"
            );
            return Err(wrong(text));
        }
    }
    let (flags, number);
    if options.is_server {
        let known = [('L', LINK_TIMES), ('f', SAFE_LIST), ('C', RIGHT_SEED)];
        let known = known
            .iter()
            .filter(|(letter, _)| options.abilities.contains(*letter));
        flags = known.fold(0, |flags, (_, flag)| flags | flag);
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        number =
            time.map_or(1, |time| time.as_micros() as i32) ^ (std::process::id() as i32) << 6 | 1;
        let mut out = locked(out);
        out.byte(flags as u8)?;
        out.int(number)?;
        out.flush()?;
    } else {
        flags = input.number()?;
        if flags & (HAS_PARTS | OTHER_MARKS) != 0 {
            return Err(wrong("the other side wants something that nobody offered"));
        }
        number = input.int()?;
    }
    input.is_split = true;
    let mut out = locked(out);
    out.flush()?;
    out.is_split = true;
    if let Some(limit) = options.limit {
        out.limit = Some((limit, Instant::now()));
    }
    Ok(Seed {
        number,
        is_first: flags & RIGHT_SEED != 0,
    })
}

/// Whether the receiver has to know the rules, because they protect files there.
fn needs_rules(options: &Options) -> bool {
    options.prune_empty || options.delete != Delete::No
}

/// `side` is the other one.
fn send_rules(out: &SharedOut, options: &Options, side: filter::Side) -> io::Result<()> {
    let mut out = locked(out);
    for rule in options.rules.list.iter().filter(|rule| rule.is_for(side)) {
        let text = rule.sent();
        out.int(text.len() as i32)?;
        out.put(&text)?;
    }
    out.int(0)
}

fn receive_rules(input: &mut In, options: &mut Options) -> io::Result<()> {
    loop {
        match input.int()? {
            0 => return Ok(()),
            len @ 1..0x1000 => {
                let text = input.exact(len as usize)?;
                options.rules.add_filter(&text).map_err(wrong)?;
            }
            _ => return Err(wrong("a rule is too long")),
        }
    }
}

/// The names of `--files-from`, as they come from the other side.
fn receive_names(input: &mut In) -> io::Result<Vec<Vec<u8>>> {
    let mut names = vec![];
    let mut name = Vec::new();
    loop {
        match input.byte()? {
            0 if name.is_empty() => return Ok(names),
            0 => names.push(std::mem::take(&mut name)),
            byte => name.push(byte),
        }
    }
}

fn names_here(options: &Options) -> Result<Option<Vec<Vec<u8>>>, Failure> {
    let list = options.files_from.as_ref();
    let names = list
        .map(|list| filter::read_list(list, options.from0))
        .transpose();
    names.map_err(|text| Failure::new(11, text))
}

/// Both sides in this process, with a socket between them.
fn copy_here(
    options: &Options,
    sources: &[Vec<u8>],
    dest: Option<Vec<u8>>,
) -> Result<(u64, u64), Failure> {
    let names = names_here(options)?;
    let (one, other) = UnixStream::pair()?;
    let side = |socket: UnixStream| -> io::Result<_> {
        let mut out = Out::new(socket.try_clone()?);
        out.is_split = true;
        out.limit = options.limit.map(|limit| (limit, Instant::now()));
        let mut input = In::new(OwnedFd::from(socket));
        input.is_split = true;
        let (input, out) = prepare(input, out, &Options::default());
        let seed = Seed {
            number: 1,
            is_first: true,
        };
        Ok((
            input,
            Session {
                out,
                seed,
                is_server: false,
                is_local: true,
            },
        ))
    };
    let (input, session) = side(one)?;
    let (back, receiving) = side(other)?;
    thread::scope(|scope| {
        let sending = scope.spawn(move || {
            // At the end, both halves of this side are closed, so the other one never waits.
            sender::run(&session, input, options, sources, names)
        });
        let result = receiver::run(&receiving, back, options, dest);
        let received = locked(&receiving.out).count;
        drop(receiving);
        let sent = sending
            .join()
            .map_err(|_| Failure::new(14, "a thread stopped"))?;
        match (sent, result) {
            // The other side only sees that this one is gone.
            (_, Err(failure)) if failure.code != 12 => Err(failure),
            (sent, result) => {
                sent?;
                result.map(|()| (log::get(&log::log().stats.received), received))
            }
        }
    })
}

/// The side that another `rsync` started, over standard input and output.
fn serve(mut words: Vec<Vec<u8>>) -> Result<(), Failure> {
    let syntax = |text: String| Failure::new(1, text);
    let mut options = Options::parse(&words).map_err(syntax)?;
    let mut input = In::new(standard(0)?.into());
    if options.secluded {
        // The paths come here, where no shell changes them. The first word is the name of the program.
        words.extend(receive_names(&mut input)?.into_iter().skip(1));
        options = Options::parse(&words).map_err(syntax)?;
    }
    let (mut input, out) = prepare(input, Out::new(standard(1)?), &options);
    let seed = greet(&mut input, &out, &options, false)?;
    report::speak_through(out.clone());
    keep_alive(&out, options.timeout);
    watch_signals();
    if options.is_sender || needs_rules(&options) {
        receive_rules(&mut input, &mut options)?;
    }
    if options.is_sender {
        options.add_cvs().map_err(syntax)?;
    }
    log::begin(&options, options.is_sender, Some(out.clone()), "");
    let session = Session {
        out,
        seed,
        is_server: true,
        is_local: false,
    };
    // The first one is always a dot.
    let paths = options.paths.get(1..).unwrap_or_default();
    if !options.is_sender {
        return receiver::run(&session, input, &options, paths.first().cloned());
    }
    let names = match options.files_from.as_deref() {
        Some(b"-") => Some(receive_names(&mut input)?),
        _ => names_here(&options)?,
    };
    Ok(sender::run(&session, input, &options, paths, names)?)
}

fn standard(number: i32) -> io::Result<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: The copy belongs to nobody else.
    match unsafe { libc::fcntl(number, libc::F_DUPFD_CLOEXEC, 3) } {
        -1 => Err(io::Error::last_os_error()),
        copy => Ok(unsafe { File::from_raw_fd(copy) }),
    }
}

/// The side that a person started, with the other one behind `input` and `out`.
fn transfer(
    link: remote::Link,
    options: &mut Options,
    is_sender: bool,
    sources: &[Vec<u8>],
    dest: Option<Vec<u8>>,
) -> Result<(u64, u64), Failure> {
    let host = link.host.clone();
    let mut child = link.child;
    let (mut input, out) = prepare(link.input, link.out, options);
    watch_signals();
    let result = (|| -> Result<_, Failure> {
        let seed = greet(&mut input, &out, options, link.knows_version)?;
        keep_alive(&out, options.timeout);
        log::begin(options, is_sender, None, &host);
        if !is_sender || needs_rules(options) {
            let side = if is_sender {
                filter::Side::Receiver
            } else {
                filter::Side::Sender
            };
            send_rules(&out, options, side)?;
        }
        let session = Session {
            out: out.clone(),
            seed,
            is_server: false,
            is_local: false,
        };
        let list = options.files_from.as_deref();
        let names = if list.is_some_and(|list| list.starts_with(b":")) {
            None
        } else {
            names_here(options)?
        };
        if is_sender {
            sender::run(&session, input, options, sources, names)?;
        } else {
            for name in names.into_iter().flatten() {
                locked(&out).put(&[&name[..], b"\0"].concat())?;
            }
            if list.is_some_and(|list| !list.starts_with(b":")) {
                locked(&out).byte(0)?;
            }
            receiver::run(&session, input, options, dest)?;
        }
        let _ = locked(&out).flush();
        Ok(())
    })();
    let count = locked(&out).count;
    drop(out);
    // Whoever got no answer finds the reason in how the other side ended.
    let status = child.as_mut().and_then(|child| child.wait().ok());
    let code = match report::REMOTE_CODE.load(Ordering::Relaxed) {
        0 => status.map_or(0, |status| status.code().unwrap_or(255) as u8),
        code => code,
    };
    match result {
        Err(failure) if failure.code == 12 && code != 0 => Err(Failure::new(code, failure.text)),
        Err(failure) => Err(failure),
        Ok(()) => {
            if ![0, 23, 24, 25].contains(&code) {
                return Err(Failure::new(code, ""));
            }
            report::note(match code {
                23 => report::TRANSFER,
                24 => report::VANISHED,
                25 => report::LIMIT,
                _ => 0,
            });
            Ok((count, log::get(&log::log().stats.received)))
        }
    }
}

fn run() -> Result<(), Failure> {
    let words: Vec<Vec<u8>> = std::env::args_os()
        .skip(1)
        .map(OsStringExt::into_vec)
        .collect();
    if words.first().is_some_and(|word| word == b"--server") {
        return serve(words);
    }
    let syntax = |text: String| Failure::new(1, text);
    let mut options = Options::parse(&words).map_err(syntax)?;
    if options.shows_version {
        println!(
            "rsync  version 3.4.0  protocol version {VERSION}\n\nThis is the rsync of Ristux. It knows zlibx and zlib to compress, and MD5 for sums."
        );
        return Ok(());
    }
    if options.shows_help || options.paths.is_empty() {
        if options.shows_help {
            print!("{}", options::HELP);
            return Ok(());
        }
        eprint!("{}", options::HELP);
        return Err(Failure::new(1, ""));
    }
    report::IS_QUIET.store(options.is_quiet, Ordering::Relaxed);
    let mut paths = std::mem::take(&mut options.paths);
    let dest = if paths.len() > 1 && !options.list_only {
        paths.pop()
    } else {
        None
    };
    if dest.is_none() {
        options.list_only = true;
        options.is_dry = true;
        options.dirs |= !options.recursive;
    }
    let route = remote::Route::find(&paths, dest.as_deref()).map_err(syntax)?;
    let is_sender = matches!(route, remote::Route::To(..));
    let says_start = options.verbose > 0 || options.progress;
    let start = move |is_sender: bool| {
        if says_start {
            report::info(if is_sender {
                "sending incremental file list\n"
            } else {
                "receiving incremental file list\n"
            });
        }
    };
    let (sent, received) = match route {
        remote::Route::Here => {
            log::begin(&options, false, None, "");
            watch_signals();
            start(true);
            copy_here(&options, &paths, dest)?
        }
        remote::Route::To(host, path) => {
            let link = remote::connect(&host, &options, is_sender, &[path])?;
            start(true);
            transfer(link, &mut options, true, &paths, None)?
        }
        remote::Route::From(host, paths) => {
            if host.is_daemon && paths.iter().all(Vec::is_empty) {
                return remote::list_modules(&host);
            }
            let link = remote::connect(&host, &options, is_sender, &paths)?;
            start(false);
            transfer(link, &mut options, false, &[], dest)?
        }
    };
    log::log().end(sent, received, options.stats);
    Ok(())
}

fn main() -> ExitCode {
    let result = run();
    let is_server = std::env::args_os()
        .nth(1)
        .is_some_and(|word| word == "--server");
    let (code, text) = match result {
        Ok(()) => (report::status(), String::new()),
        Err(failure) => (failure.code, failure.text),
    };
    if !text.is_empty() {
        report::fatal(&text, code);
    }
    // The other side says it, if this one was started by it.
    if code != 0 && !is_server {
        let kind = if code == 24 { "warning" } else { "error" };
        let _ = io::stdout().flush();
        eprintln!("rsync {kind}: {} (code {code})", meaning(code));
    }
    ExitCode::from(code)
}
