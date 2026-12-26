//! Shows the system calls that a program makes, and the signals that it gets.
//!
//! The output is that of the original `strace`, because people and coding agents know it. Calls
//! that only Ristux has are there, too.

mod arguments;
mod calls;
mod filter;
mod names;
mod options;
mod print;
mod summary;
mod trace;

use std::{
    collections::{BTreeMap, HashMap},
    ffi::CString,
    fs::{self, File},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::PermissionsExt},
    },
    process::ExitCode,
    ptr,
    sync::atomic::{AtomicI32, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use arguments::{Args, Outcome};
use calls::{CALLS, Call};
use options::{Options, Stamp, Status};
use print::Printer;
use ristux_programs::dates;
use summary::Summary;
use trace::{Stop, StopKind};

/// The signal that should end this program.
static ENDING: AtomicI32 = AtomicI32::new(0);

extern "C" fn note_signal(signal: i32) {
    ENDING.store(signal, Ordering::Relaxed);
}

/// A call that has begun.
struct Running {
    call: Option<usize>,
    number: u64,
    args: Args,
    began: Instant,
    /// Time on a CPU until then
    used: u64,
    /// Whether anybody wants to see it.
    is_shown: bool,
    /// Whether its beginning was printed, and so many of its arguments.
    is_begun: bool,
    printed: usize,
    /// Which fault makes it do something else.
    fault: Option<usize>,
}

#[derive(Default)]
struct Tracee {
    running: Option<Running>,
    /// Until it runs the program that the user has named.
    is_hidden: bool,
    /// Whether it has tried that.
    has_started: bool,
    /// The number of the last call, and where it was made.
    last: Option<(u64, u64)>,
    /// How often calls came that a fault is meant for.
    counts: HashMap<(usize, usize), u64>,
}

struct Tracer {
    options: Options,
    tracees: BTreeMap<i32, Tracee>,
    /// The process that the user has started, and how it has ended.
    child: i32,
    status: Option<i32>,
    output: Option<File>,
    /// One for each process, with `-ff`.
    outputs: HashMap<i32, File>,
    /// Whose line has no end yet, and its length.
    open_line: Option<i32>,
    column: usize,
    last_stamp: Option<Instant>,
    summary: Summary,
}

fn complain(text: &str) {
    eprintln!("strace: {text}");
}

/// Finds a program as a shell does.
fn find_program(name: &str) -> Result<String, String> {
    let is_program = |path: &str| {
        fs::metadata(path).is_ok_and(|it| it.is_file() && it.permissions().mode() & 0o111 != 0)
    };
    if name.contains('/') {
        return match fs::metadata(name) {
            Ok(_) => Ok(name.into()),
            Err(err) => Err(format!("Cannot stat '{name}': {}", meaning(&err))),
        };
    }
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':')
        .map(|directory| match directory {
            "" => name.into(),
            directory => format!("{directory}/{name}"),
        })
        .find(|path| is_program(path))
        .ok_or_else(|| format!("Cannot find executable '{name}'"))
}

/// Starts the program. It waits until somebody watches it.
fn start(options: &Options) -> Result<i32, String> {
    let program = find_program(&options.command[0])?;
    let text = |text: &str| CString::new(text).map_err(|err| err.to_string());
    let path = text(&program)?;
    let args: Vec<_> = options
        .command
        .iter()
        .map(|it| text(it))
        .collect::<Result<_, _>>()?;
    let mut environment: Vec<_> = std::env::vars_os().collect();
    for change in &options.environment {
        let (name, value) = match change.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (change.as_str(), None),
        };
        environment.retain(|(known, _)| known != name);
        environment.extend(value.map(|value| (name.into(), value.into())));
    }
    let environment: Vec<_> = environment
        .iter()
        .filter_map(|(name, value)| {
            CString::new([name.as_bytes(), b"=", value.as_bytes()].concat()).ok()
        })
        .collect();
    let list = |texts: &[CString]| -> Vec<*const libc::c_char> {
        let pointers = texts.iter().map(|text| text.as_ptr());
        pointers.chain([ptr::null()]).collect()
    };
    let (args, environment) = (list(&args), list(&environment));
    let (wait, go) = io::pipe().map_err(|err| format!("pipe: {err}"))?;
    // SAFETY: this program has one thread. The child only calls the kernel.
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => return Err(format!("fork: {}", io::Error::last_os_error())),
        0 => {
            drop(go);
            let mut byte = 0u8;
            // SAFETY: all of these have what the calls need. The other side only closes the pipe.
            unsafe {
                libc::read(wait.as_raw_fd(), (&raw mut byte).cast(), 1);
                libc::execve(path.as_ptr(), args.as_ptr(), environment.as_ptr());
            }
            complain(&format!("exec: {}", meaning(&io::Error::last_os_error())));
            // SAFETY: nothing is left to do.
            unsafe { libc::_exit(1) }
        }
        _ => {}
    }
    trace::seize(pid, options.trace_options())
        .map_err(|err| format!("attach: ptrace(PTRACE_SEIZE, {pid}): {}", meaning(&err)))?;
    drop(go);
    Ok(pid)
}

