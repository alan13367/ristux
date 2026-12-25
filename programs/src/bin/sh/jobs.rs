//! Processes, signals, and what `trap` says about them.

use std::{
    collections::{BTreeMap, HashMap},
    io, ptr,
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::state::{Flow, Run, Setting, Shell, write_to};

const SIGNAL_COUNT: usize = 65;

static ARRIVED: [AtomicBool; SIGNAL_COUNT] = [const { AtomicBool::new(false) }; SIGNAL_COUNT];
static ANY_ARRIVED: AtomicBool = AtomicBool::new(false);

pub const SIGNALS: &[(i32, &str, &str)] = &[
    (libc::SIGHUP, "HUP", "Hangup"),
    (libc::SIGINT, "INT", "Interrupt"),
    (libc::SIGQUIT, "QUIT", "Quit"),
    (libc::SIGILL, "ILL", "Illegal instruction"),
    (libc::SIGTRAP, "TRAP", "Trace/breakpoint trap"),
    (libc::SIGABRT, "ABRT", "Aborted"),
    (libc::SIGBUS, "BUS", "Bus error"),
    (libc::SIGFPE, "FPE", "Floating point exception"),
    (libc::SIGKILL, "KILL", "Killed"),
    (libc::SIGUSR1, "USR1", "User defined signal 1"),
    (libc::SIGSEGV, "SEGV", "Segmentation fault"),
    (libc::SIGUSR2, "USR2", "User defined signal 2"),
    (libc::SIGPIPE, "PIPE", "Broken pipe"),
    (libc::SIGALRM, "ALRM", "Alarm clock"),
    (libc::SIGTERM, "TERM", "Terminated"),
    (16, "STKFLT", "Stack fault"),
    (libc::SIGCHLD, "CHLD", "Child exited"),
    (libc::SIGCONT, "CONT", "Continued"),
    (libc::SIGSTOP, "STOP", "Stopped (signal)"),
    (libc::SIGTSTP, "TSTP", "Stopped"),
    (libc::SIGTTIN, "TTIN", "Stopped (tty input)"),
    (libc::SIGTTOU, "TTOU", "Stopped (tty output)"),
    (libc::SIGURG, "URG", "Urgent I/O condition"),
    (libc::SIGXCPU, "XCPU", "CPU time limit exceeded"),
    (libc::SIGXFSZ, "XFSZ", "File size limit exceeded"),
    (libc::SIGVTALRM, "VTALRM", "Virtual timer expired"),
    (libc::SIGPROF, "PROF", "Profiling timer expired"),
    (libc::SIGWINCH, "WINCH", "Window changed"),
    (libc::SIGIO, "IO", "I/O possible"),
    (30, "PWR", "Power failure"),
    (libc::SIGSYS, "SYS", "Bad system call"),
];

/// Signals that the terminal sends to those who may not use it, and that somebody types.
const TERMINAL_SIGNALS: [i32; 5] = [
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTSTP,
    libc::SIGTTIN,
    libc::SIGTTOU,
];

/// What `trap` can wait for that is no signal.
pub const EXIT: i32 = 0;
pub const DEBUG: i32 = 1000;
pub const ERR: i32 = 1001;
pub const RETURN: i32 = 1002;

pub fn signal_name(signal: i32) -> Option<&'static str> {
    SIGNALS
        .iter()
        .find(|entry| entry.0 == signal)
        .map(|entry| entry.1)
}

/// The number of a signal that is written as a number or a name, with or without `SIG`.
pub fn signal_number(text: &str) -> Option<i32> {
    if let Ok(number) = text.parse::<i32>() {
        return (0..SIGNAL_COUNT as i32).contains(&number).then_some(number);
    }
    let name = text.to_ascii_uppercase();
    match name.as_str() {
        "EXIT" => return Some(EXIT),
        "DEBUG" => return Some(DEBUG),
        "ERR" => return Some(ERR),
        "RETURN" => return Some(RETURN),
        _ => {}
    }
    let name = name.strip_prefix("SIG").unwrap_or(&name);
    SIGNALS
        .iter()
        .find(|entry| entry.1 == name)
        .map(|entry| entry.0)
}

