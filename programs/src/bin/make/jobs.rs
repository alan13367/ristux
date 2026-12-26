//! Runs the commands of recipes, several at the same time if that is wanted.

use std::{
    collections::HashSet,
    io,
    os::{
        fd::{IntoRawFd, OwnedFd},
        unix::process::{CommandExt, ExitStatusExt},
    },
    process::{Child, Command, ExitStatus, Stdio},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::JoinHandle,
};

use crate::{
    Error, Make, Origin,
    build::{Node, State, Work, real_name},
    fail, files, name as own_name,
    options::Options,
    read::Recipe,
    reason, say,
};

/// The signal that has ended this program, or 0.
static SIGNAL: AtomicI32 = AtomicI32::new(0);
/// The commands that run, for passing signals on.
static CHILDREN: [AtomicI32; 256] = [const { AtomicI32::new(0) }; 256];

extern "C" fn on_signal(number: libc::c_int) {
    SIGNAL.store(number, Ordering::Relaxed);
    // A Ctrl+C reaches all of them by itself.
    if number == libc::SIGINT {
        return;
    }
    for child in &CHILDREN {
        let child = child.load(Ordering::Relaxed);
        if child > 0 {
            // SAFETY: Allowed in a handler, and the child was not waited for yet.
            unsafe { libc::kill(child, number) };
        }
    }
}

extern "C" fn on_wake(_: libc::c_int) {}

fn handle(number: libc::c_int, handler: extern "C" fn(libc::c_int)) {
    // SAFETY: The handler only uses atomics and `kill`. Without `SA_RESTART`, calls end.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as *const () as usize;
        libc::sigemptyset(&raw mut action.sa_mask);
        libc::sigaction(number, &raw const action, std::ptr::null_mut());
    }
}

/// Handles signals that end programs, unless they were ignored from the start, as with `nohup`.
fn handle_ends() {
    for number in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: Only asks what is set.
        let is_ignored = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            libc::sigaction(number, std::ptr::null(), &raw mut action);
            action.sa_sigaction == libc::SIG_IGN
        };
        if !is_ignored {
            handle(number, on_signal);
        }
    }
}

/// One command of a recipe, ready for the shell.
#[derive(Clone, Debug)]
struct Line {
    text: String,
    number: usize,
    is_quiet: bool,
    ignores_errors: bool,
    /// It starts `make` again, so it also runs with `-n`.
    is_recursive: bool,
}

/// A recipe that runs.
struct Job {
    name: String,
    lines: std::vec::IntoIter<Line>,
    now: Option<Line>,
    recipe: Rc<Recipe>,
    environment: Rc<Vec<(String, String)>>,
    shell: String,
    shell_flags: Vec<String>,
    /// When the target was changed before.
    before: Option<u128>,
    has_token: bool,
    has_input: bool,
}

enum Event {
    Ended(usize, io::Result<ExitStatus>),
    Token,
}

/// Fetches tokens from the pipe that all `make`s share.
struct Fetcher {
    thread: JoinHandle<()>,
    is_over: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct Jobs {
    pub is_quiet: bool,
    running: Vec<Option<Job>>,
    count: usize,
    most: usize,
    pipe: Option<(i32, i32)>,
    channel: Option<(Sender<Event>, Receiver<Event>)>,
    fetcher: Option<Fetcher>,
    /// Tokens that were fetched and are not used.
    tokens: usize,
}

impl Jobs {
    pub fn new(options: &mut Options) -> Result<Self, Error> {
        handle_ends();
        let mut jobs = Self {
            most: options.jobs.max(1),
            ..Self::default()
        };
        if jobs.most == 1 && options.job_pipe.is_none() {
            return Ok(jobs);
        }
        jobs.channel = Some(mpsc::channel());
        if let Some((read, write)) = options.job_pipe {
            // SAFETY: Only asks about the descriptors.
            let is_open = |fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0;
            if is_open(read) && is_open(write) {
                keep_from_programs(read);
                keep_from_programs(write);
            } else {
                let level = own_name(options.level);
                eprintln!(
                    "{level}: warning: jobserver unavailable: using -j1.  Add '+' to parent make rule."
                );
                (options.job_pipe, options.jobs, jobs.most) = (None, 1, 1);
                jobs.channel = None;
                return Ok(jobs);
            }
        } else if jobs.most != usize::MAX {
            let problem = |error: io::Error| fail(format!("make: *** creating jobs pipe: {error}"));
            let (read, mut write) = io::pipe().map_err(problem)?;
            // More would not fit into the pipe.
            let count = (jobs.most - 1).min(4096);
            io::Write::write_all(&mut write, &vec![b'+'; count]).map_err(problem)?;
            let pair = (
                OwnedFd::from(read).into_raw_fd(),
                OwnedFd::from(write).into_raw_fd(),
            );
            options.job_pipe = Some(pair);
        }
        jobs.pipe = options.job_pipe;
        handle(libc::SIGUSR2, on_wake);
        Ok(jobs)
    }