/// What an error means, without its number.
fn meaning(err: &io::Error) -> String {
    let number = err.raw_os_error().unwrap_or(0);
    match names::error(number.into()) {
        Some((_, meaning)) => meaning.into(),
        None => err.to_string(),
    }
}

/// All threads of a process, with the first one first.
fn threads_of(pid: i32) -> Vec<i32> {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return vec![pid];
    };
    let names = entries.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok());
    let mut threads: Vec<i32> = names.filter(|tid| *tid != pid).collect();
    threads.sort();
    threads.insert(0, pid);
    threads
}

impl Tracer {
    // Output

    fn write(&mut self, pid: i32, text: &str) {
        self.column = match text.rfind('\n') {
            Some(at) => text.len() - at - 1,
            None => self.column + text.len(),
        };
        let result = match (&self.options.output, self.options.is_separate) {
            (Some(path), true) => {
                let file = self.outputs.entry(pid).or_insert_with(|| {
                    let file = options::create(&format!("{path}.{pid}"), self.options.appends);
                    let file = file.map(|(file, _)| file);
                    file.unwrap_or_else(|err| {
                        complain(&err);
                        std::process::exit(1);
                    })
                });
                file.write_all(text.as_bytes())
            }
            _ => match &mut self.output {
                Some(file) => file.write_all(text.as_bytes()),
                None => io::stderr().write_all(text.as_bytes()),
            },
        };
        // Nobody could read a message about this.
        let _ = result;
    }

    fn stamp(&mut self) -> String {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let (seconds, micros) = (since.as_secs(), since.subsec_micros());
        let mut text = String::new();
        if self.options.is_relative {
            let now = Instant::now();
            let past = self
                .last_stamp
                .replace(now)
                .map_or(Duration::ZERO, |last| now - last);
            text += &format!("{:6}.{:06} ", past.as_secs(), past.subsec_micros());
        }
        let clock = || {
            let tm = dates::parts(seconds as i64, false);
            format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
        };
        match self.options.stamp {
            Stamp::None => {}
            Stamp::Seconds => text += &format!("{} ", clock()),
            Stamp::Micros => text += &format!("{}.{micros:06} ", clock()),
            Stamp::Unix => text += &format!("{seconds}.{micros:06} "),
        }
        text
    }

    /// Begins a line. One without an end gets it.
    fn begin_line(&mut self, pid: i32) {
        if let Some(open) = self.open_line.take()
            && !self.options.is_separate
        {
            self.write(open, " <unfinished ...>\n");
        }
        let has_file = self.options.output.is_some();
        let prefix = match (has_file, self.options.follows) {
            _ if self.options.is_separate => String::new(),
            (true, true) => format!("{pid:<5} "),
            (false, _) if self.tracees.len() > 1 => format!("[pid {pid:5}] "),
            _ => String::new(),
        };
        self.column = 0;
        let mut start = prefix + &self.stamp();
        let last = self.tracees.get(&pid).and_then(|tracee| tracee.last);
        if self.options.has_numbers {
            start += &last.map_or("[????] ".into(), |(number, _)| format!("[{number:4}] "));
        }
        if self.options.has_places {
            let unknown = || format!("[{}] ", "?".repeat(16));
            start += &last
                .filter(|(_, place)| *place != u64::MAX)
                .map_or_else(unknown, |(_, place)| format!("[{place:016x}] "));
        }
        self.write(pid, &start);
    }