extern "C" fn arrive(signal: i32) {
    if let Some(arrived) = ARRIVED.get(signal as usize) {
        arrived.store(true, Ordering::Relaxed);
        ANY_ARRIVED.store(true, Ordering::Relaxed);
    }
}

extern "C" fn ignore_child(_: i32) {}

/// Signals that end the shell, but only after the command for `EXIT`.
const ENDING_SIGNALS: [i32; 3] = [libc::SIGHUP, libc::SIGINT, libc::SIGTERM];

/// Sets what a signal does. Calls of the system are interrupted by it if the flag is set.
fn set_action(signal: i32, action: libc::sighandler_t, interrupts: bool) {
    // SAFETY: The structure is filled in, and the function has the right type for one.
    unsafe {
        let mut new: libc::sigaction = std::mem::zeroed();
        new.sa_sigaction = action;
        new.sa_flags = if interrupts { 0 } else { libc::SA_RESTART };
        libc::sigemptyset(&mut new.sa_mask);
        libc::sigaction(signal, &new, ptr::null_mut());
    }
}

fn is_ignored(signal: i32) -> bool {
    // SAFETY: The structure is valid for the result.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, ptr::null(), &mut old);
        old.sa_sigaction == libc::SIG_IGN
    }
}

#[derive(Default)]
pub struct Traps {
    /// The commands for signals and events. Empty ones ignore them.
    pub commands: BTreeMap<i32, Rc<[u8]>>,
    /// Those of the shell that this one came from, which `trap` still shows.
    pub inherited: BTreeMap<i32, Rc<[u8]>>,
    /// Signals that were ignored when the shell started, and stay so.
    pub ignored: Vec<i32>,
    /// The signals and events whose commands run now.
    running: Vec<i32>,
    /// Whether `DEBUG` has already seen the next simple command.
    pub has_shown: bool,
}

impl Traps {
    /// Whether the text of commands is needed. While one for a signal or an event runs, it
    /// wants to know the command before.
    pub fn wants_text(&self) -> bool {
        !self.commands.is_empty() && self.running.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    Running,
    Stopped(i32),
    /// With what the system says about the end.
    Ended(i32),
}

pub struct Process {
    pub id: i32,
    pub state: State,
}

pub struct Job {
    /// 0 for one that has the terminal, and was never in the background.
    pub number: usize,
    pub group: i32,
    pub processes: Vec<Process>,
    pub text: Rc<str>,
    pub in_background: bool,
    /// Whether the user knows about the current state.
    pub is_reported: bool,
    /// Rises whenever a job is used, to find the last ones.
    used: u64,
}

#[derive(Default)]
pub struct Jobs {
    pub all: Vec<Job>,
    /// Those of the shell that this one came from, which `jobs` still shows.
    pub inherited: Vec<Job>,
    /// The status of processes that ended and belong to no job any more.
    ended: HashMap<i32, i32>,
    pub last: Option<i32>,
    uses: u64,
    /// The terminal, if this shell controls who may use it.
    pub terminal: Option<i32>,
    own_group: i32,
    modes: Option<libc::termios>,
}

/// What a script sees as the status of a process.
pub fn exit_code(status: i32) -> i32 {
    match status & 0x7f {
        0 => status >> 8 & 0xff,
        signal => 128 + signal,
    }
}

impl Job {
    pub fn is_running(&self) -> bool {
        self.processes
            .iter()
            .any(|process| process.state == State::Running)
    }

    pub fn is_ended(&self) -> bool {
        self.processes
            .iter()
            .all(|process| matches!(process.state, State::Ended(_)))
    }

    pub fn stopped_by(&self) -> Option<i32> {
        self.processes
            .iter()
            .find_map(|process| match process.state {
                State::Stopped(signal) if !self.is_running() => Some(signal),
                _ => None,
            })
    }

    pub fn codes(&self) -> Vec<i32> {
        let code = |process: &Process| match process.state {
            State::Running => 0,
            State::Stopped(signal) => 128 + signal,
            State::Ended(status) => exit_code(status),
        };
        self.processes.iter().map(code).collect()
    }

