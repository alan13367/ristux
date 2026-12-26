//! Runs commands.

use std::{
    io,
    net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket},
    os::{fd::IntoRawFd, unix::fs::PermissionsExt},
    rc::Rc,
    time::Instant,
};

use ristux_programs::{path, regex};

use crate::{
    builtins::{self, Item},
    jobs::{DEBUG, ERR, RETURN},
    parse::Error,
    print,
    state::{Call, Extra, Flow, Key, Run, Setting, Shell, c_string, last_error, show, write_to},
    syntax::{
        AndOr, Argument, AssignedValue, Assignment, CaseEnd, CaseItem, Command, Descriptor, Kind,
        Pipeline, Redirect, RedirectKind, Simple, Test, TestOperator, TimeFormat, Word,
    },
    variables::{self, Map, Value},
};

/// Files that were replaced, with a copy of what they were before.
#[derive(Default)]
pub struct Saved(Vec<(i32, Option<i32>)>);

/// Where a command was found.
pub enum Found {
    Function(Rc<Command>, Rc<str>),
    Builtin(builtins::Builtin),
    File(Vec<u8>),
    Nothing,
}

/// What `/dev/tcp/HOST/PORT` and `/dev/udp/HOST/PORT` stand for in redirections.
struct Connection {
    is_udp: bool,
    host: String,
    port: String,
}

impl Connection {
    fn parse(name: &str) -> Option<Self> {
        let (kind, rest) = name.strip_prefix("/dev/")?.split_once('/')?;
        let (host, port) = rest.split_once('/')?;
        Some(Self {
            is_udp: match kind {
                "tcp" => false,
                "udp" => true,
                _ => return None,
            },
            host: host.to_owned(),
            port: port.to_owned(),
        })
    }

    /// Prints the first of the two messages for a problem, and gives the second one.
    fn open(&self, shell: &Shell) -> Result<i32, String> {
        let kind = if self.is_udp { "udp" } else { "tcp" };
        let invalid = |text: String| {
            shell.complain(&text);
            "Invalid argument".to_owned()
        };
        // Like bash, which only takes the lower part of large numbers.
        let port = match self.port.parse::<u32>() {
            Ok(port) => port as u16,
            Err(_) => ristux_programs::port_of(&self.port, kind).ok_or_else(|| {
                let port = &self.port;
                invalid(format!("{port}: Servname not supported for ai_socktype"))
            })?,
        };
        if self.host.is_empty() {
            return Err(invalid(": No address associated with hostname".into()));
        }
        let addresses: Vec<_> = (&*self.host, port)
            .to_socket_addrs()
            .map_err(|_| invalid(format!("{}: Name or service not known", self.host)))?
            .collect();
        let connected = match self.is_udp {
            true => {
                let connect = |to: &SocketAddr| {
                    let own = if to.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
                    let socket = UdpSocket::bind(own)?;
                    socket.connect(to)?;
                    Ok(socket.into_raw_fd())
                };
                let none = Err(io::ErrorKind::NotFound.into());
                let addresses = addresses.iter();
                addresses.fold(none, |last, to| last.or_else(|_| connect(to)))
            }
            false => TcpStream::connect(&*addresses).map(IntoRawFd::into_raw_fd),
        };
        connected.map_err(|err| {
            let text = ristux_programs::describe(&err);
            write_to(2, format!("bash: connect: {text}\n").as_bytes());
            text
        })
    }
}

/// Commands that run others, whose problems are not those of the command itself.
fn runs_commands(name: &[u8]) -> bool {
    matches!(name, b"eval" | b"." | b"source" | b"exec")
}

fn is_directory(name: &[u8]) -> bool {
    std::fs::metadata(path(name)).is_ok_and(|meta| meta.is_dir())
}