    fn line(&mut self, pid: i32, text: &str) {
        self.begin_line(pid);
        self.write(pid, text);
        self.write(pid, "\n");
    }

    /// Says something about the work of this program.
    fn note(&mut self, text: &str) {
        if self.options.quiet.attach || self.options.output.is_some() && self.child != 0 {
            return;
        }
        if let Some(open) = self.open_line.take() {
            self.write(open, " <unfinished ...>\n");
        }
        complain(text);
        self.column = 0;
    }

    /// Fills the line up to the column for results, and prints one.
    fn result(&mut self, pid: i32, text: &str) {
        let missing = self.options.column.saturating_sub(self.column + 1).max(1);
        let filler = " ".repeat(missing);
        self.write(pid, &format!("){}= {text}", &filler[..missing]));
    }

    // Calls

    fn is_wanted(&self, pid: i32, call: Option<usize>, args: &Args) -> bool {
        if !self.options.calls.has(call) {
            return false;
        }
        if self.options.paths.is_empty() {
            return true;
        }
        let Some(call) = call.map(|index| &CALLS[index]) else {
            return false;
        };
        call.args.iter().zip(args).any(|(arg, value)| match arg {
            calls::Arg::Path => {
                let mut path = print::read(pid, *value, 4096);
                let end = path.iter().position(|byte| *byte == 0);
                path.truncate(end.unwrap_or(0));
                self.options.paths.has(&path)
            }
            calls::Arg::File => {
                let path = fs::read_link(format!("/proc/{pid}/fd/{}", *value as i32));
                path.is_ok_and(|path| self.options.paths.has(path.as_os_str().as_bytes()))
            }
            _ => false,
        })
    }

    fn is_raw(&self, call: Option<usize>) -> bool {
        self.options.raw.as_ref().is_some_and(|raw| raw.has(call))
    }

    fn name_of(call: Option<usize>, number: u64) -> String {
        match call {
            Some(index) => CALLS[index].name.into(),
            None => format!("syscall_{number:#x}"),
        }
    }

    /// Prints arguments, beginning with the one at `from`, until one says nothing yet. Returns
    /// how many are printed then.
    fn arguments(
        &self,
        pid: i32,
        running: &Running,
        from: usize,
        outcome: Option<Outcome>,
    ) -> (String, usize) {
        let mut out = Printer {
            pid,
            style: &self.options.style,
            out: String::new(),
        };
        let args = &running.args;
        let is_raw = self
            .options
            .raw
            .as_ref()
            .is_some_and(|raw| raw.has(running.call));
        let Some(call) = running.call.map(|index| &CALLS[index]).filter(|_| !is_raw) else {
            let count = running.call.map_or(6, |index| CALLS[index].args.len());
            if from == 0 {
                let texts: Vec<_> = args[..count].iter().map(|it| print::number(*it)).collect();
                out.put(texts.join(", "));
            }
            return (out.out, count);
        };
        let shown = arguments::shown(call, args);
        let mut printed = from;
        for index in shown.iter().skip(from) {
            // What comes before a value that is not there yet can be printed with its comma.
            let is_late = outcome.is_none() && arguments::is_late(call, *index, args);
            // The rest of `clone` begins with a comma, if there is one.
            let is_rest = matches!(call.args[*index], calls::Arg::CloneRest);
            if printed > 0 && !(from > 0 && printed == from) && !is_rest {
                out.put(", ");
            }
            if is_late {
                break;
            }
            arguments::print(&mut out, call, *index, args, outcome);
            printed += 1;
        }
        (out.out, printed)
    }