    fn last_status(&self) -> i32 {
        match self.processes.last().map(|process| process.state) {
            Some(State::Ended(status)) => status,
            _ => 0,
        }
    }

    /// How `jobs` describes the state.
    /// Says how the last process ended, with its number and the command.
    pub fn end_line(&self) -> String {
        let id = self.processes.last().map_or(0, |process| process.id);
        format!("{id:5} {:<23} {}", self.state_text(), self.text)
    }

    /// The signal that ended the last process, if one did.
    pub fn killed_by(&self) -> Option<i32> {
        Some(self.last_status() & 0x7f).filter(|signal| self.is_ended() && *signal != 0)
    }

    fn state_text(&self) -> String {
        if let Some(signal) = self.stopped_by() {
            return match signal {
                libc::SIGSTOP => String::from("Stopped(SIGSTOP)"),
                _ => String::from("Stopped"),
            };
        }
        if !self.is_ended() {
            return String::from("Running");
        }
        let status = self.last_status();
        match (status & 0x7f, exit_code(status)) {
            (0, 0) => String::from("Done"),
            (0, code) => format!("Exit {code}"),
            (signal, _) => {
                let text = SIGNALS.iter().find(|entry| entry.0 == signal);
                let text =
                    text.map_or_else(|| format!("Signal {signal}"), |entry| entry.2.to_owned());
                let dumped = if status & 0x80 != 0 {
                    " (core dumped)"
                } else {
                    ""
                };
                format!("{text}{dumped}")
            }
        }
    }
}

impl Jobs {
    pub fn has_control(&self) -> bool {
        self.terminal.is_some()
    }

    /// Notes a change of a process.
    fn note(&mut self, id: i32, status: i32) {
        let state = match status {
            _ if status & 0xff == 0x7f => State::Stopped(status >> 8 & 0xff),
            0xffff => State::Running,
            _ => State::Ended(status),
        };
        for job in &mut self.all {
            if let Some(process) = job.processes.iter_mut().find(|process| process.id == id) {
                process.state = state;
                job.is_reported = false;
                return;
            }
        }
        if let State::Ended(status) = state {
            if self.ended.len() > 4096 {
                self.ended.clear();
            }
            self.ended.insert(id, status);
        }
    }

    /// Notes the next change of a process. Without one, waits for it if the flag is set.
    /// Gives whether there was one.
    pub fn collect(&mut self, waits: bool) -> io::Result<bool> {
        let mut status = 0;
        let flags = libc::WUNTRACED | libc::WCONTINUED | if waits { 0 } else { libc::WNOHANG };
        // SAFETY: The address is valid for the result.
        let id = unsafe { libc::waitpid(-1, &mut status, flags) };
        if id < 0 {
            return Err(io::Error::last_os_error());
        }
        if id > 0 {
            self.note(id, status);
        }
        Ok(id > 0)
    }

    pub fn collect_all(&mut self) {
        while let Ok(true) = self.collect(false) {}
    }

    /// Adds a job, and gives its place.
    pub fn add(
        &mut self,
        group: i32,
        processes: Vec<i32>,
        text: Rc<str>,
        in_background: bool,
    ) -> usize {
        self.uses += 1;
        let processes = processes.into_iter().map(|id| Process {
            id,
            state: match self.ended.remove(&id) {
                Some(status) => State::Ended(status),
                None => State::Running,
            },
        });
        let mut job = Job {
            number: 0,
            group,
            processes: processes.collect(),
            text,
            in_background,
            is_reported: true,
            used: self.uses,
        };
        if in_background {
            job.number = self.next_number();
        }
        self.all.push(job);
        self.all.len() - 1
    }

    fn next_number(&self) -> usize {
        self.all.iter().map(|job| job.number).max().unwrap_or(0) + 1
    }

    /// Those that `jobs` shows.
    pub fn numbered(&self) -> impl Iterator<Item = &Job> {
        self.all.iter().filter(|job| job.number > 0)
    }