fn can_run(name: &[u8]) -> bool {
    std::fs::metadata(path(name))
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

impl Shell {
    /// Runs a text, line by line. `from` says where it came from, for errors.
    pub fn run_text(&mut self, text: &[u8], from: &str) -> Run {
        let line = if matches!(from, "eval" | "trap") {
            self.line
        } else {
            1
        };
        self.run_lines(text, line, from)
    }

    pub fn run_lines(&mut self, text: &[u8], line: u32, from: &str) -> Run {
        let mut parser = self.parser(text.to_vec(), line);
        self.status = match from {
            "eval" => 0,
            _ => self.status,
        };
        loop {
            self.set_up(&mut parser);
            if self.is(Setting::Verbose) {
                let start = parser.place();
                let end = text[start.min(text.len())..]
                    .iter()
                    .position(|byte| *byte == b'\n');
                let end = end.map_or(text.len(), |end| start + end + 1);
                write_to(2, text.get(start..end).unwrap_or_default());
            }
            let list = match parser.next() {
                Ok(Some(list)) => list,
                Ok(None) => return Ok(self.status),
                Err(Error::Wrong(message) | Error::Incomplete(message)) => {
                    // What is missing would have been on the next line.
                    let is_cut = message.ends_with("end of file") && !text.ends_with(b"\n");
                    let line = parser.line() + u32::from(is_cut);
                    let name = self.place_name().into_owned();
                    let from = if matches!(from, "-c" | "eval") {
                        format!(" {from}:")
                    } else {
                        String::new()
                    };
                    write_to(
                        2,
                        format!("{name}:{from} line {line}: {message}\n").as_bytes(),
                    );
                    let start = text[..parser.place().min(text.len())]
                        .iter()
                        .rposition(|byte| *byte == b'\n');
                    let rest = &text[start.map_or(0, |start| start + 1)..];
                    let rest = rest.split(|byte| *byte == b'\n').next().unwrap_or_default();
                    if message.contains("near") {
                        write_to(
                            2,
                            format!("{name}:{from} line {line}: `{}'\n", show(rest)).as_bytes(),
                        );
                    }
                    self.status = 2;
                    // Whatever a script had to do after it could depend on it.
                    return match from.is_empty() && !self.is_interactive {
                        true if self.calls.is_empty() => Err(Flow::Exit(2)),
                        _ => Ok(2),
                    };
                }
            };
            if self.is(Setting::NoExec) && !self.is_interactive {
                continue;
            }
            // The last command can take the place of the shell.
            let is_last = from == "-c" && parser.is_at_end() && self.may_be_replaced();
            match self.run_list(&list, is_last) {
                Ok(status) => self.status = status,
                Err(Flow::Discard(status)) if self.subshells == 0 && from != "trap" => {
                    self.status = status;
                    self.conditions = 0;
                    if self.is(Setting::ErrExit) && !self.is_interactive {
                        return Err(Flow::Exit(status));
                    }
                    if self.is_interactive {
                        return Err(Flow::Discard(status));
                    }
                }
                Err(flow) => return Err(flow),
            }
        }
    }

    /// Whether nothing has to be done after the last command.
    fn may_be_replaced(&self) -> bool {
        self.traps
            .commands
            .values()
            .all(|command| command.is_empty())
            && self.jobs.all.is_empty()
    }

    pub fn run_list(&mut self, list: &[AndOr], is_last: bool) -> Run {
        let mut status = 0;
        for (index, and_or) in list.iter().enumerate() {
            let is_last = is_last && index + 1 == list.len();
            status = match and_or.in_background {
                true => self.run_in_background(and_or)?,
                false => self.run_and_or(and_or, is_last)?,
            };
            self.status = status;
        }
        Ok(status)
    }

    fn run_and_or(&mut self, and_or: &AndOr, is_last: bool) -> Run {
        if self.is(Setting::NoExec) && !self.is_interactive {
            return Ok(0);
        }
        let has_rest = !and_or.rest.is_empty();
        let mut status = self.run_part(&and_or.first, has_rest, is_last && !has_rest)?;
        for (index, (after_success, pipeline)) in and_or.rest.iter().enumerate() {
            if *after_success != (status == 0) {
                continue;
            }
            let is_end = index + 1 == and_or.rest.len();
            status = self.run_part(pipeline, !is_end, is_last && is_end)?;
        }
        Ok(status)
    }

    /// Runs a pipeline whose failure may be expected, and does what follows from one that is not.
    fn run_part(&mut self, pipeline: &Pipeline, is_condition: bool, is_last: bool) -> Run {
        let is_condition = is_condition || pipeline.is_negated;
        self.conditions += usize::from(is_condition);
        let result = self.run_pipeline(pipeline, is_last && !is_condition);
        self.conditions -= usize::from(is_condition && self.conditions > 0);
        let status = result?;
        self.status = status;
        self.run_pending()?;
        if status == 0 || is_condition || self.conditions > 0 {
            return Ok(status);
        }
        // Commands such as `{ ... }` have noticed failures inside already.
        let is_whole = pipeline.commands.len() > 1
            || pipeline.commands.iter().any(|command| {
                matches!(
                    command.kind,
                    Kind::Simple(_) | Kind::Subshell(_) | Kind::Arithmetic(_) | Kind::Test(_)
                )
            });
        if is_whole {
            if self.calls.iter().all(|call| !call.is_function) || self.is(Setting::ErrTrace) {
                self.run_event(ERR)?;
            }
            if self.is(Setting::ErrExit) {
                return Err(Flow::Exit(status));
            }
        }
        Ok(status)
    }

    fn run_pipeline(&mut self, pipeline: &Pipeline, is_last: bool) -> Run {
        let started = pipeline
            .time
            .map(|format| (format, Instant::now(), cpu_times()));
        let is_last = is_last && started.is_none();
        let result = match pipeline.commands.as_slice() {
            [] => Ok(0),
            [command] => {
                let result = self.run_command(command, is_last);
                if let Ok(status) = result
                    && matches!(
                        command.kind,
                        Kind::Simple(_) | Kind::Subshell(_) | Kind::Arithmetic(_) | Kind::Test(_)
                    )
                {
                    self.pipe_status = vec![status];
                }
                result
            }
            commands => self.run_connected(commands),
        };
        if let Some((format, start, before)) = started {
            self.print_times(format, start.elapsed().as_secs_f64(), before);
        }
        let status = result?;
        Ok(if pipeline.is_negated {
            i32::from(status == 0)
        } else {
            status
        })
    }

    fn print_times(&mut self, format: TimeFormat, real: f64, before: (f64, f64)) {
        let after = cpu_times();
        let (user, system) = (after.0 - before.0, after.1 - before.1);
        let format = match format {
            TimeFormat::Posix => b"real %2R\nuser %2U\nsys %2S".to_vec(),
            TimeFormat::Usual => match self.variables.text("TIMEFORMAT") {
                Some(format) => format.to_vec(),
                None => b"\nreal\t%3lR\nuser\t%3lU\nsys\t%3lS".to_vec(),
            },
        };
        if format.is_empty() {
            return;
        }
        let mut text = String::new();
        let format = show(&format).into_owned();
        let mut chars = format.chars().peekable();
        while let Some(char) = chars.next() {
            if char != '%' {
                text.push(char);
                continue;
            }
            let digits = chars
                .next_if(char::is_ascii_digit)
                .and_then(|digit| digit.to_digit(10));
            let digits = digits.unwrap_or(3).min(6) as usize;
            let is_long = chars.next_if_eq(&'l').is_some();
            let value = match chars.next() {
                Some('R') => real,
                Some('U') => user,
                Some('S') => system,
                Some('P') => {
                    text += &format!(
                        "{:.2}",
                        if real > 0.0 {
                            (user + system) * 100.0 / real
                        } else {
                            0.0
                        }
                    );
                    continue;
                }
                other => {
                    text.extend(other);
                    continue;
                }
            };
            text += &match is_long {
                true => format!("{}m{:.digits$}s", (value / 60.0) as u64, value % 60.0),
                false => format!("{value:.digits$}"),
            };
        }
        text.push('\n');
        write_to(2, text.as_bytes());
    }

    /// Runs several commands at the same time, each one reading what the one before writes.
    fn run_connected(&mut self, commands: &[Command]) -> Run {
        let runs_last = self.has(Extra::LastPipe) && !self.jobs.has_control();
        let count = commands.len() - usize::from(runs_last);
        for command in &commands[..count] {
            if matches!(command.kind, Kind::Simple(_)) {
                self.line = command.line;
                self.debug_event(|| print::command(command, 0))?;
            }
        }
        let (ids, input) = self.start_connected(&commands[..count], !runs_last, false)?;
        let group = ids.first().copied().unwrap_or(0);
        let text = self.job_text(|| print::pipeline(commands));
        let mut own = None;
        if let (Some(input), Some(last)) = (input, commands.last()) {
            let mut saved = Saved::default();
            self.replace_file(&mut saved, 0, input);
            let result = self.run_command(last, false);
            self.restore(saved);
            own = Some(result);
        }
        let place = self.jobs.add(group, ids, text, false);
        let status = self.wait_for_job(place)?;
        if let Some(last) = commands.last() {
            self.line = last.line;
            if self.traps.wants_text() {
                self.command = print::command(last, 0).into_bytes().into();
            }
        }
        match own {
            None => Ok(status),
            Some(result) => {
                let last = result?;
                self.pipe_status.push(last);
                Ok(if last == 0 && self.is(Setting::PipeFail) {
                    status
                } else {
                    last
                })
            }
        }
    }

    /// Starts connected commands. Gives their processes, and what the last one writes if
    /// something else should read it.
    fn start_connected(
        &mut self,
        commands: &[Command],
        is_whole: bool,
        in_background: bool,
    ) -> Run<(Vec<i32>, Option<i32>)> {
        let mut ids: Vec<i32> = Vec::new();
        let mut input: Option<i32> = None;
        for (index, command) in commands.iter().enumerate() {
            let is_end = is_whole && index + 1 == commands.len();
            let next = if is_end { None } else { Some(self.pipe()?) };
            let group = ids.first().copied().unwrap_or(0);
            let id = self.start(Some(group), in_background, |shell| {
                // SAFETY: The files were opened for this.
                unsafe {
                    if let Some(input) = input {
                        libc::dup2(input, 0);
                        libc::close(input);
                    } else if in_background && !shell.is(Setting::Monitor) {
                        read_nothing();
                    }
                    if let Some((read, write)) = next {
                        libc::dup2(write, 1);
                        libc::close(write);
                        libc::close(read);
                    }
                }
                shell.traps.has_shown = !in_background && matches!(command.kind, Kind::Simple(_));
                shell.run_command(command, true)
            });
            // SAFETY: These copies belong to this process.
            unsafe {
                if let Some(input) = input {
                    libc::close(input);
                }
                if let Some((_, write)) = next {
                    libc::close(write);
                }
            }
            input = next.map(|(read, _)| read);
            ids.push(id?);
        }
        Ok((ids, input))
    }

    /// The text of a job. It takes time, and nobody else sees it.
    fn job_text(&self, text: impl FnOnce() -> String) -> Rc<str> {
        match self.is_interactive || self.jobs.has_control() {
            true => text().into(),
            false => "".into(),
        }
    }

    fn run_in_background(&mut self, and_or: &AndOr) -> Run {
        let text = print::and_or(and_or);
        let had_control = self.is(Setting::Monitor);
        let ids = match (and_or.rest.as_slice(), and_or.first.commands.as_slice()) {
            ([], commands @ [_, _, ..])
                if !and_or.first.is_negated && and_or.first.time.is_none() =>
            {
                self.start_connected(commands, true, true)?.0
            }
            _ => {
                let id = self.start(Some(0), true, |shell| {
                    if !had_control {
                        read_nothing();
                    }
                    shell.run_and_or(and_or, true)
                })?;
                vec![id]
            }
        };
        let last = ids.last().copied();
        let place = self
            .jobs
            .add(ids.first().copied().unwrap_or(0), ids, text.into(), true);
        self.jobs.last = last;
        if self.is_interactive {
            let number = self.jobs.all[place].number;
            write_to(2, format!("[{number}] {}\n", last.unwrap_or(0)).as_bytes());
        }
        self.pipe_status = vec![0];
        Ok(0)
    }

    /// Runs one command. If the flag is set, the process has nothing else to do.
    pub fn run_command(&mut self, command: &Command, is_last: bool) -> Run {
        self.line = command.line;
        // The text takes time, and only commands of `trap` ask for it.
        let has_text = matches!(
            command.kind,
            Kind::Simple(_) | Kind::Subshell(_) | Kind::Arithmetic(_) | Kind::Test(_)
        );
        if has_text && self.traps.wants_text() {
            self.command = print::command(command, 0).into_bytes().into();
        }
        if let Kind::Simple(simple) = &command.kind {
            let files = self.substitutions.len();
            let result = self.run_simple(simple, &command.redirects, is_last);
            self.close_substitutions(files);
            return result;
        }
        if command.redirects.is_empty() {
            return self.run_compound(command, is_last);
        }
        let files = self.substitutions.len();
        let mut saved = Saved::default();
        let result = match self.redirects(&command.redirects, &mut saved) {
            Ok(true) => self.run_compound(command, false),
            Ok(false) => Ok(1),
            Err(flow) => Err(flow),
        };
        self.restore(saved);
        self.close_substitutions(files);
        result
    }

    fn close_substitutions(&mut self, count: usize) {
        for file in self
            .substitutions
            .drain(count.min(self.substitutions.len())..)
        {
            // SAFETY: The file was opened for the command that has ended.
            unsafe { libc::close(file) };
        }
    }

    fn run_compound(&mut self, command: &Command, is_last: bool) -> Run {
        match &command.kind {
            Kind::Simple(_) => Ok(0),
            Kind::Group(list) => self.run_list(list, is_last),
            Kind::Subshell(list) => {
                if is_last && self.may_be_replaced() && self.subshells > 0 {
                    // Nobody would notice another process.
                    self.subshells += 1;
                    return self.run_list(list, true);
                }
                let id = self.start(Some(0), false, |shell| shell.run_list(list, true))?;
                let text = self.job_text(|| print::command(command, 0));
                let place = self.jobs.add(id, vec![id], text, false);
                self.wait_for_job(place)
            }
            Kind::If(branches, otherwise) => {
                for (condition, body) in branches {
                    if self.condition(condition)? == 0 {
                        return self.run_list(body, is_last);
                    }
                }
                match otherwise {
                    Some(body) => self.run_list(body, is_last),
                    None => Ok(0),
                }
            }
            Kind::Loop(condition, is_until, body) => {
                let mut status = 0;
                self.loops += 1;
                let result = loop {
                    let is_met = match self.condition(condition) {
                        Ok(status) => (status == 0) != *is_until,
                        Err(flow) => match self.end_of_turn(Err(flow)) {
                            Ok(Some(_)) => continue,
                            Ok(None) => break Ok(status),
                            Err(flow) => break Err(flow),
                        },
                    };
                    if !is_met {
                        break Ok(status);
                    }
                    let turn = self.run_list(body, false);
                    match self.end_of_turn(turn) {
                        Ok(Some(new)) => status = new,
                        Ok(None) => break Ok(0),
                        Err(flow) => break Err(flow),
                    }
                };
                self.loops -= 1;
                result
            }
            Kind::For(name, words, body) => {
                let values = match words {
                    Some(words) => {
                        let mut values = Vec::new();
                        for word in words {
                            self.add_fields(word, &mut values)?;
                        }
                        values
                    }
                    None => self.arguments.clone(),
                };
                let mut status = 0;
                self.loops += 1;
                let mut result = Ok(());
                for value in values {
                    self.line = command.line;
                    self.debug_event(|| print::head(command))?;
                    if self.is(Setting::XTrace) {
                        let words = words
                            .iter()
                            .flatten()
                            .map(|word| show(&word.source))
                            .collect::<Vec<_>>();
                        let words = if words.is_empty() {
                            String::from("\"$@\"")
                        } else {
                            words.join(" ")
                        };
                        self.trace(format!("for {name} in {words}").as_bytes());
                    }
                    if let Err(flow) = self.set_text(name, &value) {
                        result = Err(flow);
                        break;
                    }
                    let turn = self.run_list(body, false);
                    match self.end_of_turn(turn) {
                        Ok(Some(new)) => status = new,
                        Ok(None) => {
                            status = 0;
                            break;
                        }
                        Err(flow) => {
                            result = Err(flow);
                            break;
                        }
                    }
                }
                self.loops -= 1;
                result.map(|()| status)
            }
            Kind::ForArithmetic(parts, body) => {
                let [start, condition, step] = &**parts;
                self.debug_event(|| format!("(({}))", show(&start.source)))?;
                self.traced_number(start)?;
                let mut status = 0;
                self.loops += 1;
                let result = loop {
                    self.line = command.line;
                    let is_blank = condition.source.trim_ascii().is_empty();
                    self.debug_event(|| format!("(({}))", show(&condition.source)))?;
                    match self.traced_number(condition) {
                        Ok(0) if !is_blank => break Ok(status),
                        Ok(_) => {}
                        Err(flow) => break Err(flow),
                    }
                    let turn = self.run_list(body, false);
                    match self.end_of_turn(turn) {
                        Ok(Some(new)) => status = new,
                        Ok(None) => break Ok(0),
                        Err(flow) => break Err(flow),
                    }
                    self.debug_event(|| format!("(({}))", show(&step.source)))?;
                    if let Err(flow) = self.traced_number(step) {
                        break Err(flow);
                    }
                };
                self.loops -= 1;
                result
            }
            Kind::Select(name, words, body) => self.select(name, words.as_deref(), body),
            Kind::Case(word, items) => {
                self.debug_event(|| print::head(command))?;
                self.case(word, items, is_last)
            }
            Kind::Arithmetic(expression) => {
                self.run_event(DEBUG)?;
                let value = match self.traced_number(expression) {
                    Err(Flow::Discard(_)) => return Ok(1),
                    value => value?,
                };
                Ok(i32::from(value == 0))
            }
            Kind::Test(test) => {
                self.run_event(DEBUG)?;
                match self.test(test) {
                    Ok(is_met) => Ok(i32::from(!is_met)),
                    Err(Flow::Discard(status)) => Ok(status),
                    Err(flow) => Err(flow),
                }
            }
            Kind::Function(name, body) => {
                let source = Rc::clone(&self.source);
                self.functions
                    .insert(Rc::clone(name), (Rc::clone(body), source));
                Ok(0)
            }
            Kind::Coprocess(name, body) => self.coprocess(name, body),
        }
    }

    /// Runs the commands for `DEBUG` before a part of a command with this text.
    fn debug_event(&mut self, text: impl FnOnce() -> String) -> Run<()> {
        if self.traps.commands.contains_key(&DEBUG) {
            if self.traps.wants_text() {
                self.command = text().into_bytes().into();
            }
            self.run_event(DEBUG)?;
        }
        Ok(())
    }

    fn traced_number(&mut self, expression: &Word) -> Run<i64> {
        if self.is(Setting::XTrace) {
            self.trace(format!("(( {} ))", show(&expression.source).trim()).as_bytes());
        }
        self.number(expression)
    }

    /// Runs commands whose failure is expected.
    fn condition(&mut self, list: &[AndOr]) -> Run {
        self.conditions += 1;
        let result = self.run_list(list, false);
        self.conditions = self.conditions.saturating_sub(1);
        result
    }

    /// Decides after each turn of a loop: goes on with a status, or ends with nothing.
    fn end_of_turn(&mut self, result: Run) -> Run<Option<i32>> {
        match result {
            Ok(status) => Ok(Some(status)),
            Err(Flow::Break(1)) => {
                self.status = 0;
                Ok(None)
            }
            Err(Flow::Continue(1)) => Ok(Some(0)),
            Err(Flow::Break(count)) => Err(Flow::Break(count - 1)),
            Err(Flow::Continue(count)) => Err(Flow::Continue(count - 1)),
            Err(flow) => Err(flow),
        }
    }

    fn select(&mut self, name: &str, words: Option<&[Word]>, body: &[AndOr]) -> Run {
        let values = match words {
            Some(words) => {
                let mut values = Vec::new();
                for word in words {
                    self.add_fields(word, &mut values)?;
                }
                values
            }
            None => self.arguments.clone(),
        };
        if values.is_empty() {
            return Ok(0);
        }
        let mut menu = String::new();
        let width = values.len().to_string().len();
        for (index, value) in values.iter().enumerate() {
            menu += &format!("{:width$}) {}\n", index + 1, show(value));
        }
        write_to(2, menu.as_bytes());
        self.loops += 1;
        let result = loop {
            let prompt = self.variables.text("PS3").unwrap_or(b"#? ").to_vec();
            write_to(2, &prompt);
            let Some(line) = builtins::read_line(0) else {
                write_to(2, b"\n");
                break Ok(1);
            };
            if line.is_empty() {
                write_to(2, menu.as_bytes());
                continue;
            }
            let number = show(&line)
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|number| number.checked_sub(1));
            let value = number
                .and_then(|number| values.get(number))
                .cloned()
                .unwrap_or_default();
            let set = self
                .set_text("REPLY", &line)
                .and_then(|()| self.set_text(name, &value));
            if let Err(flow) = set {
                break Err(flow);
            }
            let turn = self.run_list(body, false);
            match self.end_of_turn(turn) {
                Ok(Some(_)) => {}
                Ok(None) => break Ok(0),
                Err(flow) => break Err(flow),
            }
        };
        self.loops -= 1;
        result
    }

    fn case(&mut self, word: &Word, items: &[CaseItem], is_last: bool) -> Run {
        let text = self.text(word)?;
        if self.is(Setting::XTrace) {
            self.trace(format!("case {} in", show(&word.source)).as_bytes());
        }
        let options = self.glob_options(self.has(Extra::ExtGlob));
        let mut status = 0;
        let mut falls_through = false;
        for item in items {
            let mut is_met = falls_through;
            for pattern in &item.patterns {
                if is_met {
                    break;
                }
                let pattern = self.pattern(pattern)?;
                is_met = ristux_programs::glob::matches(&pattern, &text, options);
            }
            if !is_met {
                continue;
            }
            status = self.run_list(&item.body, is_last && item.end == CaseEnd::Stop)?;
            match item.end {
                CaseEnd::Stop => return Ok(status),
                CaseEnd::FallThrough => falls_through = true,
                CaseEnd::Continue => falls_through = false,
            }
        }
        Ok(status)
    }

    fn coprocess(&mut self, name: &Rc<str>, body: &Command) -> Run {
        let (input, to_input) = self.pipe()?;
        let (from_output, output) = self.pipe()?;
        let id = self.start(Some(0), true, |shell| {
            // SAFETY: The files were opened for this.
            unsafe {
                libc::dup2(input, 0);
                libc::dup2(output, 1);
                for file in [input, output, to_input, from_output] {
                    libc::close(file);
                }
            }
            shell.run_command(body, true)
        })?;
        // SAFETY: These copies belong to this process.
        unsafe {
            libc::close(input);
            libc::close(output);
        }
        let text = print::command(body, 0);
        self.jobs
            .add(id, vec![id], format!("coproc {name} {text}").into(), true);
        self.jobs.last = Some(id);
        let files = [from_output, to_input].map(|file| file.to_string().into_bytes());
        self.set_list(name, files.to_vec())?;
        self.set_text(&format!("{name}_PID"), id.to_string().as_bytes())?;
        Ok(0)
    }

    pub fn test(&mut self, test: &Test) -> Run<bool> {
        Ok(match test {
            Test::Word(word) => !self.text(word)?.is_empty(),
            Test::Not(test) => !self.test(test)?,
            Test::And(left, right) => self.test(left)? && self.test(right)?,
            Test::Or(left, right) => self.test(left)? || self.test(right)?,
            Test::Unary(letter, word) => {
                let text = self.text(word)?;
                self.trace_test(&format!("-{}", char::from(*letter)), None, &text);
                self.test_unary(*letter, &text)?
            }
            Test::Binary(operator, left, right) => {
                let left = self.text(left)?;
                match operator {
                    TestOperator::Matches | TestOperator::MatchesNot => {
                        let pattern = self.pattern(right)?;
                        let is_wanted = *operator == TestOperator::Matches;
                        self.trace_test(if is_wanted { "==" } else { "!=" }, Some(&left), &pattern);
                        let options = self.glob_options(true);
                        let is_met = ristux_programs::glob::matches(&pattern, &left, options);
                        is_met == is_wanted
                    }
                    TestOperator::MatchesRegex => self.test_regex(&left, right)?,
                    TestOperator::Before => left < self.text(right)?,
                    TestOperator::After => left > self.text(right)?,
                    TestOperator::Other(name) => {
                        let right = self.text(right)?;
                        self.trace_test(name, Some(&left), &right);
                        if matches!(*name, "-nt" | "-ot" | "-ef") {
                            return Ok(builtins::compare_files(name, &left, &right));
                        }
                        let left = self.calculate_in("[[", &left)?;
                        let right = self.calculate_in("[[", &right)?;
                        builtins::compare_numbers(name, left, right)
                    }
                }
            }
        })
    }

    /// Calculates for a command, whose name is part of the error.
    fn calculate_in(&mut self, command: &str, text: &[u8]) -> Run<i64> {
        let result = crate::arithmetic::calculate(text, self, 0);
        result.map_err(|message| self.fail(&format!("{command}: {message}")))
    }

    fn trace_test(&mut self, operator: &str, left: Option<&[u8]>, right: &[u8]) {
        if self.is(Setting::XTrace) {
            let left = left
                .map(|left| [&trace_word(left), &b" "[..]].concat())
                .unwrap_or_default();
            let line = [
                b"[[ ",
                left.as_slice(),
                operator.as_bytes(),
                b" ",
                right,
                b" ]]",
            ]
            .concat();
            self.trace(&line);
        }
    }

    fn test_regex(&mut self, text: &[u8], pattern: &Word) -> Run<bool> {
        let pattern = self.regex(pattern)?;
        self.trace_test("=~", Some(text), &pattern);
        let options = regex::Options {
            syntax: regex::Syntax::Extended,
            ignore_case: self.has(Extra::NoCaseMatch),
            ..regex::Options::default()
        };
        // A wrong pattern gives 2, and says nothing.
        let regex = regex::Regex::new(&pattern, options).map_err(|_| Flow::Discard(2))?;
        let found = regex.captures_at(text, 0);
        let groups = found.as_ref().map_or_else(Vec::new, |groups| {
            let text = |group: &Option<(usize, usize)>| {
                group.map_or_else(Vec::new, |(start, end)| text[start..end].to_vec())
            };
            groups.iter().map(text).collect()
        });
        self.set_list("BASH_REMATCH", groups)?;
        Ok(found.is_some())
    }

    /// Writes a command before it runs, for `set -x`.
    fn trace(&mut self, text: &[u8]) {
        let prompt = self.variables.text("PS4").unwrap_or(b"+ ").to_vec();
        self.set(Setting::XTrace, false);
        let mut line = self.prompt(&prompt).unwrap_or(prompt);
        self.set(Setting::XTrace, true);
        // The first character shows how deep the commands are.
        if let Some(first) = line.first().copied() {
            line.splice(..0, vec![first; self.subshells]);
        }
        line.extend(text);
        line.push(b'\n');
        let file = self.variables.text("BASH_XTRACEFD");
        let file = file.and_then(|text| show(text).parse().ok()).unwrap_or(2);
        write_to(file, &line);
    }

    /// Finds what a command name stands for.
    pub fn find_command(&mut self, name: &[u8], with_functions: bool) -> Found {
        if with_functions
            && let Ok(text) = std::str::from_utf8(name)
            && let Some((body, source)) = self.functions.get(text)
        {
            return Found::Function(Rc::clone(body), Rc::clone(source));
        }
        if let Some(builtin) = builtins::find(name) {
            return Found::Builtin(builtin);
        }
        match self.find_file(name) {
            Some(file) => Found::File(file),
            None => Found::Nothing,
        }
    }

    /// Finds the file of a command, and remembers it.
    pub fn find_file(&mut self, name: &[u8]) -> Option<Vec<u8>> {
        if name.contains(&b'/') {
            return Some(name.to_vec());
        }
        let search = self.variables.text("PATH").unwrap_or_default().to_vec();
        if self.searched != search {
            self.found.clear();
            self.searched = search;
        }
        if let Some((file, uses)) = self.found.get_mut(name) {
            if can_run(file) {
                *uses += 1;
                return Some(file.clone());
            }
            self.found.remove(name);
        }
        let file = self.files_named(name).into_iter().next()?;
        if self.is(Setting::HashAll) && file.starts_with(b"/") {
            self.found.insert(name.to_vec(), (file.clone(), 1));
        }
        Some(file)
    }

    /// All files with this name that `PATH` leads to.
    pub fn files_named(&self, name: &[u8]) -> Vec<Vec<u8>> {
        if name.is_empty() {
            return Vec::new();
        }
        let search = self.variables.text("PATH").unwrap_or_default();
        let candidates = search
            .split(|byte| *byte == b':')
            .map(|directory| match directory {
                b"" => [b"./", name].concat(),
                directory => [directory, b"/", name].concat(),
            });
        let (mut found, others): (Vec<_>, Vec<_>) = candidates
            .filter(|file| std::fs::metadata(path(file)).is_ok_and(|meta| meta.is_file()))
            .partition(|file| can_run(file));
        if found.is_empty() {
            // It is an error to run it, but a better one than that there is none.
            found.extend(others.into_iter().next());
        }
        found
    }

    fn run_simple(&mut self, simple: &Simple, redirects: &[Redirect], is_last: bool) -> Run {
        if !std::mem::take(&mut self.traps.has_shown) {
            self.run_event(DEBUG)?;
        }
        self.substituted = None;
        let mut words = Vec::new();
        let mut items = Vec::new();
        for argument in &simple.arguments {
            match argument {
                Argument::Word(word) => {
                    let start = words.len();
                    self.add_fields(word, &mut words)?;
                    items.extend(words[start..].iter().cloned().map(Item::Text));
                }
                Argument::Assignment(assignment) => {
                    words.push([assignment.name.as_bytes(), b"=..."].concat());
                    items.push(Item::Assignment(assignment));
                }
            }
        }

        // `$_` is the last word of the command before.
        self.variables
            .set_last(words.last().cloned().unwrap_or_default());
        if words.is_empty() {
            for assignment in &simple.assignments {
                self.run_assignment(assignment, true)?;
            }
            let mut saved = Saved::default();
            let is_ready = self.redirects(redirects, &mut saved);
            self.restore(saved);
            return Ok(if is_ready? {
                self.substituted.unwrap_or(0)
            } else {
                1
            });
        }
        // `command` and `builtin` only change how the next word is looked for.
        let mut with_functions = true;
        let mut only_builtins = false;
        let mut skipped = 0;
        loop {
            let rest = &words[skipped..];
            match rest {
                [name, next, ..] if name == b"command" && !next.starts_with(b"-") => {}
                [name, next, _, ..] if name == b"command" && next == b"--" => skipped += 1,
                [name, next, ..] if name == b"builtin" && !next.starts_with(b"-") => {
                    only_builtins = true
                }
                _ => break,
            }
            if with_functions && self.functions.contains_key(&*show(&rest[0])) {
                break;
            }
            with_functions = false;
            skipped += 1;
        }
        let words = &words[skipped..];
        let items = &items[skipped..];
        let name = &words[0];
        if self.is(Setting::XTrace) {
            self.trace_simple(simple, items)?;
        }
        if name.is_empty() && !simple.arguments.is_empty() {
            self.complain(": command not found");
            return Ok(127);
        }
        // A new `PATH` for a command also says where it is.
        let is_path = |assignment: &&Assignment| &*assignment.name == "PATH";
        let new_path = match simple.assignments.iter().rfind(is_path) {
            Some(assignment) if !name.contains(&b'/') => match &assignment.value {
                AssignedValue::Text(word) => Some(self.text(word)?),
                _ => None,
            },
            _ => None,
        };
        let old_path = new_path.map(|new| {
            let path = self.variables.exact_mut("PATH");
            std::mem::replace(&mut path.value, Value::Text(new))
        });
        let found = match only_builtins {
            true => builtins::find(name).map_or(Found::Nothing, Found::Builtin),
            false => self.find_command(name, with_functions),
        };
        if let Some(old) = old_path {
            self.variables.exact_mut("PATH").value = old;
        }
        match found {
            Found::Function(body, source) => {
                let mut saved = Saved::default();
                let result = self.with_variables(&simple.assignments, |shell| {
                    if !shell.redirects(redirects, &mut saved)? {
                        return Ok(1);
                    }
                    shell.call(&show(name), &body, &source, words[1..].to_vec())
                });
                self.restore(saved);
                result
            }
            Found::Builtin(builtin) => {
                let mut saved = Saved::default();
                // `exec` without a command changes the files of the shell itself.
                let stays = name == b"exec" && words.len() == 1;
                let text = runs_commands(name).then(|| Rc::clone(&self.command));
                let result = self.with_variables(&simple.assignments, |shell| {
                    if !shell.redirects(redirects, &mut saved)? {
                        return Ok(1);
                    }
                    builtin(shell, words, items)
                });
                self.command = text.unwrap_or_else(|| Rc::clone(&self.command));
                match stays && result.is_ok() {
                    true => self.forget(saved),
                    false => self.restore(saved),
                }
                match result {
                    // Only commands inside of it can want that the whole line ends.
                    Err(Flow::Discard(status)) if status != 130 && !runs_commands(name) => {
                        Ok(status)
                    }
                    result => result,
                }
            }
            Found::File(file) => self.run_file(&file, words, simple, redirects, is_last),
            Found::Nothing if only_builtins => {
                self.complain(&format!("builtin: {}: not a shell builtin", show(name)));
                Ok(1)
            }
            Found::Nothing => {
                if let Some((body, source)) =
                    self.functions.get("command_not_found_handle").cloned()
                {
                    return self.call("command_not_found_handle", &body, &source, words.to_vec());
                }
                let mut saved = Saved::default();
                let is_ready = self.redirects(redirects, &mut saved);
                if let Ok(true) = is_ready {
                    self.complain(&format!("{}: command not found", show(name)));
                    if let Some(hint) = hint_for(name) {
                        write_to(2, format!("{hint}\n").as_bytes());
                    }
                }
                self.restore(saved);
                Ok(if is_ready? { 127 } else { 1 })
            }
        }
    }

    fn trace_simple(&mut self, simple: &Simple, items: &[Item]) -> Run<()> {
        for assignment in &simple.assignments {
            if let AssignedValue::Text(word) = &assignment.value {
                let value = self.text(word)?;
                self.trace(&[assignment.name.as_bytes(), b"=", &trace_word(&value)].concat());
            }
        }
        let mut text = Vec::new();
        for item in items {
            if !text.is_empty() {
                text.push(b' ');
            }
            match item {
                Item::Text(word) => text.extend(trace_word(word)),
                Item::Assignment(assignment) => text.extend(print::assignment(assignment).bytes()),
            }
        }
        self.trace(&text);
        Ok(())
    }

    /// Runs something with variables that exist only so long.
    fn with_variables(
        &mut self,
        assignments: &[Assignment],
        body: impl FnOnce(&mut Self) -> Run,
    ) -> Run {
        let mut old = Vec::new();
        for assignment in assignments {
            let name = self.variables.resolve(&assignment.name);
            old.push((Rc::clone(&name), self.variables.exact(&name).cloned()));
            if self
                .variables
                .exact(&name)
                .is_some_and(|old| old.is_readonly)
            {
                // This does not keep the command from running.
                self.complain(&format!("{name}: readonly variable"));
                old.pop();
                continue;
            }
            self.run_assignment(assignment, false)?;
            self.variables.exact_mut(&name).is_exported = true;
        }
        let result = body(self);
        if let Err(Flow::Exit(_)) = result {
            return result;
        }
        for (name, variable) in old.into_iter().rev() {
            match variable {
                Some(variable) => *self.variables.exact_mut(&name) = variable,
                None => self.variables.remove(&name),
            }
        }
        result
    }

    /// Calls a function.
    pub fn call(
        &mut self,
        name: &str,
        body: &Rc<Command>,
        source: &Rc<str>,
        arguments: Vec<Vec<u8>>,
    ) -> Run {
        let limit = self
            .variables
            .text("FUNCNEST")
            .and_then(|text| show(text).parse::<usize>().ok());
        let limit = limit.filter(|limit| *limit > 0).unwrap_or(usize::MAX);
        if self.calls.len() >= limit || !self.has_room() {
            let calls = self.calls.len();
            return Err(self.fail(&format!(
                "{name}: maximum function nesting level exceeded ({calls})"
            )));
        }
        let line = self.line;
        self.calls.push(Call {
            name: name.into(),
            line,
            source: Rc::clone(source),
            is_function: true,
        });
        let arguments = std::mem::replace(&mut self.arguments, arguments);
        let loops = std::mem::take(&mut self.loops);
        self.variables.enter_function();
        // These belong to the caller only.
        let mut hidden = Vec::new();
        if !self.is(Setting::FuncTrace) {
            for event in [DEBUG, RETURN] {
                hidden.extend(
                    self.traps
                        .commands
                        .remove(&event)
                        .map(|command| (event, command)),
                );
            }
        }
        let body = Rc::clone(body);
        self.line = body.line;
        let mut result = self
            .run_event(DEBUG)
            .and_then(|()| self.run_command(&body, false));
        if let Err(Flow::Exit(_)) = result {
            // What `trap` does at the end still finds everything as it was here.
            return result;
        }
        if let Err(Flow::Return(status)) = result {
            result = Ok(status);
        }
        if let Ok(status) = result {
            self.status = status;
            self.run_event(RETURN)?;
        }
        for (event, command) in hidden {
            self.traps.commands.entry(event).or_insert(command);
        }
        self.variables.leave_function();
        self.loops = loops;
        self.arguments = arguments;
        self.calls.pop();
        self.line = line;
        result
    }

    /// Runs another program.
    fn run_file(
        &mut self,
        file: &[u8],
        words: &[Vec<u8>],
        simple: &Simple,
        redirects: &[Redirect],
        is_last: bool,
    ) -> Run {
        let run = |shell: &mut Self| {
            for assignment in &simple.assignments {
                shell.run_assignment(assignment, false)?;
                let name = shell.variables.resolve(&assignment.name);
                shell.variables.exact_mut(&name).is_exported = true;
            }
            if !shell.redirects(redirects, &mut Saved::default())? {
                return Err(Flow::Exit(1));
            }
            Err(Flow::Exit(shell.replace_with(file, words)))
        };
        if is_last
            && self
                .traps
                .commands
                .get(&0)
                .is_none_or(|command| command.is_empty())
        {
            return run(self);
        }
        let id = self.start(Some(0), false, run)?;
        let text = self.job_text(|| print::simple(simple));
        let place = self.jobs.add(id, vec![id], text, false);
        self.wait_for_job(place)
    }

    /// Replaces the shell with another program. Comes back only if that does not work, with
    /// the status for the reason.
    pub fn replace_with(&mut self, file: &[u8], words: &[Vec<u8>]) -> i32 {
        let program = c_string(file);
        let arguments: Vec<_> = words.iter().map(|word| c_string(word)).collect();
        let underscore = [b"_=", file].concat();
        let exported = self
            .variables
            .exported()
            .filter(|entry| !entry.starts_with(b"_="));
        let functions = self.exported_functions.iter().filter_map(|name| {
            let (body, _) = self.functions.get(name)?;
            let code = print::command(body, 0);
            Some([b"BASH_FUNC_", name.as_bytes(), b"%%=() ", code.as_bytes()].concat())
        });
        let environment: Vec<_> = exported
            .chain(functions)
            .chain([underscore])
            .map(|entry| c_string(&entry))
            .collect();
        let list = |texts: &[std::ffi::CString]| {
            let mut list: Vec<_> = texts.iter().map(|text| text.as_ptr()).collect();
            list.push(std::ptr::null());
            list
        };
        // SAFETY: All texts end with a zero byte, and the lists with a null.
        unsafe {
            libc::execve(
                program.as_ptr(),
                list(&arguments).as_ptr(),
                list(&environment).as_ptr(),
            )
        };
        let err = io::Error::last_os_error();
        let name = show(file).into_owned();
        if is_directory(file) {
            self.complain(&format!("{name}: Is a directory"));
            return 126;
        }
        match err.raw_os_error() {
            Some(libc::ENOEXEC) => {
                let text = std::fs::read(path(file)).unwrap_or_default();
                let line = text.split(|byte| *byte == b'\n').next().unwrap_or_default();
                if line.contains(&0) {
                    self.complain(&format!(
                        "{name}: cannot execute binary file: Exec format error"
                    ));
                    return 126;
                }
                // A script that does not say who runs it is for this shell.
                let shell = self.text_of("BASH");
                let mut arguments = vec![c_string(&words[0]), c_string(file)];
                arguments.extend(words[1..].iter().map(|word| c_string(word)));
                let shell = c_string(&shell);
                // SAFETY: As above.
                unsafe {
                    libc::execve(
                        shell.as_ptr(),
                        list(&arguments).as_ptr(),
                        list(&environment).as_ptr(),
                    )
                };
                self.complain(&format!("{name}: {}", last_error()));
                126
            }
            Some(libc::ENOENT) if std::fs::metadata(path(file)).is_ok() => {
                self.complain(&format!("{name}: cannot execute: required file not found"));
                127
            }
            Some(libc::ENOENT) => {
                self.complain(&format!("{name}: No such file or directory"));
                127
            }
            _ => {
                self.complain(&format!("{name}: {}", ristux_programs::describe(&err)));
                126
            }
        }
    }

    /// Gives a variable a value, and shows that for `set -x` if the flag is set.
    pub fn run_assignment(&mut self, assignment: &Assignment, is_shown: bool) -> Run<()> {
        match &assignment.value {
            AssignedValue::Text(word) => {
                let value = self.text(word)?;
                if self.is(Setting::XTrace) && is_shown {
                    let sign: &[u8] = if assignment.appends { b"+=" } else { b"=" };
                    self.trace(&[assignment.name.as_bytes(), sign, &trace_word(&value)].concat());
                }
                let key = match &assignment.index {
                    Some(index) => {
                        let index = self.text(index)?;
                        let key = self.key(&assignment.name, &index);
                        Some(key.map_err(|message| self.fail(&message))?)
                    }
                    None => None,
                };
                let assigned =
                    self.assign(&assignment.name, key.as_ref(), value, assignment.appends);
                assigned.map_err(|message| self.fail(&message))
            }
            AssignedValue::Array(values) => {
                let is_map = matches!(
                    self.variables.get(&assignment.name).map(|old| &old.value),
                    Some(Value::Map(_))
                );
                self.assign_array(&assignment.name, values, assignment.appends, is_map)
            }
        }
    }

    /// Gives a variable the values of `(...)`.
    pub fn assign_array(
        &mut self,
        name: &str,
        values: &[(Option<(Word, bool)>, Word)],
        appends: bool,
        is_map: bool,
    ) -> Run<()> {
        // The values can use the old ones, so all are known before something changes.
        let mut entries: Vec<(Option<(Vec<u8>, bool)>, Vec<u8>)> = Vec::new();
        for (key, word) in values {
            match key {
                Some((key, adds)) => {
                    let key = self.text(key)?;
                    let value = self.text(word)?;
                    entries.push((Some((key, *adds)), value));
                }
                None => entries.extend(self.fields(word)?.into_iter().map(|value| (None, value))),
            }
        }
        let name = self.variables.resolve(name);
        let variable = self.variables.exact_mut(&name);
        if variable.is_readonly {
            return Err(self.fail(&format!("{name}: readonly variable")));
        }
        if !appends {
            variable.value = match is_map {
                true => Value::Map(Map::default()),
                false => Value::List(Default::default()),
            };
        }
        let mut next = match &mut variable.value {
            Value::List(list) => list.last_key_value().map_or(0, |(key, _)| key + 1),
            Value::Text(text) => {
                variable.value = Value::List([(0, std::mem::take(text))].into());
                1
            }
            Value::Unset => {
                variable.value = Value::List(Default::default());
                0
            }
            Value::Map(_) => 0,
        };
        let is_map = is_map || matches!(variable.value, Value::Map(_));
        let mut entries = entries.into_iter();
        while let Some((key, value)) = entries.next() {
            let (key, adds, value) = match (key, is_map) {
                (Some((key, adds)), true) => (Key::Text(key), adds, value),
                (Some((key, adds)), false) => {
                    let key = self
                        .key(&name, &key)
                        .map_err(|message| self.fail(&message))?;
                    (key, adds, value)
                }
                // Keys and values in turn.
                (None, true) => (
                    Key::Text(value),
                    false,
                    entries.next().map(|(_, value)| value).unwrap_or_default(),
                ),
                (None, false) => (Key::Number(next), false, value),
            };
            if let Key::Number(number) = &key {
                next = number.saturating_add(1);
            }
            self.assign(&name, Some(&key), value, adds)
                .map_err(|message| self.fail(&message))?;
        }
        Ok(())
    }

    /// Puts another file in the place of one, which `saved` remembers. The other is closed.
    fn replace_file(&self, saved: &mut Saved, file: i32, new: i32) {
        // SAFETY: The files belong to this process.
        unsafe {
            if !saved.0.iter().any(|(other, _)| *other == file) {
                let copy = libc::fcntl(file, libc::F_DUPFD_CLOEXEC, 100);
                saved.0.push((file, (copy >= 0).then_some(copy)));
            }
            if new != file {
                libc::dup2(new, file);
                libc::close(new);
            } else {
                libc::fcntl(file, libc::F_SETFD, 0);
            }
        }
    }

    fn restore(&self, saved: Saved) {
        for (file, copy) in saved.0.into_iter().rev() {
            // SAFETY: The copies were made by `replace_file`.
            unsafe {
                match copy {
                    Some(copy) => {
                        libc::dup2(copy, file);
                        libc::close(copy);
                    }
                    None => {
                        libc::close(file);
                    }
                }
            }
        }
    }

    /// Keeps the new files.
    fn forget(&self, saved: Saved) {
        for copy in saved.0.into_iter().filter_map(|(_, copy)| copy) {
            // SAFETY: The copies were made by `replace_file`.
            unsafe { libc::close(copy) };
        }
    }

    /// Opens files for a command, and gives whether that worked.
    fn redirects(&mut self, redirects: &[Redirect], saved: &mut Saved) -> Run<bool> {
        for redirect in redirects {
            match self.redirect(redirect, saved) {
                Ok(()) => {}
                Err(Flow::Discard(_)) => return Ok(false),
                Err(flow) => return Err(flow),
            }
        }
        Ok(true)
    }

    fn file_name(&mut self, word: &Word) -> Run<Vec<u8>> {
        let mut fields = self.fields(word)?;
        match (fields.len(), fields.pop()) {
            (1, Some(name)) => Ok(name),
            _ => Err(self.fail(&format!("{}: ambiguous redirect", show(&word.source)))),
        }
    }

    fn open(&mut self, name: &[u8], flags: i32) -> Run<i32> {
        let opened = match Connection::parse(&show(name)) {
            Some(connection) => match connection.open(self) {
                Ok(opened) => opened,
                Err(problem) => return Err(self.fail(&format!("{}: {problem}", show(name)))),
            },
            None => {
                let file = c_string(name);
                // SAFETY: The name ends with a zero byte.
                let opened = unsafe { libc::open(file.as_ptr(), flags | libc::O_CLOEXEC, 0o666) };
                if opened < 0 {
                    return Err(self.fail(&format!("{}: {}", show(name), last_error())));
                }
                opened
            }
        };
        // Numbers that scripts use stay free.
        if opened < 10 {
            // SAFETY: The file was just opened.
            unsafe {
                let moved = libc::fcntl(opened, libc::F_DUPFD_CLOEXEC, 60);
                if moved >= 0 {
                    libc::close(opened);
                    return Ok(moved);
                }
            }
        }
        Ok(opened)
    }

    fn open_for_writing(&mut self, name: &[u8], replaces: bool) -> Run<i32> {
        let exists = std::fs::metadata(path(name)).is_ok_and(|meta| meta.is_file());
        if exists && !replaces && self.is(Setting::NoClobber) {
            return Err(self.fail(&format!("{}: cannot overwrite existing file", show(name))));
        }
        self.open(name, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC)
    }

    /// A file with this text.
    fn file_with(&mut self, text: &[u8]) -> Run<i32> {
        const MOST_IN_PIPE: usize = 4096;
        if text.len() <= MOST_IN_PIPE {
            let (read, write) = self.pipe()?;
            write_to(write, text);
            // SAFETY: The file was just opened.
            unsafe { libc::close(write) };
            return Ok(read);
        }
        let directory = self.variables.text("TMPDIR").unwrap_or(b"/tmp").to_vec();
        let mut name =
            c_string(&[&directory, &b"/sh-text-XXXXXX"[..]].concat()).into_bytes_with_nul();
        // SAFETY: The name is long enough, ends with a zero byte, and can be changed.
        let written = unsafe { libc::mkstemp(name.as_mut_ptr().cast()) };
        if written < 0 {
            return Err(self.fail(&format!(
                "cannot create temp file for here-document: {}",
                last_error()
            )));
        }
        write_to(written, text);
        name.pop();
        let read = self.open(&name, libc::O_RDONLY);
        // SAFETY: The file belongs to this process.
        unsafe { libc::close(written) };
        let _ = std::fs::remove_file(path(&name));
        read
    }

    fn redirect(&mut self, redirect: &Redirect, saved: &mut Saved) -> Run<()> {
        let (usual, new) = match &redirect.kind {
            RedirectKind::Read(word) => {
                let name = self.file_name(word)?;
                (0, self.open(&name, libc::O_RDONLY)?)
            }
            RedirectKind::ReadWrite(word) => {
                let name = self.file_name(word)?;
                (0, self.open(&name, libc::O_RDWR | libc::O_CREAT)?)
            }
            RedirectKind::Write(word) | RedirectKind::Replace(word) => {
                let name = self.file_name(word)?;
                (
                    1,
                    self.open_for_writing(
                        &name,
                        matches!(redirect.kind, RedirectKind::Replace(_)),
                    )?,
                )
            }
            RedirectKind::Append(word) => {
                let name = self.file_name(word)?;
                (
                    1,
                    self.open(&name, libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND)?,
                )
            }
            RedirectKind::Both(word, appends) => {
                let name = self.file_name(word)?;
                return self.redirect_both(&name, *appends, saved);
            }
            RedirectKind::Text(here) => {
                let text = match here.word.get() {
                    Some(word) => self.text(word)?,
                    None => Vec::new(),
                };
                (0, self.file_with(&text)?)
            }
            RedirectKind::Line(word) => {
                let mut text = self.text(word)?;
                text.push(b'\n');
                (0, self.file_with(&text)?)
            }
            RedirectKind::CopyInput(word) | RedirectKind::CopyOutput(word) => {
                let is_input = matches!(redirect.kind, RedirectKind::CopyInput(_));
                let usual = i32::from(!is_input);
                let name = self.file_name(word)?;
                let text = show(&name).into_owned();
                let (number, is_move) = match text.strip_suffix('-') {
                    Some(number) => (number, true),
                    None => (&*text, false),
                };
                if number.is_empty() && is_move {
                    return self.close_file(redirect, usual, saved);
                }
                let Ok(source) = number.parse::<i32>() else {
                    if !is_input && redirect.file.is_none() {
                        return self.redirect_both(&name, false, saved);
                    }
                    return Err(self.fail(&format!("{text}: ambiguous redirect")));
                };
                // SAFETY: This call has no conditions.
                let copy = unsafe { libc::fcntl(source, libc::F_DUPFD_CLOEXEC, 60) };
                if copy < 0 {
                    return Err(self.fail(&format!("{source}: Bad file descriptor")));
                }
                self.place(redirect, usual, copy, saved)?;
                if is_move {
                    self.close_number(source, saved);
                }
                return Ok(());
            }
        };
        self.place(redirect, usual, new, saved)
    }

    fn redirect_both(&mut self, name: &[u8], appends: bool, saved: &mut Saved) -> Run<()> {
        let new = match appends {
            true => self.open(name, libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND)?,
            false => self.open_for_writing(name, false)?,
        };
        self.replace_file(saved, 1, new);
        // SAFETY: This call has no conditions.
        let copy = unsafe { libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 60) };
        self.replace_file(saved, 2, copy);
        Ok(())
    }

    /// Gives a new file the number that the redirection wants.
    fn place(&mut self, redirect: &Redirect, usual: i32, new: i32, saved: &mut Saved) -> Run<()> {
        match &redirect.file {
            None => self.replace_file(saved, usual, new),
            Some(Descriptor::Number(number)) if *number >= 0 => {
                self.replace_file(saved, *number, new);
                // SAFETY: This call has no conditions.
                if unsafe { libc::fcntl(*number, libc::F_GETFD) } < 0 {
                    return Err(self.fail(&format!("{number}: Bad file descriptor")));
                }
            }
            Some(Descriptor::Number(_)) => return Err(self.fail("file descriptor out of range")),
            Some(Descriptor::Variable(name)) => {
                // SAFETY: The file was just opened.
                let chosen = unsafe {
                    let chosen = libc::fcntl(new, libc::F_DUPFD, 10);
                    libc::close(new);
                    chosen
                };
                self.assign_target(name.as_bytes(), chosen.to_string().into_bytes())?;
            }
        }
        Ok(())
    }

    fn close_number(&self, number: i32, saved: &mut Saved) {
        // SAFETY: The files belong to this process.
        unsafe {
            if !saved.0.iter().any(|(other, _)| *other == number) {
                let copy = libc::fcntl(number, libc::F_DUPFD_CLOEXEC, 100);
                saved.0.push((number, (copy >= 0).then_some(copy)));
            }
            libc::close(number);
        }
    }

    fn close_file(&mut self, redirect: &Redirect, usual: i32, saved: &mut Saved) -> Run<()> {
        match &redirect.file {
            None => self.close_number(usual, saved),
            Some(Descriptor::Number(number)) => self.close_number(*number, saved),
            Some(Descriptor::Variable(name)) => {
                let number = show(&self.target_text(name.as_bytes())?).parse::<i32>();
                let Ok(number) = number else {
                    return Err(self.fail(&format!("{name}: ambiguous redirect")));
                };
                // SAFETY: The script opened it, and closes it now.
                unsafe { libc::close(number) };
            }
        }
        Ok(())
    }
}