    fn is_parallel(&self) -> bool {
        self.channel.is_some()
    }

    fn give_token(&self) {
        if let Some((_, write)) = self.pipe {
            // SAFETY: The buffer is one byte.
            unsafe { libc::write(write, b"+".as_ptr().cast(), 1) };
        }
    }

    /// Asks for a token without waiting for it.
    fn fetch_token(&mut self) {
        let (Some((read, _)), Some((sender, _))) = (self.pipe, &self.channel) else {
            return;
        };
        if self.fetcher.is_some() {
            return;
        }
        let is_over = Arc::new(AtomicBool::new(false));
        let (flag, sender) = (Arc::clone(&is_over), sender.clone());
        let thread = std::thread::spawn(move || {
            let mut byte = 0_u8;
            while !flag.load(Ordering::Acquire) {
                // SAFETY: The buffer is one byte. A signal ends the call.
                let count = unsafe { libc::read(read, (&raw mut byte).cast(), 1) };
                if count == 1 {
                    let _ = sender.send(Event::Token);
                    return;
                }
                if count == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    return;
                }
            }
        });
        self.fetcher = Some(Fetcher { thread, is_over });
    }

    /// Gives everything back that belongs to all.
    pub fn finish(&mut self) {
        if let Some(fetcher) = self.fetcher.take() {
            use std::os::unix::thread::JoinHandleExt;
            fetcher.is_over.store(true, Ordering::Release);
            while !fetcher.thread.is_finished() {
                // SAFETY: The thread was not joined yet. The signal only ends its call.
                unsafe { libc::pthread_kill(fetcher.thread.as_pthread_t() as _, libc::SIGUSR2) };
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let _ = fetcher.thread.join();
        }
        let events = self
            .channel
            .iter()
            .flat_map(|(_, events)| events.try_iter());
        self.tokens += events.filter(|it| matches!(it, Event::Token)).count();
        for _ in 0..std::mem::take(&mut self.tokens) {
            self.give_token();
        }
    }
}

fn keep_from_programs(fd: i32) {
    // SAFETY: Changes a flag of a descriptor that is only used here.
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
}

/// Words that only a shell knows.
const SHELL_WORDS: &str = ". : alias bg break case cd command continue eval exec exit export fc fg \
for getopts hash if jobs login logout read readonly return set shift test times trap type ulimit \
umask unalias unset wait while";

/// The words of a command that needs no shell.
fn plain_words(text: &str) -> Option<Vec<&str>> {
    if text.contains(|it| "#;\"'\\*?[]&|<>(){}$`^~!\n%".contains(it)) {
        return None;
    }
    let words: Vec<&str> = text.split_ascii_whitespace().collect();
    let first = *words.first()?;
    let is_plain =
        !first.contains('=') && !SHELL_WORDS.split_ascii_whitespace().any(|it| it == first);
    is_plain.then_some(words)
}

impl Make {
    /// Works out the commands of a recipe.
    fn lines(&mut self, name: &str, recipe: &Recipe) -> Result<Vec<Line>, Error> {
        let is_quiet = self.is_listed(".SILENT", name)
            || (self.targets.contains_key(".SILENT") && self.is_for_all(".SILENT"));
        let ignores = self.options.ignores_errors
            || self.is_listed(".IGNORE", name)
            || (self.targets.contains_key(".IGNORE") && self.is_for_all(".IGNORE"));
        let old = self.place.clone();
        let mut lines = Vec::new();
        for (number, text) in &recipe.lines {
            self.place.file.clone_from(&recipe.file);
            self.place.line = *number;
            // What is before a variable counts for all of its lines.
            let signs = |text: &str| {
                let end = text.find(|it| !"@-+ \t".contains(it));
                text[..end.unwrap_or(text.len())].to_string()
            };
            let outer = signs(text);
            let is_make = text.contains("$(MAKE)") || text.contains("${MAKE}");
            let expanded = self.expand(text)?;
            let mut parts: Vec<String> = Vec::new();
            for part in expanded.split('\n') {
                match parts.last_mut() {
                    Some(last)
                        if last.bytes().rev().take_while(|it| *it == b'\\').count() % 2 == 1 =>
                    {
                        last.push('\n');
                        last.push_str(part);
                    }
                    _ => parts.push(part.into()),
                }
            }
            for part in parts {
                let own = signs(&part);
                let has = |sign| own.contains(sign) || outer.contains(sign);
                let text = part[own.len()..].to_string();
                if text.trim().is_empty() {
                    continue;
                }
                lines.push(Line {
                    text,
                    number: *number,
                    is_quiet: is_quiet || has('@'),
                    ignores_errors: ignores || has('-'),
                    is_recursive: is_make || has('+'),
                });
            }
        }
        self.place = old;
        if self.targets.contains_key(".ONESHELL") && lines.len() > 1 {
            let texts: Vec<&str> = lines.iter().map(|it| &*it.text).collect();
            let whole = Line {
                text: texts.join("\n"),
                is_recursive: lines.iter().any(|it| it.is_recursive),
                ..lines[0].clone()
            };
            lines = vec![whole];
        }
        Ok(lines)
    }