    /// The place of the job that was used last, or the one before it.
    fn recent(&self, back: usize) -> Option<usize> {
        let mut places: Vec<usize> = (0..self.all.len())
            .filter(|place| self.all[*place].number > 0)
            .collect();
        // Stopped ones come first.
        places.sort_by_key(|place| {
            let job = &self.all[*place];
            std::cmp::Reverse((job.stopped_by().is_some(), job.used))
        });
        places.get(back).copied()
    }

    pub fn mark(&self, job: &Job) -> char {
        let is = |back| {
            self.recent(back)
                .is_some_and(|place| ptr::eq(&raw const self.all[place], job))
        };
        match () {
            () if is(0) => '+',
            () if is(1) => '-',
            () => ' ',
        }
    }

    /// Finds a job from text such as `%1` or `%name`, or a process number.
    pub fn find(&self, text: &str) -> Option<usize> {
        let Some(name) = text.strip_prefix('%') else {
            let id: i32 = text.parse().ok()?;
            let has_process = |job: &Job| job.processes.iter().any(|process| process.id == id);
            return self.all.iter().position(has_process);
        };
        match name {
            "" | "%" | "+" => return self.recent(0),
            "-" => return self.recent(1).or_else(|| self.recent(0)),
            _ => {}
        }
        if let Ok(number) = name.parse::<usize>() {
            return self
                .all
                .iter()
                .position(|job| job.number == number && number > 0);
        }
        self.all.iter().position(|job| {
            job.number > 0
                && match name.strip_prefix('?') {
                    Some(part) => job.text.contains(part),
                    None => job.text.starts_with(name),
                }
        })
    }

    /// One line about a job, in the form of `jobs`.
    pub fn describe(&self, job: &Job, with_processes: bool) -> String {
        let state = job.state_text();
        let sign = if job.in_background && job.is_running() {
            " &"
        } else {
            ""
        };
        let process = match with_processes {
            true => format!("{} ", job.processes.first().map_or(0, |process| process.id)),
            false => String::new(),
        };
        format!(
            "[{}]{}  {process}{state:<24}{}{sign}\n",
            job.number,
            self.mark(job),
            job.text
        )
    }

    /// The status of a process that ended and was forgotten.
    pub fn take_ended(&mut self, id: i32) -> Option<i32> {
        self.ended.get(&id).copied().map(exit_code)
    }

    /// Lets a group of processes use the terminal.
    pub fn give_terminal(&self, group: i32) {
        if let Some(terminal) = self.terminal {
            // SAFETY: This call has no conditions.
            unsafe { libc::tcsetpgrp(terminal, group) };
        }
    }
}

impl Shell {
    /// Prepares the signals of a new shell.
    pub fn start_signals(&mut self) {
        for (signal, ..) in SIGNALS {
            if is_ignored(*signal)
                && !matches!(*signal, libc::SIGPIPE | libc::SIGKILL | libc::SIGSTOP)
            {
                self.traps.ignored.push(*signal);
            }
        }
        // The standard library handles these to notice when the stack is full.
        for signal in [libc::SIGSEGV, libc::SIGBUS] {
            if !is_ignored(signal) {
                set_action(signal, libc::SIG_DFL, false);
            }
        }
        // `wait` needs one, to be able to wait for a signal or a process.
        set_action(
            libc::SIGCHLD,
            ignore_child as *const () as libc::sighandler_t,
            false,
        );
        if self.is_interactive {
            set_action(
                libc::SIGINT,
                arrive as *const () as libc::sighandler_t,
                true,
            );
            for signal in [libc::SIGQUIT, libc::SIGTERM] {
                set_action(signal, libc::SIG_IGN, false);
            }
        }
    }

