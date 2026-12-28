//! The part that starts services, watches them, and starts them again. `init` runs it as root.
//!
//! It is one thread that waits for whatever happens next: the end of a program, a line that one
//! says, a question, or a certain time. Nothing here may wait for something else. Each service is
//! at one `Step`, and `Manager::go_on` starts what comes next.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, PipeReader, PipeWriter, Read, Write},
    os::{
        fd::{AsRawFd, IntoRawFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::Path,
    rc::Rc,
    sync::atomic::{AtomicI32, Ordering},
    time::{Duration, Instant},
};

use ristux_programs::{
    accounts::Account, describe, peer::Peer, processes::Process, sandbox::Sandbox,
};
use serde_json::{Value, json};

use crate::{
    SOCKET,
    journal::Journal,
    program::{self, End, Output, set_nonblocking},
    service::{self, Phase, Program, Reload, Service, Step, main_commands, send_signal, title},
    timer::{self, Clock, Next, Timer},
    unit::{self, Kill, Kind, Unit},
};

const MOST_CLIENTS: usize = 64;
const LONGEST_REQUEST: usize = 64 << 10;
/// How long a client may take to ask, and to read the answer.
const PATIENCE: Duration = Duration::from_secs(10);
/// How long processes may take to end after `SIGKILL`.
const KILL_TIME: Duration = Duration::from_secs(5);
/// How long what services have left behind may take to end when the computer is turned off.
const REMAINS_TIME: Duration = Duration::from_secs(5);

/// A status for the command, and what it says.
type Failure = (u8, String);

/// What a client waits for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Goal {
    Up,
    Down,
    Reloaded,
}

struct Client {
    stream: UnixStream,
    peer: Peer,
    input: Vec<u8>,
    output: Vec<u8>,
    goals: Vec<(String, Goal)>,
    failure: Option<Failure>,
    /// None while it waits for services, which can take as long as it wants.
    deadline: Option<Instant>,
    is_done: bool,
}

/// What `poll` watches. The numbers are places in lists.
enum Watched {
    Signals,
    Requests,
    Clock,
    Output(usize),
    Client(usize),
    Group(String),
    Remains(usize),
}

struct Manager {
    journal: Journal,
    services: BTreeMap<String, Service>,
    timers: BTreeMap<String, Timer>,
    outputs: Vec<Output>,
    clients: Vec<Client>,
    /// Groups of services that have ended, with processes that may go on.
    remains: Vec<Sandbox>,
    clock: Clock,
    boot: Instant,
    /// The computer is turned off, and this is over then.
    is_last: bool,
}

/// The end of a pipe where the handler of signals writes.
static SIGNALS: AtomicI32 = AtomicI32::new(-1);

extern "C" fn note_signal(number: libc::c_int) {
    let byte = number as u8;
    // SAFETY: The byte is there, and this call may be made in a handler. If the pipe is full,
    // there is enough in it to wake the loop.
    unsafe { libc::write(SIGNALS.load(Ordering::Relaxed), (&raw const byte).cast(), 1) };
}