    /// The variables that commands get.
    fn environment(&mut self) -> Result<Vec<(String, String)>, Error> {
        let mut names: HashSet<String> = HashSet::new();
        let is_name = |name: &str| {
            name.bytes()
                .all(|it| it.is_ascii_alphanumeric() || it == b'_')
                && !name.starts_with(|it: char| it.is_ascii_digit())
        };
        let all = (self.scopes.iter().map(|it| &it.variables)).chain([&self.variables]);
        for (name, variable) in all.flatten() {
            let is_usual = self.exports_all
                && !matches!(variable.origin, Origin::Default | Origin::Automatic)
                && is_name(name);
            let has_global = || self.variables.get(name).and_then(|it| it.is_exported);
            if variable.is_exported.or_else(has_global).unwrap_or(is_usual) {
                names.insert(name.clone());
            }
        }
        let mut all = Vec::with_capacity(names.len() + 2);
        for name in names {
            let Some(variable) = self.find(&name) else {
                continue;
            };
            let is_outer = matches!(
                variable.origin,
                Origin::Environment | Origin::StrongEnvironment
            );
            let value = if is_outer {
                variable.value.clone()
            } else {
                self.value(&name)?
            };
            all.push((name, value));
        }
        all.push(("MAKELEVEL".into(), (self.options.level + 1).to_string()));
        Ok(all)
    }