    /// Takes the terminal for a shell that somebody types to.
    pub fn start_job_control(&mut self) {
        // One that was started in the background stops here until it may use the terminal.
        for _ in 0..10 {
            // SAFETY: These calls have no conditions.
            unsafe {
                let foreground = libc::tcgetpgrp(0);
                if foreground < 0 {
                    return;
                }
                if foreground == libc::getpgrp() {
                    break;
                }
                libc::kill(0, libc::SIGTTIN);
            }
        }
        for signal in [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU] {
            set_action(signal, libc::SIG_IGN, false);
        }
        // SAFETY: These calls have no conditions. The copy stays when `exec` changes files.
        unsafe {
            libc::setpgid(0, 0);
            self.jobs.own_group = libc::getpgrp();
            let terminal = libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 200);
            self.jobs.terminal = Some(if terminal < 0 { 0 } else { terminal });
        }
        self.set(Setting::Monitor, true);
        self.jobs.give_terminal(self.jobs.own_group);
        self.keep_terminal(false);
    }

    /// Whether each job becomes a group of its own.
    fn makes_groups(&self) -> bool {
        self.is(Setting::Monitor)
    }

    /// Starts a process that runs `body`. It joins the group, or makes a new one for 0.
    pub fn start(
        &mut self,
        group: Option<i32>,
        in_background: bool,
        body: impl FnOnce(&mut Self) -> Run,
    ) -> Run<i32> {
        let mut attempts = 0;
        let id = loop {
            // SAFETY: The shell has only one thread.
            let id = unsafe { libc::fork() };
            if id >= 0 || attempts == 5 {
                break id;
            }
            attempts += 1;
            std::thread::sleep(std::time::Duration::from_millis(50 << attempts));
        };
        if id < 0 {
            let message = format!("fork: {}", crate::state::last_error());
            self.complain(&message);
            return Err(Flow::Discard(254));
        }
        let group = group.filter(|_| self.makes_groups());
        if id == 0 {
            if let Some(group) = group {
                // SAFETY: These calls have no conditions.
                unsafe {
                    libc::setpgid(0, group);
                    if !in_background {
                        self.jobs.give_terminal(libc::getpgrp());
                    }
                }
            }
            self.become_child(group.is_none() && in_background);
            let result = body(self);
            self.end(result);
        }
        if let Some(group) = group {
            // Both processes do it, because nobody knows which one is first.
            // SAFETY: This call has no conditions.
            unsafe { libc::setpgid(id, group) };
        }
        Ok(id)
    }

    /// Sets the signals back for a program that takes the place of this shell.
    pub fn prepare_replacement(&mut self) {
        if !self.is_interactive {
            return;
        }
        for signal in TERMINAL_SIGNALS.into_iter().chain([libc::SIGTERM]) {
            let is_ignored = self
                .traps
                .commands
                .get(&signal)
                .is_some_and(|command| command.is_empty());
            if !is_ignored && !self.traps.ignored.contains(&signal) {
                set_action(signal, libc::SIG_DFL, false);
            }
        }
    }

    /// Makes this process one that a shell has started.
    fn become_child(&mut self, in_background: bool) {
        for signal in TERMINAL_SIGNALS.into_iter().chain([libc::SIGTERM]) {
            let is_own = self.is_interactive || self.jobs.has_control();
            if is_own
                && !self.traps.commands.contains_key(&signal)
                && !self.traps.ignored.contains(&signal)
            {
                set_action(signal, libc::SIG_DFL, false);
            }
        }
        if in_background {
            for signal in [libc::SIGINT, libc::SIGQUIT] {
                set_action(signal, libc::SIG_IGN, false);
            }
        }
        self.watch_ending_signals(false);
        let commands = std::mem::take(&mut self.traps.commands);
        for (signal, command) in &commands {
            if *signal > 0 && *signal < SIGNAL_COUNT as i32 && !command.is_empty() {
                set_action(*signal, libc::SIG_DFL, false);
            }
        }
        let keeps = |event: i32, shell: &Self| match event {
            ERR => shell.is(Setting::ErrTrace),
            DEBUG | RETURN => shell.is(Setting::FuncTrace),
            _ => false,
        };
        for (event, command) in &commands {
            if command.is_empty() || keeps(*event, self) {
                self.traps.commands.insert(*event, Rc::clone(command));
            }
        }
        self.traps.inherited = commands;
        // What runs for an event does not cause it, also not in here.
        self.traps.running.retain(|event| *event >= DEBUG);
        for arrived in &ARRIVED {
            arrived.store(false, Ordering::Relaxed);
        }
        self.jobs.terminal = None;
        self.jobs.inherited = std::mem::take(&mut self.jobs.all);
        self.set(Setting::Monitor, false);
        self.is_interactive = false;
        self.loops = 0;
        self.subshells += 1;
        self.substitutions.clear();
    }