    fn begin_call(&mut self, pid: i32, number: u64, args: Args, place: u64, used: u64) {
        let call = calls::find(number);
        let is_exec = call.is_some_and(|index| CALLS[index].name.starts_with("execve"));
        if let Some(tracee) = self.tracees.get_mut(&pid)
            && is_exec
        {
            tracee.is_hidden = false;
        }
        if let Some(tracee) = self.tracees.get_mut(&pid) {
            tracee.last = Some((number, place));
        }
        let is_hidden = self.tracees.get(&pid).is_none_or(|tracee| tracee.is_hidden);
        let is_shown = !is_hidden && self.is_wanted(pid, call, &args);
        let mut running = Running {
            call,
            number,
            args,
            began: Instant::now(),
            used,
            is_shown,
            is_begun: false,
            printed: 0,
            fault: None,
        };
        if !is_hidden {
            running.fault = self.fault_for(pid, call);
        }
        // With a filter for results, nothing can be printed before there is one.
        let is_printed = is_shown && self.options.prints_calls();
        if is_printed && self.options.status == Status::Any {
            self.print_begin(pid, &mut running, None);
        }
        if let Some(fault) = running.fault.map(|index| &self.options.faults[index]) {
            if fault.result.is_some() {
                trace::change(pid, Some(u64::MAX), None);
            }
            thread::sleep(Duration::from_micros(fault.delay_before));
        }
        // The times above are not those of the call.
        running.began = Instant::now();
        if let Some(tracee) = self.tracees.get_mut(&pid) {
            tracee.running = Some(running);
        }
    }

    fn print_begin(&mut self, pid: i32, running: &mut Running, outcome: Option<Outcome>) {
        let (text, printed) = self.arguments(pid, running, 0, outcome);
        self.begin_line(pid);
        let name = Self::name_of(running.call, running.number);
        self.write(pid, &format!("{name}({text}"));
        self.open_line = Some(pid);
        (running.is_begun, running.printed) = (true, printed);
    }

    /// Finds what the user wants to go wrong with a call.
    fn fault_for(&mut self, pid: i32, call: Option<usize>) -> Option<usize> {
        let tracee = self.tracees.get_mut(&pid)?;
        // As with the original, the last one counts.
        let mut faults = self.options.faults.iter().enumerate().rev();
        let (index, fault) = faults.find(|(_, fault)| fault.has(call))?;
        let count = tracee
            .counts
            .entry((index, call.unwrap_or(usize::MAX)))
            .or_default();
        *count += 1;
        fault.is_due(*count).then_some(index)
    }

    /// Returns the signal that the program gets because of a fault.
    fn end_call(&mut self, pid: i32, value: i64, is_error: bool, used: u64) -> i32 {
        let running = self
            .tracees
            .get_mut(&pid)
            .and_then(|tracee| tracee.running.take());
        let Some(mut running) = running else {
            return 0;
        };
        let time = running.began.elapsed();
        let mut outcome = Outcome { value, is_error };
        let mut signal = 0;
        let mut is_injected = false;
        if let Some(fault) = running.fault.map(|index| &self.options.faults[index]) {
            if let Some(result) = fault.result {
                trace::change(pid, None, Some(result));
                outcome = Outcome {
                    value: result,
                    is_error: (-4095..0).contains(&result),
                };
                is_injected = true;
            }
            signal = fault.signal.unwrap_or(0);
            thread::sleep(Duration::from_micros(fault.delay_after));
        }
        // What follows a failed start is this program, which says why.
        if let Some(tracee) = self.tracees.get_mut(&pid)
            && !tracee.has_started
            && pid == self.child
        {
            tracee.is_hidden = outcome.is_error;
            tracee.has_started = true;
        }
        if !running.is_shown {
            return signal;
        }
        let used = match self.options.counts_real_time {
            true => time,
            false => Duration::from_micros(used.saturating_sub(running.used)),
        };
        let is_fitting = match self.options.status {
            Status::Any => true,
            Status::Successful => !outcome.is_error,
            Status::Failed => outcome.is_error,
        };
        if is_fitting {
            let name = Self::name_of(running.call, running.number);
            self.summary.add(&name, used, outcome.is_error);
        }
        if !self.options.prints_calls() || !is_fitting {
            return signal;
        }
        if running.is_begun {
            let (text, _) = self.arguments(pid, &running, running.printed, Some(outcome));
            self.go_on_with(pid, &running);
            self.write(pid, &text);
        } else {
            self.print_begin(pid, &mut running, Some(outcome));
        }
        let mut out = Printer {
            pid,
            style: &self.options.style,
            out: String::new(),
        };
        let call: Option<&Call> = running.call.map(|index| &CALLS[index]);
        if self.is_raw(running.call) && !outcome.is_error {
            out.put(print::number(outcome.value as u64));
        } else {
            arguments::print_result(&mut out, call, &running.args, outcome);
        }
        let mut text = out.out;
        if is_injected {
            text += " (INJECTED)";
        }
        if self.options.has_times {
            text += &format!(" <{}.{:06}>", time.as_secs(), time.subsec_micros());
        }
        self.result(pid, &(text + "\n"));
        self.open_line = None;
        signal
    }