    /// Starts the recipe of a target.
    pub fn start(
        &mut self,
        name: &str,
        node: &Node,
        needs: &[String],
        newer: &[String],
        recipe: &Rc<Recipe>,
        work: &mut Work,
    ) -> Result<State, Error> {
        let depth = self.scopes.len();
        let scope = self.automatic(name, node, needs, newer, work);
        self.scopes.push(scope);
        let prepared = self.prepare(name, recipe, work, newer);
        self.scopes.truncate(depth);
        let Some(mut job) = prepared? else {
            self.finished(name, true, work);
            return Ok(State::Done);
        };
        if let Some(node) = work.nodes.get_mut(name) {
            node.state = State::Running;
            for other in node.others.clone() {
                let other = work.nodes.entry(other.clone()).or_insert_with(|| Node {
                    path: other,
                    ..Node::default()
                });
                other.state = State::Running;
            }
        }
        if !work.jobs.is_parallel() {
            let is_good = self.run_alone(&mut job, work);
            self.finished(name, is_good, work);
            return Ok(if is_good { State::Done } else { State::Failed });
        }
        // The first one is free, and the others need a token.
        while work.jobs.count >= work.jobs.most
            || (work.jobs.count > 0 && work.jobs.pipe.is_some() && work.jobs.tokens == 0)
        {
            if work.jobs.count < work.jobs.most {
                work.jobs.fetch_token();
            }
            self.wait_for_one(work);
            if work.is_stopping {
                if let Some(node) = work.nodes.get_mut(name) {
                    node.state = State::Waiting;
                }
                return Ok(State::Waiting);
            }
        }
        if work.jobs.count > 0 && work.jobs.pipe.is_some() {
            work.jobs.tokens -= 1;
            job.has_token = true;
        }
        job.has_input = !work.jobs.running.iter().flatten().any(|it| it.has_input);
        work.jobs.count += 1;
        let free = work.jobs.running.iter().position(Option::is_none);
        let slot = free.unwrap_or_else(|| {
            work.jobs.running.push(None);
            work.jobs.running.len() - 1
        });
        work.jobs.running[slot] = Some(job);
        self.go_on(slot, work);
        Ok(work.nodes.get(name).map_or(State::Failed, |it| it.state))
    }

    fn prepare(
        &mut self,
        name: &str,
        recipe: &Rc<Recipe>,
        work: &mut Work,
        newer: &[String],
    ) -> Result<Option<Job>, Error> {
        let real = real_name(name);
        let lines = self.lines(real, recipe)?;
        if lines.is_empty() {
            return Ok(None);
        }
        if self.options.only_asks && !lines.iter().any(|it| it.is_recursive) {
            work.needs_work = true;
            return Ok(None);
        }
        if self.options.only_touches && !lines.iter().any(|it| it.is_recursive) {
            work.started += 1;
            if !self.is_listed(".PHONY", real) {
                self.touch(real);
            }
            return Ok(None);
        }
        if self.options.is_tracing {
            let line = recipe.lines.first().map_or(0, |(line, _)| *line);
            let why = match newer {
                _ if files::time_of(real).is_none() => "target does not exist".into(),
                newer => newer.join(" "),
            };
            say(&format!(
                "{}:{line}: update target '{real}' due to: {why}",
                recipe.file
            ));
        }
        let shell = self.value("SHELL")?;
        let flags = self.value(".SHELLFLAGS")?;
        Ok(Some(Job {
            name: name.into(),
            lines: lines.into_iter(),
            now: None,
            recipe: Rc::clone(recipe),
            environment: Rc::new(self.environment()?),
            shell: shell.trim().into(),
            shell_flags: crate::words(&flags).map(String::from).collect(),
            before: files::time_of(real),
            has_token: false,
            has_input: true,
        }))
    }

    fn touch(&self, name: &str) {
        if !self.options.is_silent {
            say(&format!("touch {name}"));
        }
        let file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(name);
        let result = file.and_then(|it| it.set_modified(std::time::SystemTime::now()));
        if let Err(error) = result {
            eprintln!("make: touch: {name}: {}", reason(&error));
        }
    }