    /// Ends the process, after what `trap` wants.
    pub fn end(&mut self, result: Run) -> ! {
        let mut status = match result {
            Ok(status) | Err(Flow::Exit(status) | Flow::Return(status) | Flow::Discard(status)) => {
                status
            }
            Err(Flow::Break(_) | Flow::Continue(_)) => 0,
        };
        if let Err(Flow::Exit(changed)) = self.run_pending() {
            status = changed;
        }
        self.status = status;
        if let Some(command) = self.traps.commands.remove(&EXIT)
            && !command.is_empty()
        {
            self.traps.running.push(EXIT);
            match self.run_text(&command, "exit trap") {
                Err(Flow::Exit(changed)) => status = changed,
                _ => self.status = status,
            }
        }
        // SAFETY: The shell keeps nothing in memory that has to be written.
        unsafe { libc::_exit(status & 0xff) }
    }

    /// Lets signals that end the shell wait for the command of `EXIT`, or not.
    fn watch_ending_signals(&mut self, are_watched: bool) {
        for signal in ENDING_SIGNALS {
            if self.is_interactive
                || self.traps.commands.contains_key(&signal)
                || self.traps.ignored.contains(&signal)
                || is_ignored(signal)
            {
                continue;
            }
            match are_watched {
                true => set_action(signal, arrive as *const () as libc::sighandler_t, true),
                false => set_action(signal, libc::SIG_DFL, false),
            }
        }
    }

    /// Ends the shell if a signal arrived that does so, after the command for `EXIT`.
    fn end_if_killed(&mut self) {
        if self.is_interactive || !self.traps.commands.contains_key(&EXIT) {
            return;
        }
        for signal in ENDING_SIGNALS {
            if self.traps.commands.contains_key(&signal)
                || !ARRIVED[signal as usize].load(Ordering::Relaxed)
            {
                continue;
            }
            if let Some(command) = self.traps.commands.remove(&EXIT) {
                self.status = 128 + signal;
                ARRIVED[signal as usize].store(false, Ordering::Relaxed);
                self.traps.running.push(EXIT);
                let _ = self.run_text(&command, "exit trap");
            }
            set_action(signal, libc::SIG_DFL, false);
            // SAFETY: These calls have no conditions.
            unsafe {
                libc::raise(signal);
                libc::_exit(128 + signal);
            }
        }
    }

    /// Sets what happens at a signal or an event. Nothing means the usual.
    pub fn set_trap(&mut self, event: i32, command: Option<Rc<[u8]>>) {
        self.traps.inherited.clear();
        let is_signal = event > 0 && event < SIGNAL_COUNT as i32;
        if is_signal && self.traps.ignored.contains(&event) && !self.is_interactive {
            return;
        }
        if is_signal && !matches!(event, libc::SIGKILL | libc::SIGSTOP) {
            match command.as_deref() {
                Some([]) => set_action(event, libc::SIG_IGN, false),
                Some(_) => set_action(event, arrive as *const () as libc::sighandler_t, true),
                None if event == libc::SIGCHLD => {
                    set_action(
                        event,
                        ignore_child as *const () as libc::sighandler_t,
                        false,
                    );
                }
                None if event == libc::SIGINT && self.is_interactive => {
                    set_action(event, arrive as *const () as libc::sighandler_t, true);
                }
                None if self.is_interactive && matches!(event, libc::SIGQUIT | libc::SIGTERM) => {
                    set_action(event, libc::SIG_IGN, false);
                }
                None => set_action(event, libc::SIG_DFL, false),
            }
        }
        match command {
            Some(command) => self.traps.commands.insert(event, command),
            None => self.traps.commands.remove(&event),
        };
        if event == EXIT || is_signal {
            let command = self.traps.commands.get(&EXIT);
            let are_watched = command.is_some_and(|command| !command.is_empty());
            self.watch_ending_signals(are_watched);
        }
    }