    /// Goes back to the line of a call that has begun, or to a new one for it.
    fn go_on_with(&mut self, pid: i32, running: &Running) {
        if self.open_line == Some(pid) || self.options.is_separate {
            return;
        }
        self.begin_line(pid);
        let name = Self::name_of(running.call, running.number);
        self.write(pid, &format!("<... {name} resumed>"));
    }

    // Threads and processes

    fn add(&mut self, pid: i32) {
        if self.tracees.contains_key(&pid) {
            return;
        }
        self.tracees.insert(pid, Tracee::default());
        self.note(&format!("Process {pid} attached"));
    }

    /// Prints the end of a call that never gives a result.
    fn abandon_call(&mut self, pid: i32) {
        let running = self
            .tracees
            .get_mut(&pid)
            .and_then(|tracee| tracee.running.take());
        let Some(running) = running.filter(|running| running.is_begun) else {
            return;
        };
        let count = running.call.map_or(6, |index| {
            arguments::shown(&CALLS[index], &running.args).len()
        });
        if self.open_line == Some(pid) && running.printed < count {
            self.write(pid, " <unfinished ...>");
        } else {
            self.go_on_with(pid, &running);
        }
        self.result(pid, "?\n");
        self.open_line = None;
    }

    fn end(&mut self, pid: i32, status: i32) {
        if !self.tracees.contains_key(&pid) {
            return;
        }
        self.abandon_call(pid);
        let text = match status & 0x7f {
            0 => format!("+++ exited with {} +++", status >> 8 & 0xff),
            signal => {
                let dumped = if status & 0x80 != 0 {
                    " (core dumped)"
                } else {
                    ""
                };
                format!("+++ killed by {}{dumped} +++", print::signal(signal as u64))
            }
        };
        // Nobody knows where it was then.
        if let Some(tracee) = self.tracees.get_mut(&pid) {
            tracee.last = tracee.last.map(|(number, _)| (number, u64::MAX));
        }
        if !self.options.quiet.exit && self.options.prints_calls() {
            self.line(pid, &text);
        }
        self.tracees.remove(&pid);
        self.outputs.remove(&pid);
        if pid == self.child {
            self.status = Some(status);
        }
    }

    /// Does what a stop asks for, and lets the thread go on.
    fn stopped(&mut self, pid: i32, status: i32, used: u64) {
        const CALL: i32 = libc::SIGTRAP | 0x80;
        let (signal, event) = (status >> 8 & 0xff, status >> 16);
        // A new one can stop before its maker says that there is one.
        self.add(pid);
        match event {
            0 if signal == CALL => {
                let signal = match trace::stop(pid) {
                    Some(Stop {
                        kind: StopKind::Begin { number, mut args },
                        place,
                        stack,
                    }) => {
                        let call = calls::find(number).map(|index| CALLS[index].name);
                        if call == Some("rt_sigreturn") {
                            args[0] = stack;
                        }
                        self.begin_call(pid, number, args, place, used);
                        0
                    }
                    Some(Stop {
                        kind: StopKind::End { value, is_error },
                        ..
                    }) => self.end_call(pid, value, is_error, used),
                    _ => 0,
                };
                trace::go_on(pid, signal);
            }
            0 => {
                let is_hidden = self.tracees[&pid].is_hidden;
                if !is_hidden
                    && self.options.signals.contains(&signal)
                    && self.options.prints_calls()
                    && let Some(info) = trace::signal(pid)
                {
                    let text = print::signal_information(&info);
                    let name = print::signal(signal as u64);
                    self.line(pid, &format!("--- {name} {text} ---"));
                }
                trace::go_on(pid, signal);
            }
            libc::PTRACE_EVENT_STOP if signal != libc::SIGTRAP => {
                if self.options.signals.contains(&signal) && self.options.prints_calls() {
                    let name = print::signal(signal as u64);
                    self.line(pid, &format!("--- stopped by {name} ---"));
                }
                trace::listen(pid);
            }
            libc::PTRACE_EVENT_EXEC => {
                let old = trace::message(pid);
                if old != pid
                    && let Some(tracee) = self.tracees.remove(&old)
                {
                    let text = format!("+++ superseded by execve in pid {old} +++");
                    self.line(pid, &text);
                    self.tracees.insert(pid, tracee);
                }
                trace::go_on(pid, 0);
            }
            _ => trace::go_on(pid, 0),
        }
    }