    /// Shows the next command, and starts it unless it is only shown. `None` stands for the end.
    fn next_command(&self, job: &mut Job, work: &mut Work) -> Option<io::Result<Child>> {
        for line in job.lines.by_ref() {
            work.started += 1;
            let only_shows = self.options.is_dry && !line.is_recursive;
            if self.options.is_dry
                || self.options.is_tracing
                || !(line.is_quiet || self.options.is_silent)
            {
                say(&line.text);
            }
            if only_shows {
                continue;
            }
            let child = self.command(job, &line, work).spawn();
            job.now = Some(line);
            return Some(child);
        }
        None
    }

    fn command(&self, job: &Job, line: &Line, work: &Work) -> Command {
        let is_usual = job.shell == "/bin/sh" && job.shell_flags == ["-c"];
        let words = plain_words(&line.text).filter(|_| is_usual);
        let mut command = match words {
            Some(words) => {
                let mut command = Command::new(words[0]);
                command.args(&words[1..]);
                command
            }
            None => {
                let mut command = Command::new(&job.shell);
                command.args(&job.shell_flags).arg(&line.text);
                command
            }
        };
        // What the makefile has not touched comes from our own environment.
        for (name, variable) in &self.variables {
            if variable.is_exported == Some(false) {
                command.env_remove(name);
            }
        }
        command.envs(job.environment.iter().map(|(name, value)| (name, value)));
        let mut flags = self.options.flags_for_children();
        let pipe = self.options.job_pipe;
        if let Some((read, write)) = pipe.filter(|_| line.is_recursive) {
            // SAFETY: Only one call that is allowed between `fork` and `exec`.
            unsafe {
                command.pre_exec(move || {
                    libc::fcntl(read, libc::F_SETFD, 0);
                    libc::fcntl(write, libc::F_SETFD, 0);
                    Ok(())
                });
            }
        } else if let Some((read, write)) = pipe {
            flags = flags.replace(&format!(" --jobserver-auth={read},{write}"), "");
        }
        command.env("MAKEFLAGS", flags);
        if work.jobs.is_parallel() && !job.has_input {
            command.stdin(Stdio::null());
        }
        command
    }

    /// Runs all of a recipe before anything else.
    fn run_alone(&mut self, job: &mut Job, work: &mut Work) -> bool {
        while let Some(child) = self.next_command(job, work) {
            let status = child.and_then(|mut child| {
                let pid = i32::try_from(child.id()).unwrap_or(0);
                CHILDREN[0].store(pid, Ordering::Relaxed);
                let status = child.wait();
                CHILDREN[0].store(0, Ordering::Relaxed);
                status
            });
            if !self.has_succeeded(job, status, work) {
                return false;
            }
        }
        true
    }

    /// Starts the next command of a job that runs beside others, or ends the job.
    fn go_on(&mut self, slot: usize, work: &mut Work) {
        let Some(mut job) = work.jobs.running[slot].take() else {
            return;
        };
        let is_good = loop {
            match self.next_command(&mut job, work) {
                None => break true,
                Some(Err(error)) => {
                    if !self.has_succeeded(&job, Err(error), work) {
                        break false;
                    }
                }
                Some(Ok(mut child)) => {
                    let pid = i32::try_from(child.id()).unwrap_or(0);
                    if let Some(place) = CHILDREN.get(slot) {
                        place.store(pid, Ordering::Relaxed);
                    }
                    if let Some((sender, _)) = &work.jobs.channel {
                        let sender = sender.clone();
                        std::thread::spawn(move || {
                            let _ = sender.send(Event::Ended(slot, child.wait()));
                        });
                    }
                    work.jobs.running[slot] = Some(job);
                    return;
                }
            }
        };
        self.end_job(&job, is_good, work);
    }

    fn end_job(&mut self, job: &Job, is_good: bool, work: &mut Work) {
        work.jobs.count -= 1;
        if job.has_token {
            work.jobs.give_token();
        }
        self.finished(&job.name, is_good, work);
        if !is_good && !self.options.keeps_going {
            work.is_stopping = true;
        }
    }