fn listen_to_signals() -> io::Result<PipeReader> {
    let (from, to): (PipeReader, PipeWriter) = io::pipe()?;
    set_nonblocking(&from)?;
    set_nonblocking(&to)?;
    SIGNALS.store(to.into_raw_fd(), Ordering::Relaxed);
    for signal in [libc::SIGCHLD, libc::SIGTERM] {
        let handler = note_signal as extern "C" fn(libc::c_int);
        // SAFETY: The handler only uses what is allowed in one.
        if unsafe { libc::signal(signal, handler as libc::sighandler_t) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(from)
}

/// Whether something that waits also waits for itself, over others.
fn leads_to(
    from: &str,
    to: &str,
    next: &impl Fn(&str) -> Vec<String>,
    seen: &mut BTreeSet<String>,
) -> bool {
    next(from)
        .iter()
        .any(|name| name == to || seen.insert(name.clone()) && leads_to(name, to, next, seen))
}

impl Manager {
    fn tell(&mut self, unit: &str, priority: u8, text: &str) {
        let text = format!("<{priority}>{text}");
        self.journal
            .write(Some(unit), "services", std::process::id(), &text);
    }

    fn go(&mut self, name: &str, step: Step) {
        let Some(service) = self.services.get_mut(name) else {
            return;
        };
        let before = service.phase();
        service.step = step;
        if service.phase() != before {
            service.changed = timer::today();
        }
    }

    // The way of a service

    /// Starts one after those that it needs, once `advance` lets it.
    fn start(&mut self, name: &str, visited: &mut Vec<String>) -> Result<(), Failure> {
        if visited.iter().any(|other| other == name) {
            return Ok(());
        }
        visited.push(name.to_owned());
        let failed = |text: String| (1, format!("Failed to start {name}: {text}"));
        if self.is_last {
            return Err(failed("The computer is being turned off.".into()));
        }
        if name.ends_with(".target") && unit::find(name).is_none() {
            // They only say when something happens, which is known here without them.
            return Ok(());
        }
        let unit = Unit::load(name).map_err(|text| match text.ends_with("not found.") {
            true => (5, format!("Failed to start {name}: {text}")),
            false => failed(text),
        })?;
        for problem in &unit.problems {
            let text = format!("{}: {problem}", unit.path.display());
            self.tell(name, 4, &text);
        }
        let is_service = name.ends_with(".service");
        if unit.start.is_empty() && is_service {
            return Err(failed(format!(
                "Unit {name} has a bad unit file setting: there is no ExecStart."
            )));
        }
        let mut problems = unit.problems.iter();
        if problems.any(|problem| problem.starts_with("Type=forking")) {
            return Err(failed(
                "Type=forking is not supported: the program has to stay in front.".into(),
            ));
        }
        for other in &unit.requires {
            self.start(other, visited)?;
        }
        for other in &unit.wants {
            let _ = self.start(other, visited);
        }
        if name.ends_with(".timer") {
            return self.start_timer(unit).map_err(failed);
        }
        if !is_service {
            return Ok(());
        }

        let service = self.services.entry(name.to_owned()).or_default();
        service.problem = None;
        match service.step {
            Step::Idle => {}
            // Nobody wants to wait for the end of the pause.
            Step::Pausing => {
                service.deadline = None;
                self.go(name, Step::Waiting);
                return Ok(());
            }
            _ => {
                service.again = service.is_leaving;
                return Ok(());
            }
        }
        let missing = missing_condition(&unit);
        if let Some(condition) = missing {
            service.has_failed = false;
            let text = format!("{} was skipped, because of {condition}.", title(&unit));
            self.tell(name, 6, &text);
            return Ok(());
        }
        let now = Instant::now();
        if !service.may_start(&unit, now) {
            return Err(failed(format!(
                "Unit {name} was started too often in a short time. 'systemctl reset-failed {name}' allows it again."
            )));
        }
        service.starts.push_back(now);
        service.unit = Rc::new(unit);
        (service.is_at_limit, service.has_failed) = (false, false);
        (service.restarts, service.last_end) = (0, None);
        self.go(name, Step::Waiting);
        Ok(())
    }

    fn start_timer(&mut self, unit: Unit) -> Result<(), String> {
        let (name, timing) = (unit.name.clone(), &unit.timer);
        if self.timers.contains_key(&name) {
            return Ok(());
        }
        let spans = [
            &timing.after_boot,
            &timing.after_begin,
            &timing.after_start,
            &timing.after_end,
        ];
        if timing.dates.is_empty() && spans.iter().all(|spans| spans.is_empty()) {
            return Err(format!("Unit {name} does not say when it runs out."));
        }
        let text = format!("Started {}.", title(&unit));
        let timer = Timer::new(Rc::new(unit), Instant::now(), timer::today());
        self.timers.insert(name.clone(), timer);
        self.tell(&name, 6, &text);
        Ok(())
    }

    /// Stops one and those that cannot be without it. With `again`, they come back afterwards.
    fn stop(&mut self, name: &str, again: bool) -> Result<(), Failure> {
        if let Some(timer) = self.timers.remove(name) {
            let text = format!("Stopped {}.", title(&timer.unit));
            self.tell(name, 6, &text);
            return Ok(());
        }
        let Some(service) = self.services.get_mut(name) else {
            if unit::find(name).is_none() {
                return Err((5, format!("Failed to stop {name}: Unit {name} not loaded.")));
            }
            return Ok(());
        };
        if service.step == Step::Idle {
            return Ok(());
        }
        service.again = again;
        if std::mem::replace(&mut service.is_leaving, true) {
            return Ok(());
        }
        let (step, unit) = (service.step, Rc::clone(&service.unit));
        let needs_it = |other: &Service| {
            let mut names = other.unit.requires.iter().chain(&other.unit.part_of);
            other.step != Step::Idle && names.any(|own| own == name)
        };
        let others = self.services.iter().filter(|(_, other)| needs_it(other));
        let others: Vec<_> = others.map(|(other, _)| other.clone()).collect();
        for other in others {
            self.stop(&other, again)?;
        }
        match step {
            Step::Waiting | Step::Pausing => {
                self.tell(name, 6, &format!("Stopped {}.", title(&unit)));
                self.rest(name, false);
            }
            Step::Before(_) | Step::Main(_) | Step::After(_) => {
                self.tell(name, 6, &format!("Stopping {}...", title(&unit)));
                self.end_programs(name);
            }
            Step::Running | Step::Stays => {
                self.tell(name, 6, &format!("Stopping {}...", title(&unit)));
                match self.services.get_mut(name) {
                    // It still reads its settings. Its end goes on when that has ended.
                    Some(Service {
                        control: Some(control),
                        ..
                    }) => send_signal(control.child.id(), libc::SIGKILL),
                    _ => self.go(name, Step::Leaving),
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Lets services begin or end whose turn has come.
    fn advance(&mut self) {
        loop {
            let mut has_changed = false;
            let waiting = self.services.iter();
            let waiting =
                waiting.filter(|(_, it)| [Step::Waiting, Step::Leaving].contains(&it.step));
            let waiting: Vec<_> = waiting.map(|(name, it)| (name.clone(), it.step)).collect();
            for (name, step) in waiting {
                // One before it in the list can have changed it.
                let is_same = self.services.get(&name).is_some_and(|it| it.step == step);
                if !is_same || self.has_to_wait(&name, step) {
                    continue;
                }
                has_changed = true;
                if step == Step::Waiting {
                    self.begin(&name);
                } else {
                    self.begin_end(&name);
                }
            }
            if !has_changed {
                return;
            }
        }
    }

    /// Those that have to be started before a service, or stopped before it.
    fn before(&self, name: &str, step: Step) -> Vec<String> {
        let Some(own) = self.services.get(name) else {
            return Vec::new();
        };
        let comes_after = |later: &Unit, earlier: &Unit| {
            later.after.contains(&earlier.name) || earlier.before.contains(&later.name)
        };
        let others = self.services.iter().filter(|(other, _)| *other != name);
        let others = others.filter(|(_, other)| match step {
            // Also one that ends now, but only to start again.
            Step::Waiting => {
                (other.step.is_starting() || other.again) && comes_after(&own.unit, &other.unit)
            }
            _ => {
                other.is_leaving && other.step != Step::Idle && comes_after(&other.unit, &own.unit)
            }
        });
        others.map(|(other, _)| other.clone()).collect()
    }

    /// Whether others come first. Circles are cut, or nobody in them would ever begin.
    fn has_to_wait(&self, name: &str, step: Step) -> bool {
        let next = |other: &str| match self.services.get(other) {
            Some(service) if service.step == step => self.before(other, step),
            _ => Vec::new(),
        };
        let others = self.before(name, step);
        let mut others = others.iter();
        others.any(|other| !leads_to(other, name, &next, &mut BTreeSet::new()))
    }

    fn begin(&mut self, name: &str) {
        let Some(service) = self.services.get(name) else {
            return;
        };
        let unit = Rc::clone(&service.unit);
        let has_failed = |other: &&String| {
            let other = self.services.get(*other);
            other.is_some_and(|other| other.has_failed || other.problem.is_some())
        };
        if let Some(other) = unit.requires.iter().find(has_failed) {
            let text = format!("it needs {other}, which has failed.");
            self.give_up(name, text);
            return;
        }
        let (group, problems) = match service::make_group(&unit) {
            Ok(made) => made,
            Err(err) => {
                self.give_up(name, format!("there is no group for its processes: {err}"));
                return;
            }
        };
        for problem in problems {
            self.tell(name, 4, &problem);
        }
        let start_time = unit.start_time.or(match unit.kind {
            Kind::Simple => Some(Duration::from_secs(90)),
            Kind::Once => None,
        });
        if let Some(service) = self.services.get_mut(name) {
            service.group = Some(group);
            service.end = None;
            service.is_killed = false;
            service.uses.started = Some(Instant::now());
            service.deadline = deadline(start_time);
        }
        self.go(name, Step::Before(0));
        self.go_on(name);
    }

    /// It cannot even begin.
    fn give_up(&mut self, name: &str, why: String) {
        let text = format!("Failed to start {name}: {why}");
        self.tell(name, 3, &text);
        if let Some(service) = self.services.get_mut(name) {
            service.problem = Some((1, text));
        }
        self.rest(name, true);
    }

    fn begin_end(&mut self, name: &str) {
        let is_last = self.is_last;
        let Some(service) = self.services.get_mut(name) else {
            return;
        };
        service.deadline = deadline(Some(service.unit.stop_time(is_last)));
        // The commands for the end are for a service that is still there.
        let has_gone = service.main.is_none() && service.unit.kind == Kind::Simple;
        if has_gone {
            self.end_programs(name);
        } else {
            self.go(name, Step::Stop(0));
            self.go_on(name);
        }
    }

    /// Starts the command that comes next, or goes to the next step if there is none.
    fn go_on(&mut self, name: &str) {
        loop {
            let Some(service) = self.services.get(name) else {
                return;
            };
            let unit = Rc::clone(&service.unit);
            let main_count = main_commands(&unit);
            let (line, following) = match service.step {
                Step::Before(at) => match unit.before_start.get(at) {
                    Some(line) => (line, Step::Before(at + 1)),
                    None => {
                        self.go(name, Step::Main(0));
                        continue;
                    }
                },
                Step::Main(at) if at < main_count => (&unit.start[at], Step::Main(at + 1)),
                Step::Main(_) => {
                    self.go(name, Step::After(0));
                    continue;
                }
                Step::After(at) => match unit.after_start.get(at) {
                    Some(line) => (line, Step::After(at + 1)),
                    None => return self.has_started(name),
                },
                Step::Stop(at) => match unit.stop.get(at) {
                    Some(line) => (line, Step::Stop(at + 1)),
                    None => return self.end_programs(name),
                },
                Step::Cleaning(at) => match unit.after_stop.get(at) {
                    Some(line) => (line, Step::Cleaning(at + 1)),
                    None => return self.finish(name),
                },
                _ => return,
            };
            let is_main = matches!(service.step, Step::Main(_));
            let is_over = matches!(service.step, Step::Stop(_) | Step::Cleaning(_));
            match self.start_program(name, &unit, line, is_main) {
                // The main program of these is there for as long as the service.
                Ok(()) if is_main && unit.kind == Kind::Simple => self.go(name, Step::After(0)),
                Ok(()) => return,
                Err(_) if is_main && unit.kind == Kind::Simple && line.may_fail => {
                    return self.fail(name, End::Status(0));
                }
                Err(_) if line.may_fail || is_over => self.go(name, following),
                Err(end) => return self.fail(name, end),
            }
        }
    }

    fn start_program(
        &mut self,
        name: &str,
        unit: &Unit,
        line: &unit::Line,
        is_main: bool,
    ) -> Result<(), End> {
        let Some(service) = self.services.get_mut(name) else {
            return Err(End::Status(1));
        };
        let Some(group) = &service.group else {
            return Err(End::Status(1));
        };
        let main = service.main_number();
        let extra = main.map(|main| ("MAINPID", main.to_string()));
        match program::start(unit, line, extra.as_slice(), group) {
            Ok((child, output)) => {
                let program = Program {
                    child,
                    may_fail: line.may_fail,
                };
                if is_main {
                    service.main = Some(program);
                } else {
                    service.control = Some(program);
                }
                self.outputs.extend(output);
                Ok(())
            }
            Err((end, text)) => {
                self.tell(name, 3, &text);
                Err(end)
            }
        }
    }

    fn has_started(&mut self, name: &str) {
        let Some(service) = self.services.get_mut(name) else {
            return;
        };
        service.deadline = None;
        let unit = Rc::clone(&service.unit);
        match unit.kind {
            Kind::Simple => {
                self.go(name, Step::Running);
                self.tell(name, 6, &format!("Started {}.", title(&unit)));
            }
            Kind::Once if unit.stays => {
                self.go(name, Step::Stays);
                self.tell(name, 6, &format!("Finished {}.", title(&unit)));
            }
            Kind::Once => self.fail(name, End::Status(0)),
        }
    }

    /// The run is over, whether that is good or bad.
    fn fail(&mut self, name: &str, end: End) {
        if let Some(service) = self.services.get_mut(name) {
            service.end.get_or_insert(end);
        }
        self.end_programs(name);
    }

    /// Tells the programs to end that are left.
    fn end_programs(&mut self, name: &str) {
        let is_last = self.is_last;
        let Some(service) = self.services.get_mut(name) else {
            return;
        };
        service.deadline = deadline(Some(service.unit.stop_time(is_last)));
        let signal = service.unit.signal;
        match service.unit.kill {
            Kill::All => service.signal_all(signal),
            Kill::Main | Kill::Mixed => service.signal_own(signal),
            Kill::Nothing => {}
        }
        // One that was stopped would never hear it.
        service.signal_own(libc::SIGCONT);
        self.go(name, Step::Ending);
        self.check_end(name);
    }

    /// Goes on if nothing is left that has to end first.
    fn check_end(&mut self, name: &str) {
        let is_last = self.is_last;
        let Some(service) = self.services.get_mut(name) else {
            return;
        };
        if service.step != Step::Ending || service.main.is_some() || service.control.is_some() {
            return;
        }
        if service.takes_all() && !service.is_empty() {
            if service.unit.kill == Kill::Mixed {
                service.signal_all(libc::SIGKILL);
            }
            return;
        }
        service.deadline = deadline(Some(service.unit.stop_time(is_last)));
        self.go(name, Step::Cleaning(0));
        self.go_on(name);
    }

    /// Everything has ended. Now it starts again, or rests.
    fn finish(&mut self, name: &str) {
        let now = Instant::now();
        let Some(service) = self.services.get_mut(name) else {
            return;
        };
        let unit = Rc::clone(&service.unit);
        let mut end = service.end.take().unwrap_or(End::Status(0));
        if end == End::Signal(libc::SIGKILL) && service.was_too_large() {
            end = End::TooLarge;
        }
        let is_fine = end.is_fine(&unit);
        let is_wanted = !service.is_leaving;
        let wants_restart = is_wanted && end.restarts(&unit);
        let is_at_limit = wants_restart && !service.may_start(&unit, now);
        let consumption = service.consumption();
        service.last_end = Some(end.clone());
        service.uses.ended = Some(now);
        service.is_at_limit = is_at_limit;
        // What may stay is not ended with the group.
        let group = service.group.take();
        if !service.takes_all()
            && let Some(group) = group
        {
            self.remains.push(group);
        }

        if !is_fine {
            self.tell(name, 5, &format!("Its program ended: {}", end.text()));
        }
        if let Some(text) = consumption {
            self.tell(name, 6, &text);
        }
        if wants_restart && !is_at_limit {
            if let Some(service) = self.services.get_mut(name) {
                service.restarts += 1;
                service.deadline = now.checked_add(unit.restart_pause);
            }
            self.go(name, Step::Pausing);
            return;
        }
        if is_at_limit {
            let text = "It ended too often in a short time, and is not started again.";
            self.tell(name, 3, text);
        }
        // Whoever stops it does not care how it ends, unless it had to be killed.
        let has_failed =
            is_at_limit || !is_fine && (is_wanted || end == End::Signal(libc::SIGKILL));
        if has_failed {
            let result = if is_at_limit {
                "start-limit-hit"
            } else {
                end.result()
            };
            self.tell(name, 4, &format!("Failed with result '{result}'."));
        } else {
            let what = match (is_wanted, unit.kind) {
                (true, Kind::Once) => "Finished",
                (true, Kind::Simple) => "Ended:",
                (false, _) => "Stopped",
            };
            self.tell(name, 6, &format!("{what} {}.", title(&unit)));
        }
        self.rest(name, has_failed);
    }

    /// Nothing of it runs any more.
    fn rest(&mut self, name: &str, has_failed: bool) {
        let Some(service) = self.services.get_mut(name) else {
            return;
        };
        (service.deadline, service.is_leaving) = (None, false);
        let again = std::mem::take(&mut service.again);
        self.go(name, Step::Idle);
        if let Some(service) = self.services.get_mut(name) {
            service.has_failed = has_failed;
        }
        if again && let Err(failure) = self.start(name, &mut Vec::new()) {
            self.tell(name, 3, &failure.1);
            if let Some(service) = self.services.get_mut(name) {
                service.problem = Some(failure);
            }
        }
    }

    // What happens to its programs

    /// Finds the programs that have ended.
    fn take_ends(&mut self) {
        let mut ended = Vec::new();
        for (name, service) in &mut self.services {
            for (program, is_main) in [(&mut service.main, true), (&mut service.control, false)] {
                if let Some(running) = program
                    && let Some(status) = running.child.try_wait().transpose()
                {
                    let end = status.map_or(End::Status(1), End::of);
                    let may_fail = running.may_fail;
                    ended.push((name.clone(), running.child.id(), is_main, may_fail, end));
                    *program = None;
                }
            }
        }
        for (name, process, is_main, may_fail, end) in ended {
            // What it has said last belongs before the news of its end.
            let mut outputs = self.outputs.iter_mut();
            if let Some(output) = outputs.find(|output| output.process == process) {
                output.read(&mut self.journal, true);
            }
            if is_main {
                self.main_ended(&name, may_fail, end);
            } else {
                self.control_ended(&name, may_fail, end);
            }
        }
    }

    fn main_ended(&mut self, name: &str, may_fail: bool, end: End) {
        let Some(service) = self.services.get_mut(name) else {
            return;
        };
        let end = if may_fail { End::Status(0) } else { end };
        match service.step {
            Step::Main(at) if end.is_fine(&service.unit) => {
                self.go(name, Step::Main(at + 1));
                self.go_on(name);
            }
            Step::Main(_) | Step::After(_) | Step::Running => self.fail(name, end),
            _ => {
                service.end.get_or_insert(end);
                self.check_end(name);
            }
        }
    }

    fn control_ended(&mut self, name: &str, may_fail: bool, end: End) {
        let Some(service) = self.services.get_mut(name) else {
            return;
        };
        let (step, unit) = (service.step, Rc::clone(&service.unit));
        let is_fine = may_fail || end.is_fine(&unit);
        let (lines, at) = match step {
            Step::Before(at) => {
                // Nothing of it may stay when the next one begins.
                service.signal_all(libc::SIGKILL);
                (&unit.before_start, at)
            }
            Step::After(at) => (&unit.after_start, at),
            Step::Stop(at) => (&unit.stop, at),
            Step::Cleaning(at) => (&unit.after_stop, at),
            Step::Running => return self.reload_ended(name, is_fine.then_some(()).ok_or(end)),
            _ => return self.check_end(name),
        };
        if !is_fine {
            let text = format!("{} ended: {}", lines[at].words[0], end.text());
            self.tell(name, 4, &text);
        }
        match step {
            Step::Before(at) if is_fine => self.go(name, Step::Before(at + 1)),
            Step::After(at) if is_fine => self.go(name, Step::After(at + 1)),
            Step::Stop(at) => self.go(name, Step::Stop(at + 1)),
            Step::Cleaning(at) => self.go(name, Step::Cleaning(at + 1)),
            _ => return self.fail(name, end),
        }
        self.go_on(name);
    }

    fn reload(&mut self, name: &str) -> Result<(), Failure> {
        let failed = |text: String| (1, format!("Failed to reload {name}: {text}"));
        let is_running = |service: &&mut Service| service.step == Step::Running;
        let service = self.services.get_mut(name).filter(is_running);
        let service = service.ok_or_else(|| failed(format!("Unit {name} is not active.")))?;
        if service.reload.is_some() {
            return Ok(());
        }
        let unit = Unit::load(name).map_err(failed)?;
        if unit.reload.is_empty() {
            return Err((
                3,
                format!(
                    "Failed to reload {name}: Job type reload is not applicable for unit {name}."
                ),
            ));
        }
        service.deadline = deadline(Some(unit.stop_time(false)));
        service.reload = Some(Reload {
            unit: Rc::new(unit),
            at: 0,
            error: None,
        });
        self.go_on_reload(name);
        Ok(())
    }

    fn go_on_reload(&mut self, name: &str) {
        let Some(service) = self.services.get_mut(name) else {
            return;
        };
        while let Some(reload) = &service.reload
            && reload.error.is_none()
        {
            let (unit, at) = (Rc::clone(&reload.unit), reload.at);
            let Some(line) = unit.reload.get(at) else {
                break;
            };
            match self.start_program(name, &unit, line, false) {
                Ok(()) => return,
                Err(end) => return self.reload_ended(name, line.may_fail.then_some(()).ok_or(end)),
            }
        }
        service.deadline = None;
    }

    /// A command of `ExecReload=` has ended.
    fn reload_ended(&mut self, name: &str, result: Result<(), End>) {
        let Some(service) = self.services.get_mut(name) else {
            return;
        };
        if let Some(reload) = &mut service.reload {
            reload.at += 1;
            reload.error = result.err().map(|end| end.text());
        }
        if service.is_leaving {
            self.go(name, Step::Leaving);
        } else {
            self.go_on_reload(name);
        }
    }

    /// Something has taken too long, or a pause is over.
    fn time_is_over(&mut self, name: &str) {
        let is_last = self.is_last;
        let Some(service) = self.services.get_mut(name) else {
            return;
        };
        service.deadline = None;
        match service.step {
            Step::Before(_) | Step::Main(_) | Step::After(_) => {
                self.tell(name, 4, "It did not start in time.");
                self.fail(name, End::TimeOver);
            }
            Step::Stop(_) | Step::Cleaning(_) | Step::Running => {
                service.deadline = deadline(Some(service.unit.stop_time(is_last)));
                if let Some(control) = &service.control {
                    send_signal(control.child.id(), libc::SIGKILL);
                }
            }
            Step::Ending if !service.is_killed => {
                service.is_killed = true;
                service.deadline = deadline(Some(KILL_TIME));
                if service.takes_all() {
                    service.signal_all(libc::SIGKILL);
                } else {
                    service.signal_own(libc::SIGKILL);
                }
                self.tell(name, 4, "It did not end in time, and is killed.");
            }
            Step::Ending => {
                // Only the kernel can keep them now, and others should not wait for that.
                (service.main, service.control) = (None, None);
                service.end.get_or_insert(End::Signal(libc::SIGKILL));
                self.tell(name, 3, "Some of its processes do not end.");
                self.go(name, Step::Cleaning(0));
                self.go_on(name);
            }
            Step::Pausing => {
                service.starts.push_back(Instant::now());
                let text = format!("Starting it again, for the {}. time.", service.restarts);
                self.go(name, Step::Waiting);
                self.tell(name, 6, &text);
            }
            _ => {}
        }
    }

    // Timers

    /// When a timer runs out. Nothing while what it starts is still at work.
    fn next_of(&self, timer: &Timer) -> Option<Next> {
        let service = self.services.get(&timer.target);
        if service.is_some_and(|service| service.step != Step::Idle) {
            return None;
        }
        let uses = service.map(|service| service.uses).unwrap_or_default();
        Some(timer.next(self.boot, uses))
    }

    /// Starts what is due. Returns when the next one is.
    fn run_timers(&mut self) -> Option<Instant> {
        let (now, date) = (Instant::now(), timer::today());
        let is_due = |timer: &Timer| {
            let next = self.next_of(timer);
            next.is_some_and(|next| next.is_over(now, date))
        };
        let due = self.timers.iter().filter(|(_, timer)| is_due(timer));
        let due: Vec<_> = due.map(|(name, _)| name.clone()).collect();
        for name in due {
            let Some(timer) = self.timers.get_mut(&name) else {
                continue;
            };
            timer.note(now, date);
            let target = timer.target.clone();
            if let Err((_, text)) = self.start(&target, &mut Vec::new()) {
                self.tell(&name, 4, text.lines().next().unwrap_or_default());
            }
        }
        let next = self.timers.values().filter_map(|timer| self.next_of(timer));
        let next: Vec<_> = next.collect();
        let date = next.iter().filter_map(|next| next.date).min();
        if let Err(err) = self.clock.set(date) {
            eprintln!("no timer for dates: {}", describe(&err));
        }
        next.iter().filter_map(|next| next.at).min()
    }

    // Requests

    fn status(&self, name: &str, enabled: &[String]) -> Value {
        let found = Unit::load(name);
        let none = Service::default();
        let service = self.services.get(name);
        let timer = self.timers.get(name);
        let known = service.map(|service| &*service.unit);
        let known = known.or(timer.map(|timer| &*timer.unit));
        let service = service.unwrap_or(&none);
        let unit = found.as_ref().ok().or(known);
        let numbers = service.members();
        let processes = numbers
            .iter()
            .filter_map(|it| Process::read(&it.to_string()));
        let processes: Vec<_> = processes
            .map(|process| json!({"pid": process.pid, "command": process.command_line()}))
            .collect();
        let usage = service.usage();
        let next = timer.map(|timer| self.next_of(timer));
        let (active, sub) = match (service.phase(), next) {
            (_, Some(Some(_))) => ("active", "waiting"),
            (_, Some(None)) => ("active", "running"),
            (Phase::Inactive, _) => ("inactive", "dead"),
            (Phase::Activating, _) => ("activating", "start"),
            (Phase::Active, _) if service.step == Step::Stays => ("active", "exited"),
            (Phase::Active, _) => ("active", "running"),
            (Phase::Deactivating, _) => ("deactivating", "stop-sigterm"),
            (Phase::Pausing, _) => ("activating", "auto-restart"),
            (Phase::Failed, _) => ("failed", "failed"),
        };
        let file = unit::file_state_among(name, enabled);
        let loaded = match &found {
            Ok(_) => "loaded",
            Err(_) if file == Some("masked") => "masked",
            Err(text) if text.ends_with("not found.") => "not-found",
            Err(_) => "error",
        };
        let result = match (&service.last_end, service.is_at_limit) {
            (_, true) => "start-limit-hit",
            (Some(end), _) if service.has_failed => end.result(),
            _ => "success",
        };
        let shown = next.flatten();
        let shown = shown.and_then(|next| next.shown(Instant::now(), timer::today()));
        json!({
            "name": name,
            "description": unit.map_or(name, |unit| &unit.description),
            "path": unit.map(|unit| unit.path.to_string_lossy()),
            "files": unit.map(|unit| unit.files.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>()),
            "loaded": loaded,
            "error": found.as_ref().err(),
            "enabled": file,
            "active": active,
            "sub": sub,
            "result": result,
            "end": service.last_end.as_ref().map(End::text),
            "code": service.last_end.as_ref().map_or(0, End::code),
            "main": service.main_number(),
            "since": timer.map_or(service.changed, |timer| timer.since),
            "restarts": service.restarts,
            "tasks": usage.threads,
            "most_tasks": service.unit.most_tasks,
            "memory": usage.memory,
            "memory_peak": usage.most_memory,
            "most_memory": service.unit.most_memory,
            "cpu_nanos": usage.runtime,
            "processes": processes,
            "problems": unit.map(|unit| unit.problems.clone()),
            "target": timer.map(|timer| &timer.target),
            "next": shown,
            "last": timer.and_then(|timer| timer.last_date),
        })
    }

    fn known(&self, enabled: &[String]) -> Vec<String> {
        let mut names = unit::all_names();
        names.extend(self.services.keys().cloned());
        names.extend(self.timers.keys().cloned());
        names.extend(enabled.iter().cloned());
        names.retain(|name| !name.contains("@."));
        names.sort();
        names.dedup();
        names
    }

    /// Whether what a client waits for is there. `None` if not yet.
    fn result(&self, name: &str, goal: Goal) -> Option<Result<(), Failure>> {
        let Some(service) = self.services.get(name) else {
            return Some(Ok(()));
        };
        let is_moving = service.is_leaving || service.again;
        match goal {
            Goal::Down => (service.step == Step::Idle || service.again).then_some(Ok(())),
            Goal::Reloaded => {
                if service.control.is_some() && service.step == Step::Running {
                    return None;
                }
                let error = service.reload.as_ref().and_then(|it| it.error.as_ref());
                Some(match error {
                    Some(text) => Err((1, format!("Failed to reload {name}: {text}"))),
                    None => Ok(()),
                })
            }
            Goal::Up if is_moving => None,
            Goal::Up => match (service.step, &service.problem, &service.last_end) {
                (Step::Idle, Some(problem), _) => Some(Err(problem.clone())),
                (Step::Idle, _, Some(end)) if service.has_failed => {
                    Some(Err(job_failed(name, end)))
                }
                (Step::Pausing, _, Some(end)) => Some(Err(job_failed(name, end))),
                (Step::Idle | Step::Running | Step::Stays | Step::Pausing, ..) => Some(Ok(())),
                _ => None,
            },
        }
    }

    /// Does what somebody asks for. Without an answer, the goals say what to wait for.
    fn answer(
        &mut self,
        request: &Value,
        peer: Peer,
        goals: &mut Vec<(String, Goal)>,
    ) -> Result<Value, Failure> {
        let verb = request["verb"].as_str().unwrap_or_default();
        let units = request["units"].as_array().into_iter().flatten();
        let units: Vec<_> = units.filter_map(Value::as_str).collect();
        let bad = units.iter().find(|name| !unit::is_name(name));
        if let Some(name) = bad {
            return Err((1, format!("Invalid unit name \"{name}\".")));
        }
        match verb {
            "status" => {
                let enabled = unit::enabled();
                let names = if units.is_empty() {
                    self.known(&enabled)
                } else {
                    units.iter().map(|name| (*name).to_owned()).collect()
                };
                let states = names.iter().map(|name| self.status(name, &enabled));
                return Ok(states.collect());
            }
            "log" => {
                self.log(request, peer);
                return Ok(Value::Null);
            }
            _ => {}
        }
        if peer.user != 0 {
            let what = units
                .first()
                .map_or_else(String::new, |name| format!(" {name}"));
            return Err((
                4,
                format!(
                    "Failed to {verb}{what}: only root can do that. Try 'sudo', or 'request' as a coding agent."
                ),
            ));
        }
        let mut last = Ok(Value::Null);
        for name in units {
            let is_active = self.timers.contains_key(name)
                || self.services.get(name).is_some_and(|service| {
                    service.step != Step::Idle && (!service.is_leaving || service.again)
                });
            let has_reload = || Unit::load(name).is_ok_and(|unit| !unit.reload.is_empty());
            let result = match verb {
                "start" => self.start(name, &mut Vec::new()).map(|()| Some(Goal::Up)),
                "stop" => self.stop(name, false).map(|()| Some(Goal::Down)),
                "reload" => self.reload(name).map(|()| Some(Goal::Reloaded)),
                "reload-or-restart" if is_active && has_reload() => {
                    self.reload(name).map(|()| Some(Goal::Reloaded))
                }
                "try-restart" if !is_active => Ok(None),
                "restart" | "try-restart" | "reload-or-restart" => {
                    self.restart(name).map(|()| Some(Goal::Up))
                }
                "reset-failed" => {
                    if let Some(service) = self.services.get_mut(name) {
                        service.starts.clear();
                        (service.is_at_limit, service.has_failed) = (false, false);
                        service.problem = None;
                    }
                    Ok(None)
                }
                "kill" => {
                    let signal = request["signal"].as_i64().unwrap_or(libc::SIGTERM.into()) as i32;
                    let service = self
                        .services
                        .get(name)
                        .filter(|service| !service.is_empty());
                    match service {
                        Some(service) => {
                            service.signal_all(signal);
                            Ok(None)
                        }
                        None => Err((1, format!("Failed to kill unit {name}: it does not run."))),
                    }
                }
                _ => return Err((1, format!("Unknown command verb '{verb}'."))),
            };
            match result {
                Ok(goal) => goals.extend(goal.map(|goal| (name.to_owned(), goal))),
                Err(failure) => last = Err(failure),
            }
        }
        last
    }

    fn restart(&mut self, name: &str) -> Result<(), Failure> {
        // One that cannot start should at least stay as it is.
        let is_there = unit::find(name).is_some();
        if is_there && !self.timers.contains_key(name) {
            let is_up = |service: &Service| service.step != Step::Idle;
            if self.services.get(name).is_some_and(is_up) {
                return self.stop(name, true);
            }
        }
        if self.timers.contains_key(name) {
            self.stop(name, false)?;
        }
        self.start(name, &mut Vec::new())
    }

    fn log(&mut self, request: &Value, peer: Peer) {
        let name = request["name"].as_str().filter(|name| !name.is_empty());
        let user = || Account::by_id(peer.user).map(|account| account.name);
        let name = name
            .map(str::to_owned)
            .or_else(user)
            .unwrap_or_else(|| peer.user.to_string());
        let name: String = name
            .chars()
            .filter(|letter| !letter.is_control())
            .take(64)
            .collect();
        let priority = request["priority"].as_u64().unwrap_or(5).min(7);
        let text = request["text"].as_str().unwrap_or_default();
        for line in text.lines() {
            self.journal
                .write(None, &name, peer.process, &format!("<{priority}>{line}"));
        }
    }

    // Clients

    fn welcome(&mut self, listener: &UnixListener) {
        while self.clients.len() < MOST_CLIENTS
            && let Ok((stream, _)) = listener.accept()
        {
            let Some(peer) = Peer::of(&stream) else {
                continue;
            };
            if stream.set_nonblocking(true).is_err() {
                continue;
            }
            self.clients.push(Client {
                stream,
                peer,
                input: Vec::new(),
                output: Vec::new(),
                goals: Vec::new(),
                failure: None,
                deadline: deadline(Some(PATIENCE)),
                is_done: false,
            });
        }
    }

    /// Something has come from a client: its question, or the news that it is gone.
    fn hear(&mut self, index: usize) {
        let client = &mut self.clients[index];
        let mut data = [0; 4096];
        loop {
            match client.stream.read(&mut data) {
                Ok(0) => {
                    client.is_done = true;
                    return;
                }
                Ok(len) => client.input.extend_from_slice(&data[..len]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    client.is_done = true;
                    return;
                }
            }
            if client.input.len() > LONGEST_REQUEST {
                client.is_done = true;
                return;
            }
        }
        let Some(end) = client.input.iter().position(|byte| *byte == b'\n') else {
            return;
        };
        // One question for each connection
        let has_asked = client.deadline.is_none() || !client.output.is_empty();
        if has_asked {
            return;
        }
        let request = serde_json::from_slice(&client.input[..end]).unwrap_or_default();
        let (peer, mut goals) = (client.peer, Vec::new());
        let result = self.answer(&request, peer, &mut goals);
        let client = &mut self.clients[index];
        client.deadline = None;
        match result {
            Ok(value) if goals.is_empty() => client.reply(Ok(value)),
            result => (client.failure, client.goals) = (result.err(), goals),
        }
    }

    /// Answers those whose goals are reached.
    fn answer_clients(&mut self) {
        let mut clients = std::mem::take(&mut self.clients);
        for client in clients
            .iter_mut()
            .filter(|client| client.deadline.is_none())
        {
            let failure = &mut client.failure;
            client
                .goals
                .retain(|(name, goal)| match self.result(name, *goal) {
                    None => true,
                    Some(result) => {
                        *failure = result.err().or(failure.take());
                        false
                    }
                });
            if client.goals.is_empty() {
                let result = client.failure.take().map_or(Ok(Value::Null), Err);
                client.reply(result);
            }
        }
        self.clients = clients;
        // Goals are reached by now, and the next one starts without them.
        for service in self.services.values_mut() {
            if service.reload.is_some() && service.control.is_none() {
                service.reload = None;
            }
        }
    }

    // The loop

    /// Everything that can be done without waiting. Returns when a timer runs out.
    fn settle(&mut self) -> Option<Instant> {
        self.advance();
        let next = self.run_timers();
        self.advance();
        // A question that comes next can be about these lines.
        self.journal.flush();
        self.answer_clients();
        self.clients.iter_mut().for_each(Client::send);
        self.clients.retain(|client| !client.is_done);
        next
    }

    fn run(&mut self, listener: &UnixListener, mut signals: PipeReader) {
        loop {
            let next_timer = self.settle();
            if self.is_last
                && self
                    .services
                    .values()
                    .all(|service| service.step == Step::Idle)
            {
                return;
            }
            let (mut files, watched) = self.files(listener, &signals);
            let deadlines = self
                .services
                .values()
                .filter_map(|service| service.deadline);
            let patience = self.clients.iter().filter_map(|client| client.deadline);
            let next = deadlines.chain(patience).chain(next_timer).min();
            wait(&mut files, next);

            // Lines come before the news of an end, and questions after both.
            let is_ready = |at: usize| files[at].revents != 0;
            let mut done = Vec::new();
            for (at, _) in watched.iter().enumerate().filter(|(at, _)| is_ready(*at)) {
                if let Watched::Output(index) = watched[at]
                    && !self.outputs[index].read(&mut self.journal, false)
                {
                    done.push(index);
                }
            }
            for index in done.into_iter().rev() {
                self.outputs.swap_remove(index);
            }
            let mut empty = Vec::new();
            for (at, what) in watched.into_iter().enumerate() {
                if !is_ready(at) {
                    continue;
                }
                match what {
                    Watched::Signals => self.take_signals(&mut signals),
                    Watched::Requests => self.welcome(listener),
                    Watched::Clock => {
                        if self.clock.read() {
                            let date = timer::today();
                            let timers = self.timers.values_mut();
                            timers.for_each(|timer| timer.clock_changed(date));
                        }
                    }
                    Watched::Client(index) => self.hear(index),
                    Watched::Group(name) => self.check_end(&name),
                    Watched::Remains(index) => empty.push(index),
                    Watched::Output(_) => {}
                }
            }
            for index in empty.into_iter().rev() {
                self.remains.swap_remove(index);
            }
            let now = Instant::now();
            let is_over = |deadline: Option<Instant>| deadline.is_some_and(|at| at <= now);
            let late = self.services.iter().filter(|(_, it)| is_over(it.deadline));
            let late: Vec<_> = late.map(|(name, _)| name.clone()).collect();
            late.iter().for_each(|name| self.time_is_over(name));
            self.clients.retain(|client| !is_over(client.deadline));
        }
    }

    /// What can happen next.
    fn files(
        &self,
        listener: &UnixListener,
        signals: &PipeReader,
    ) -> (Vec<libc::pollfd>, Vec<Watched>) {
        let mut files = Vec::new();
        let mut watched = Vec::new();
        let mut add = |file: &dyn AsRawFd, what: Watched, events: libc::c_short| {
            files.push(libc::pollfd {
                fd: file.as_raw_fd(),
                events,
                revents: 0,
            });
            watched.push(what);
        };
        add(signals, Watched::Signals, libc::POLLIN);
        if self.clients.len() < MOST_CLIENTS {
            add(listener, Watched::Requests, libc::POLLIN);
        }
        if let Some(clock) = self.clock.file() {
            add(&clock, Watched::Clock, libc::POLLIN);
        }
        for (index, output) in self.outputs.iter().enumerate() {
            add(&output.pipe, Watched::Output(index), libc::POLLIN);
        }
        for (index, client) in self.clients.iter().enumerate() {
            let events = match client.output.is_empty() {
                true => libc::POLLIN,
                false => libc::POLLOUT,
            };
            add(&client.stream, Watched::Client(index), events);
        }
        for (name, service) in &self.services {
            if service.waits_for_group()
                && let Some(group) = &service.group
            {
                add(group, Watched::Group(name.clone()), libc::POLLIN);
            }
        }
        for (index, group) in self.remains.iter().enumerate() {
            add(group, Watched::Remains(index), libc::POLLIN);
        }
        (files, watched)
    }

    fn take_signals(&mut self, signals: &mut PipeReader) {
        let mut data = [0; 64];
        let mut wants_end = false;
        while let Ok(len @ 1..) = signals.read(&mut data) {
            wants_end |= data[..len].contains(&(libc::SIGTERM as u8));
        }
        self.take_ends();
        if wants_end && !self.is_last {
            self.stop_all();
        }
    }

    /// `init` turns the computer off when this process has ended.
    fn stop_all(&mut self) {
        self.is_last = true;
        self.timers.clear();
        let names: Vec<_> = self.services.keys().cloned().collect();
        for name in names {
            let _ = self.stop(&name, false);
            let Some(service) = self.services.get_mut(&name) else {
                continue;
            };
            service.again = false;
            // One that is already ending had more time before.
            let last = deadline(Some(service.unit.stop_time(true)));
            service.deadline = service.deadline.min(last).or(service.deadline);
        }
    }

    /// Ends what services have left behind, such as sessions of those who came over the network.
    fn end_remains(&mut self) {
        let until = Instant::now() + REMAINS_TIME;
        // Shells only end with the second one.
        for signal in [libc::SIGTERM, libc::SIGCONT, libc::SIGHUP] {
            for group in &self.remains {
                let _ = group.signal(signal);
            }
        }
        while !self.remains.is_empty() && Instant::now() < until {
            let file = |group: &Sandbox| libc::pollfd {
                fd: group.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let mut files: Vec<_> = self.remains.iter().map(file).collect();
            wait(&mut files, Some(until));
            let mut files = files.iter();
            self.remains
                .retain(|_| files.next().is_none_or(|file| file.revents == 0));
        }
        // The kernel ends the others together with this process.
    }

    /// Starts what belongs to the start of the system. `advance` finds the order.
    fn start_all(&mut self) {
        for name in unit::enabled() {
            // The journal has what went wrong, unless there was no unit at all.
            if let Err((_, text)) = self.start(&name, &mut Vec::new()) {
                self.tell(&name, 4, text.lines().next().unwrap_or_default());
            }
        }
    }
}

impl Client {
    fn reply(&mut self, result: Result<Value, Failure>) {
        let answer = match result {
            Ok(value) => json!({"result": value}),
            Err((status, text)) => json!({"status": status, "error": text}),
        };
        self.output = format!("{answer}\n").into_bytes();
        self.deadline = deadline(Some(PATIENCE));
    }

    /// Sends as much of the answer as fits.
    fn send(&mut self) {
        while !self.output.is_empty() {
            match self.stream.write(&self.output) {
                Ok(len) => {
                    self.output.drain(..len);
                    self.is_done = self.output.is_empty();
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return,
                Err(_) => {
                    self.is_done = true;
                    return;
                }
            }
        }
    }
}

fn job_failed(name: &str, end: &End) -> Failure {
    (
        1,
        format!(
            "Job for {name} failed: {}.\nSee \"systemctl status {name}\" and \"journalctl -xeu {name}\" for details.",
            end.text()
        ),
    )
}

/// The first condition of a unit that is not true.
fn missing_condition(unit: &Unit) -> Option<String> {
    let wanted = |condition: &str| match condition.strip_prefix('!') {
        Some(rest) => (rest.to_owned(), false),
        None => (condition.to_owned(), true),
    };
    let mut paths = unit.conditions.iter();
    let path = paths.find(|condition| {
        let (path, wanted) = wanted(condition);
        Path::new(&path).exists() != wanted
    });
    if let Some(path) = path {
        return Some(format!("ConditionPathExists={path}"));
    }
    if unit.boot_conditions.is_empty() {
        return None;
    }
    let line = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let mut words = unit.boot_conditions.iter();
    let word = words.find(|condition| {
        let (word, wanted) = wanted(condition);
        let is_it = |own: &str| own == word || own.split('=').next() == Some(&*word);
        line.split_whitespace().any(is_it) != wanted
    });
    word.map(|word| format!("ConditionKernelCommandLine={word}"))
}

/// Nothing for times that never come.
fn deadline(time: Option<Duration>) -> Option<Instant> {
    Instant::now().checked_add(time?)
}

/// Waits until something happens, or until a certain moment.
fn wait(files: &mut [libc::pollfd], until: Option<Instant>) {
    let millis = until.map_or(-1, |until| {
        let left = until.saturating_duration_since(Instant::now());
        // Rounded up, or the last part of a millisecond would be many rounds.
        let millis = left.as_nanos().div_ceil(1_000_000);
        i32::try_from(millis).unwrap_or(i32::MAX)
    });
    // SAFETY: The list is there for as long as the call takes. After an error, such as a signal,
    // nothing is ready, and the next round looks again.
    unsafe { libc::poll(files.as_mut_ptr(), files.len() as _, millis) };
}

pub fn run() -> Result<(), String> {
    // SAFETY: This only asks.
    if unsafe { libc::geteuid() } != 0 {
        return Err("only the system starts this".into());
    }
    if UnixStream::connect(SOCKET).is_ok() {
        return Err("it runs already".into());
    }
    let failed = |err: io::Error| format!("{SOCKET}: {}", describe(&err));
    let _ = fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET).map_err(failed)?;
    listener.set_nonblocking(true).map_err(failed)?;
    // Everybody can ask, and who it is decides what is allowed.
    let everybody = std::os::unix::fs::PermissionsExt::from_mode(0o666);
    fs::set_permissions(SOCKET, everybody).map_err(failed)?;
    let signals = listen_to_signals().map_err(|err| format!("signals: {}", describe(&err)))?;
    let mut manager = Manager {
        journal: Journal::new(),
        services: BTreeMap::new(),
        timers: BTreeMap::new(),
        outputs: Vec::new(),
        clients: Vec::new(),
        remains: Vec::new(),
        clock: Clock::default(),
        boot: timer::boot(),
        is_last: false,
    };
    manager.start_all();
    manager.run(&listener, signals);
    manager.end_remains();
    manager.journal.flush();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager(units: &[(&str, &[&str], &[&str], Step)]) -> Manager {
        let list = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
        let services = units.iter().map(|(name, after, before, step)| {
            let unit = Unit {
                name: (*name).to_owned(),
                after: list(after),
                before: list(before),
                ..Unit::default()
            };
            let service = Service {
                unit: Rc::new(unit),
                step: *step,
                is_leaving: *step == Step::Leaving,
                ..Service::default()
            };
            ((*name).to_owned(), service)
        });
        Manager {
            journal: Journal::new(),
            services: services.collect(),
            timers: BTreeMap::new(),
            outputs: Vec::new(),
            clients: Vec::new(),
            remains: Vec::new(),
            clock: Clock::default(),
            boot: Instant::now(),
            is_last: false,
        }
    }

    fn ready(manager: &Manager, step: Step) -> Vec<&str> {
        let names = manager.services.keys().map(String::as_str);
        names
            .filter(|name| manager.services[*name].step == step)
            .filter(|name| !manager.has_to_wait(name, step))
            .collect()
    }

    #[test]
    fn the_order_follows_the_wishes() {
        let units = |step| {
            manager(&[
                ("a", &["b"], &[], step),
                ("b", &["none"], &["c"], step),
                ("c", &[], &[], step),
                ("d", &[], &[], step),
            ])
        };
        let mut starting = units(Step::Waiting);
        assert_eq!(ready(&starting, Step::Waiting), ["b", "d"]);
        starting.go("b", Step::Before(0));
        assert_eq!(ready(&starting, Step::Waiting), ["d"]);
        starting.go("b", Step::Running);
        assert_eq!(ready(&starting, Step::Waiting), ["a", "c", "d"]);
        let mut again = units(Step::Waiting);
        again.go("b", Step::Ending);
        assert_eq!(ready(&again, Step::Waiting), ["a", "c", "d"]);
        again.services.get_mut("b").unwrap().again = true;
        assert_eq!(ready(&again, Step::Waiting), ["d"]);
        // The end is the other way round.
        let mut leaving = units(Step::Leaving);
        assert_eq!(ready(&leaving, Step::Leaving), ["a", "c", "d"]);
        leaving.go("a", Step::Idle);
        leaving.go("c", Step::Idle);
        assert_eq!(ready(&leaving, Step::Leaving), ["b", "d"]);
    }

    #[test]
    fn circles_are_cut() {
        let circle = manager(&[
            ("a", &["b"], &[], Step::Waiting),
            ("b", &["c"], &[], Step::Waiting),
            ("c", &["a"], &[], Step::Waiting),
            ("d", &["a"], &[], Step::Waiting),
        ]);
        assert_eq!(ready(&circle, Step::Waiting), ["a", "b", "c"]);
    }
}