    fn attach(&mut self, pid: i32) -> Result<(), String> {
        let threads = match self.options.follows {
            true => threads_of(pid),
            false => vec![pid],
        };
        for tid in &threads {
            let result = trace::seize(*tid, self.options.trace_options());
            match result {
                Ok(()) => {
                    self.tracees.insert(*tid, Tracee::default());
                }
                // Another thread can end meanwhile.
                Err(err) if *tid == pid => {
                    let meaning = meaning(&err);
                    return Err(format!("attach: ptrace(PTRACE_SEIZE, {pid}): {meaning}"));
                }
                Err(_) => {}
            }
        }
        let count = match threads.len() {
            1 => String::new(),
            count => format!(" with {count} threads"),
        };
        self.note(&format!("Process {pid} attached{count}"));
        Ok(())
    }

    /// Lets everything go on without this program, or ends what it has started.
    fn give_up(&mut self, signal: i32) {
        if self.open_line.take().is_some() {
            self.write(0, " <detached ...>\n");
        }
        if self.child != 0 {
            // SAFETY: the process is a child of this one, and was not waited for.
            unsafe {
                libc::kill(self.child, libc::SIGCONT);
                libc::kill(self.child, signal);
            }
        }
        // Those that run are free as soon as this program has ended.
        let all: Vec<_> = self.tracees.keys().copied().collect();
        for pid in all {
            trace::detach(pid);
            self.note(&format!("Process {pid} detached"));
        }
    }

    /// Returns how this program ends.
    fn run(&mut self) -> Result<i32, String> {
        while !self.tracees.is_empty() {
            let signal = ENDING.load(Ordering::Relaxed);
            if signal != 0 {
                self.give_up(signal);
                return Ok(signal);
            }
            let change = match trace::wait() {
                Ok(change) => change,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.raw_os_error() == Some(libc::ECHILD) => break,
                Err(err) => return Err(format!("wait4: {err}")),
            };
            match change.status & 0xff {
                0x7f => self.stopped(change.pid, change.status, change.used),
                _ => self.end(change.pid, change.status),
            }
        }
        Ok(self.status.unwrap_or(0))
    }
}

fn run() -> Result<i32, String> {
    let mut options = match options::parse(std::env::args_os().skip(1))? {
        Some(options) => options,
        None => return Ok(0),
    };
    let (output, reader) = match (&options.output, options.is_separate) {
        (Some(path), false) => {
            let (file, reader) = options::create(path, options.appends)?;
            (Some(file), reader)
        }
        _ => (None, None),
    };
    let child = match options.command.is_empty() {
        true => 0,
        false => start(&options)?,
    };
    let pids = std::mem::take(&mut options.pids);
    let has_file = options.output.is_some();
    let mut tracer = Tracer {
        options,
        tracees: BTreeMap::new(),
        child,
        status: None,
        output,
        outputs: HashMap::new(),
        open_line: None,
        column: 0,
        last_stamp: None,
        summary: Summary::default(),
    };
    if child != 0 {
        let tracee = Tracee {
            is_hidden: true,
            ..Tracee::default()
        };
        tracer.tracees.insert(child, tracee);
    }
    match has_file && child != 0 {
        true => trace::block_signals(),
        false => trace::catch_signals(note_signal),
    }
    for pid in pids {
        tracer.attach(pid)?;
    }
    let status = tracer.run();
    if tracer.options.has_summary {
        let text = tracer.summary.text(&tracer.options.order);
        tracer.write(0, &text);
    }
    tracer.output = None;
    if let Some(mut reader) = reader {
        let _ = reader.wait();
    }
    status
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => {
            if status & 0x7f != 0 {
                trace::end_by(status & 0x7f);
            }
            ExitCode::from((status >> 8) as u8)
        }
        Err(why) => {
            complain(&why);
            ExitCode::FAILURE
        }
    }
}