    /// Waits until something has changed.
    pub fn wait_for_one(&mut self, work: &mut Work) {
        let event = match &work.jobs.channel {
            Some((_, events)) => events.recv(),
            None => return,
        };
        match event {
            Ok(Event::Token) => {
                work.jobs.tokens += 1;
                if let Some(fetcher) = work.jobs.fetcher.take() {
                    let _ = fetcher.thread.join();
                }
            }
            Ok(Event::Ended(slot, status)) => {
                if let Some(place) = CHILDREN.get(slot) {
                    place.store(0, Ordering::Relaxed);
                }
                let Some(job) = work.jobs.running[slot].take() else {
                    return;
                };
                if self.has_succeeded(&job, status, work) {
                    work.jobs.running[slot] = Some(job);
                    self.go_on(slot, work);
                } else {
                    self.end_job(&job, false, work);
                }
            }
            Err(_) => {}
        }
    }

    /// Lets everything end that runs already.
    pub fn wait_for_all(&mut self, work: &mut Work) {
        if work.jobs.count > 0 {
            let level = own_name(self.options.level);
            eprintln!("{level}: *** Waiting for unfinished jobs....");
        }
        while work.jobs.count > 0 {
            self.wait_for_one(work);
        }
    }

    /// Looks at how a command has ended, and tells the user when that is an error.
    fn has_succeeded(&self, job: &Job, status: io::Result<ExitStatus>, work: &Work) -> bool {
        let level = own_name(self.options.level);
        let line = job.now.as_ref();
        let interrupted = SIGNAL.load(Ordering::Relaxed);
        let what = match &status {
            Ok(status) if status.success() && interrupted == 0 => return true,
            Ok(status) => match status.signal() {
                Some(signal) => {
                    let dumped = if status.core_dumped() {
                        " (core dumped)"
                    } else {
                        ""
                    };
                    format!("{}{dumped}", signal_name(signal))
                }
                None if interrupted != 0 => signal_name(interrupted),
                None => format!("Error {}", status.code().unwrap_or(1)),
            },
            Err(error) => {
                let program = line.map_or("", |it| {
                    plain_words(&it.text).map_or(&*job.shell, |words| words[0])
                });
                eprintln!("{level}: {program}: {}", reason(error));
                let is_missing = error.kind() == io::ErrorKind::NotFound;
                format!("Error {}", if is_missing { 127 } else { 126 })
            }
        };
        let number = line.map_or(0, |it| it.number);
        let name = real_name(&job.name);
        let place = match number {
            0 => format!("<builtin>: {name}"),
            number => format!("{}:{number}: {name}", job.recipe.file),
        };
        if line.is_some_and(|it| it.ignores_errors) && interrupted == 0 {
            eprintln!("{level}: [{place}] {what} (ignored)");
            return true;
        }
        if self.options.only_asks {
            return false;
        }
        eprintln!("{level}: *** [{place}] {what}");
        let is_dropped = interrupted != 0 || self.targets.contains_key(".DELETE_ON_ERROR");
        let is_changed = files::time_of(name).is_some_and(|it| Some(it) != job.before);
        let is_file = std::fs::metadata(name).is_ok_and(|it| it.is_file());
        if is_dropped
            && is_changed
            && is_file
            && !self.is_precious(name)
            && !self.is_listed(".PHONY", name)
        {
            eprintln!("{level}: *** Deleting file '{name}'");
            let _ = std::fs::remove_file(name);
        }
        if interrupted != 0 && work.jobs.count <= 1 {
            // Whoever has started us should see that a signal was the reason.
            // SAFETY: Ends this program with the signal that it got.
            unsafe {
                libc::signal(interrupted, libc::SIG_DFL);
                libc::raise(interrupted);
            }
        }
        false
    }
}

fn signal_name(number: i32) -> String {
    // SAFETY: The text stays until the next call, and only one thread calls this.
    let text = unsafe {
        let text = libc::strsignal(number);
        (!text.is_null()).then(|| {
            std::ffi::CStr::from_ptr(text)
                .to_string_lossy()
                .into_owned()
        })
    };
    text.unwrap_or_else(|| format!("Signal {number}"))
}