    /// Runs the commands of `trap` for signals that arrived.
    pub fn run_pending(&mut self) -> Run<()> {
        if !ANY_ARRIVED.load(Ordering::Relaxed)
            || self.traps.running.iter().any(|event| *event != EXIT)
        {
            return Ok(());
        }
        self.end_if_killed();
        ANY_ARRIVED.store(false, Ordering::Relaxed);
        for (signal, arrived) in ARRIVED.iter().enumerate() {
            if !arrived.swap(false, Ordering::Relaxed) {
                continue;
            }
            match self.traps.commands.get(&(signal as i32)).cloned() {
                Some(command) => self.run_trap(signal as i32, &command)?,
                None if signal as i32 == libc::SIGINT && self.is_interactive => {
                    write_to(2, b"\n");
                    return Err(Flow::Discard(130));
                }
                None => {}
            }
        }
        Ok(())
    }

    fn run_trap(&mut self, event: i32, command: &[u8]) -> Run<()> {
        let status = self.status;
        let pipe_status = self.pipe_status.clone();
        self.traps.running.push(event);
        let result = self.run_text(command, "trap");
        self.traps.running.pop();
        // The signal could have come while another one was handled.
        ANY_ARRIVED.store(true, Ordering::Relaxed);
        self.status = status;
        self.pipe_status = pipe_status;
        match result {
            Err(flow @ (Flow::Exit(_) | Flow::Return(_))) => Err(flow),
            _ => Ok(()),
        }
    }

    /// Runs what `trap` says about an event such as `ERR`.
    pub fn run_event(&mut self, event: i32) -> Run<()> {
        // `DEBUG` also shows the commands of others, but not its own.
        if self.traps.running.contains(&event) || self.traps.running.contains(&DEBUG) {
            return Ok(());
        }
        match self.traps.commands.get(&event).cloned() {
            Some(command) if !command.is_empty() => self.run_trap(event, &command),
            _ => Ok(()),
        }
    }

    /// Waits until a job that has the terminal ends or stops, and gives its status.
    pub fn wait_for_job(&mut self, place: usize) -> Run {
        while self.jobs.all[place].is_running() {
            match self.jobs.collect(true) {
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::Interrupted => self.end_if_killed(),
                Err(_) => {
                    // Somebody else has collected them.
                    for process in &mut self.jobs.all[place].processes {
                        if process.state == State::Running {
                            process.state = State::Ended(127 << 8);
                        }
                    }
                }
            }
        }
        self.jobs.give_terminal(self.jobs.own_group);
        let job = &self.jobs.all[place];
        let codes = job.codes();
        let status = match self.is(Setting::PipeFail) {
            true => codes
                .iter()
                .rev()
                .find(|code| **code != 0)
                .copied()
                .unwrap_or(0),
            false => codes.last().copied().unwrap_or(0),
        };
        self.pipe_status = codes;
        if job.stopped_by().is_some() {
            self.keep_terminal(true);
            let number = self.jobs.next_number();
            self.jobs.uses += 1;
            let uses = self.jobs.uses;
            let job = &mut self.jobs.all[place];
            job.used = uses;
            job.in_background = true;
            job.is_reported = true;
            if job.number == 0 {
                job.number = number;
            }
            let line = self.jobs.describe(&self.jobs.all[place], false);
            write_to(2, format!("\n{line}").as_bytes());
            return Ok(status);
        }
        let signal = job.last_status() & 0x7f;
        let state = job.state_text();
        let line = job.end_line();
        self.jobs.all.remove(place);
        self.keep_terminal(signal != 0);
        match signal {
            0 | libc::SIGPIPE => {}
            libc::SIGINT if self.is_interactive => {
                write_to(2, b"\n");
                self.status = status;
                // Whatever comes behind it on the line was meant to end, too.
                return Err(Flow::Discard(status));
            }
            libc::SIGINT => {}
            _ if self.is_interactive => {
                write_to(2, format!("{state}\n").as_bytes());
            }
            // As short as this in every shell.
            libc::SIGTERM => {
                write_to(2, b"Terminated\n");
            }
            _ => self.complain(&line),
        }
        Ok(status)
    }