/// Commands in the background do not read what somebody types.
fn read_nothing() {
    // SAFETY: The name ends with a zero byte, and the file belongs to this process.
    unsafe {
        let file = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
        if file > 0 {
            libc::dup2(file, 0);
            libc::close(file);
        }
    }
}

/// The time on a CPU of the shell and its processes, for programs and for the system.
fn cpu_times() -> (f64, f64) {
    let mut total = (0.0, 0.0);
    for who in [libc::RUSAGE_SELF, libc::RUSAGE_CHILDREN] {
        // SAFETY: The structure is valid for the result.
        let usage = unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            libc::getrusage(who, &mut usage);
            usage
        };
        let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
        total.0 += seconds(usage.ru_utime);
        total.1 += seconds(usage.ru_stime);
    }
    total
}

fn trace_word(word: &[u8]) -> Vec<u8> {
    let is_plain =
        |byte: &u8| byte.is_ascii_alphanumeric() || b"%+-./:=@_,^".contains(byte) || *byte >= 128;
    match word {
        b"" => b"''".to_vec(),
        word if word.iter().all(is_plain) => word.to_vec(),
        word if word.iter().any(|byte| *byte < 32) => variables::quote(word),
        word => variables::single_quote(word),
    }
}

/// What to use instead of a command that this system does not have.
fn hint_for(name: &[u8]) -> Option<String> {
    let hints = std::fs::read_to_string("/usr/share/ristux/missing-commands").ok()?;
    let name = std::str::from_utf8(name).ok()?;
    let of_line = |line: &str| {
        let (names, hint) = line.split_once('\t')?;
        names
            .split(' ')
            .any(|other| other == name)
            .then(|| hint.to_owned())
    };
    hints.lines().find_map(of_line)
}