    /// Notes how the terminal is set, or sets it so again when a job left it differently.
    fn keep_terminal(&mut self, is_changed: bool) {
        let Some(terminal) = self.jobs.terminal else {
            return;
        };
        // SAFETY: The structure is valid for the calls.
        unsafe {
            match self.jobs.modes {
                Some(modes) if is_changed => {
                    libc::tcsetattr(terminal, libc::TCSADRAIN, &modes);
                }
                _ => {
                    let mut modes: libc::termios = std::mem::zeroed();
                    let is_known = libc::tcgetattr(terminal, &mut modes) == 0;
                    self.jobs.modes = is_known.then_some(modes);
                }
            }
        }
    }

    /// Tells the user about jobs that ended or stopped, and forgets those that ended.
    pub fn report_jobs(&mut self) {
        self.jobs.collect_all();
        let mut text = String::new();
        for job in self
            .jobs
            .numbered()
            .filter(|job| !job.is_reported && !job.is_running())
        {
            text += &self.jobs.describe(job, false);
        }
        if self.is_interactive {
            write_to(2, text.as_bytes());
        }
        self.forget_ended();
    }

    /// Forgets jobs that ended. Their status stays for `wait`.
    /// Forgets one that ended, except for its status, which can be asked for again.
    pub fn forget_job(&mut self, place: usize) {
        for process in self.jobs.all.remove(place).processes {
            if let State::Ended(status) = process.state {
                self.jobs.ended.insert(process.id, status);
            }
        }
    }

    pub fn forget_ended(&mut self) {
        for job in self.jobs.all.extract_if(.., |job| job.is_ended()) {
            for process in job.processes {
                if let State::Ended(status) = process.state {
                    self.jobs.ended.insert(process.id, status);
                }
            }
        }
        for job in &mut self.jobs.all {
            job.is_reported = true;
        }
    }

    /// Waits for a change of any process, or a signal that `trap` handles, which gives its
    /// number.
    pub fn wait_for_change(&mut self) -> Result<(), Option<i32>> {
        // SAFETY: All structures are valid for the calls. The old mask is set again.
        unsafe {
            let mut all: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigfillset(&mut all);
            // Until `sigsuspend`, signals have to wait, so that none is missed.
            libc::sigprocmask(libc::SIG_SETMASK, &all, &mut old);
            let result = loop {
                let arrived = ARRIVED
                    .iter()
                    .position(|arrived| arrived.load(Ordering::Relaxed));
                if let Some(signal) = arrived {
                    break Err(Some(signal as i32));
                }
                match self.jobs.collect(false) {
                    Ok(true) => break Ok(()),
                    Ok(false) => libc::sigsuspend(&old),
                    Err(_) => break Err(None),
                };
            };
            libc::sigprocmask(libc::SIG_SETMASK, &old, ptr::null_mut());
            result
        }
    }

    /// Lets a stopped job go on.
    pub fn continue_job(&mut self, place: usize, in_background: bool) -> Run {
        self.jobs.uses += 1;
        let uses = self.jobs.uses;
        let job = &mut self.jobs.all[place];
        job.used = uses;
        job.in_background = in_background;
        for process in &mut job.processes {
            if matches!(process.state, State::Stopped(_)) {
                process.state = State::Running;
            }
        }
        let (group, number) = (job.group, job.number);
        let text = Rc::clone(&job.text);
        if in_background {
            let mark = self.jobs.mark(&self.jobs.all[place]);
            let line = format!("[{number}]{mark} {text} &\n");
            // SAFETY: This call has no conditions.
            unsafe { libc::killpg(group, libc::SIGCONT) };
            return Ok(self.print(line.as_bytes()));
        }
        self.print(format!("{text}\n").as_bytes());
        self.jobs.give_terminal(group);
        // SAFETY: This call has no conditions.
        unsafe { libc::killpg(group, libc::SIGCONT) };
        self.wait_for_job(place)
    }
}
