//! Edits text as it passes through.

mod script;

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    os::{
        fd::AsFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::PathBuf,
    process::{Command as Process, ExitCode, Stdio},
    rc::Rc,
};

use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader, path,
    regex::{self, Regex, Syntax},
};
use script::{Action, Address, Case, Command, Part, RangeEnd, Script, Substitution};

const HELP: &str = "\
Usage: sed [OPTION]... {script-only-if-no-other-script} [input-file]...

  -n, --quiet, --silent      print lines only when a command says so
  -e, --expression=script    add the script to the commands
  -f, --file=script-file     add the contents of the file to the commands
  -E, -r, --regexp-extended  use extended regular expressions
  -i[SUFFIX], --in-place[=SUFFIX]
                             change files in place, and keep the old ones if
                             a SUFFIX is given
  -s, --separate             treat files as separate, not as one long text
  -l N, --line-length=N      where `l' breaks lines
  -u, --unbuffered           write after every line
  -z, --null-data            lines end with a zero byte, not a line end
      --follow-symlinks      with -i, change the files that links lead to
      --posix                leave out what only GNU sed has
      --sandbox              refuse the commands e, r, and w
      --help                 print this text
      --version              print the version

Commands: {...} = a b c d D e F g G h H i l n N p P q Q r R s t T w W x y z
";

const KNOWN: Known = Known {
    short: "bsnrzuEe:f:l:i::V:",
    long: &[
        ("binary", 'b'),
        ("regexp-extended", 'r'),
        ("in-place=?", 'i'),
        ("line-length=", 'l'),
        ("null-data", 'z'),
        ("zero-terminated", 'z'),
        ("quiet", 'n'),
        ("silent", 'n'),
        ("posix", 'p'),
        ("debug", 'd'),
        ("sandbox", 'S'),
        ("follow-symlinks", 'L'),
        ("separate", 's'),
        ("unbuffered", 'u'),
        ("expression=", 'e'),
        ("file=", 'f'),
        ("version", 'v'),
        ("help", 'h'),
    ],
    stops_early: false,
};

struct Config {
    is_quiet: bool,
    is_separate: bool,
    /// Whether files are changed in place, and what the old ones are called then.
    in_place: Option<Vec<u8>>,
    width: usize,
    /// What lines end with.
    end: u8,
    is_unbuffered: bool,
    is_posix: bool,
    follows_links: bool,
}

/// A place to write to, which knows whether the last line has no end yet.
struct Output {
    writer: Box<dyn Write>,
    needs_end: bool,
}

impl Output {
    fn new(writer: impl Write + 'static) -> Self {
        Self {
            writer: Box::new(BufWriter::new(writer)),
            needs_end: false,
        }
    }

    fn text(&mut self, text: &[u8], end: u8) -> io::Result<()> {
        if std::mem::take(&mut self.needs_end) {
            self.writer.write_all(&[end])?;
        }
        self.writer.write_all(text)
    }

    fn line(&mut self, line: &[u8], end: u8, has_end: bool) -> io::Result<()> {
        self.text(line, end)?;
        if has_end {
            self.writer.write_all(&[end])
        } else {
            self.needs_end = true;
            Ok(())
        }
    }
}

/// The lines of all files, always one ahead, to know the last one.
struct Input {
    files: std::vec::IntoIter<Vec<u8>>,
    current: Option<Box<dyn BufRead>>,
    name: Vec<u8>,
    ahead: Option<(Vec<u8>, bool)>,
    end: u8,
    /// The exit status after the errors so far.
    status: u8,
    is_unbuffered: bool,
    follows_links: bool,
}

/// What has to be printed at the end of the cycle.
enum Later {
    Text(Vec<u8>),
    File(Vec<u8>),
}

enum Flow {
    /// Prints the line if that is wanted, and goes on with the next one.
    Next,
    /// Goes on without printing.
    Skip,
    /// Runs the commands again without reading a line.
    Again,
    Quit(u8, bool),
}

/// The state of a range of lines, one for each command.
#[derive(Clone, Copy, PartialEq)]
enum Range {
    Before,
    /// Active up to a line, or until the pattern matches.
    Until(u64),
    UntilMatch,
    After,
}

struct Sed {
    config: Config,
    script: Rc<Script>,
    ranges: Vec<Range>,
    input: Input,
    output: Output,
    /// The files that commands write to. Without one, it is the standard output.
    files: Vec<Option<Output>>,
    readers: HashMap<Vec<u8>, Option<BufReader<File>>>,
    line: Vec<u8>,
    has_end: bool,
    hold: Vec<u8>,
    number: u64,
    is_replaced: bool,
    later: Vec<Later>,
    last_regex: Option<Rc<Regex>>,
}

fn failed(err: &io::Error) -> String {
    format!("couldn't write to output: {}", describe(err))
}

impl Input {
    fn read(&mut self) -> Option<(Vec<u8>, bool)> {
        let reader = self.current.as_mut()?;
        let mut line = Vec::new();
        match reader.read_until(self.end, &mut line) {
            Ok(0) => None,
            Ok(_) => {
                let has_end = line.last() == Some(&self.end);
                line.truncate(line.len() - usize::from(has_end));
                Some((line, has_end))
            }
            Err(err) => {
                self.complain(&format!("couldn't read {}", describe(&err)));
                None
            }
        }
    }

    fn complain(&mut self, message: &str) {
        eprintln!("sed: {message}");
        self.status = 4;
    }

    /// Opens the next file that can be read.
    fn open_next(&mut self) -> bool {
        for name in self.files.by_ref() {
            if name == b"-" {
                // Others may want to read what follows after the last line that is used.
                let size = if self.is_unbuffered { 1 } else { 1 << 16 };
                let Ok(input) = io::stdin().as_fd().try_clone_to_owned() else {
                    continue;
                };
                self.current = Some(Box::new(BufReader::with_capacity(size, File::from(input))));
                self.name = name;
                return true;
            }
            let place = path(&name);
            let mut name = name;
            if self.follows_links
                && let Ok(real) = fs::canonicalize(&place)
                && fs::symlink_metadata(&place).is_ok_and(|info| info.is_symlink())
            {
                let target = fs::read_link(&place).unwrap_or(real);
                let folder = place.parent().map(PathBuf::from).unwrap_or_default();
                name = folder.join(target).into_os_string().into_encoded_bytes();
            }
            let shown = String::from_utf8_lossy(&name).into_owned();
            match File::open(&place) {
                Ok(_) if place.is_dir() => {
                    eprintln!("sed: {shown}: Is a directory");
                    self.status = 4;
                }
                Ok(file) => {
                    self.current = Some(Box::new(BufReader::with_capacity(1 << 16, file)));
                    self.name = name;
                    return true;
                }
                Err(err) => {
                    eprintln!("sed: can't read {shown}: {}", describe(&err));
                    self.status = self.status.max(2);
                }
            }
        }
        self.current = None;
        false
    }

    /// Gives back what was read of the standard input beyond the line that ended the
    /// script, because others may want to read it.
    fn give_back(&mut self) {
        if self.name != b"-" {
            return;
        }
        let mut unread = match &self.ahead {
            Some((line, has_end)) => line.len() + usize::from(*has_end),
            None => 0,
        };
        if let Some(reader) = &mut self.current {
            unread += reader.fill_buf().map_or(0, <[u8]>::len);
        }
        if unread > 0 {
            // SAFETY: The call only moves the place where the input is read.
            unsafe { libc::lseek(0, -(unread as i64), libc::SEEK_CUR) };
        }
    }

    /// Makes sure that the next line is there, if there is one.
    fn look_ahead(&mut self, is_separate: bool) -> bool {
        while self.ahead.is_none() {
            self.ahead = self.read();
            if self.ahead.is_none() && (is_separate || !self.open_next()) {
                return false;
            }
        }
        true
    }
}

/// Changes the case of a text that is added, as `\U` and others say.
struct Cased {
    text: Vec<u8>,
    all: Case,
    next: Case,
}

impl Cased {
    fn set(&mut self, case: Case) {
        match case {
            Case::NextUpper | Case::NextLower => self.next = case,
            _ => (self.all, self.next) = (case, Case::Keep),
        }
    }

    fn add(&mut self, text: &[u8]) {
        if self.all == Case::Keep && self.next == Case::Keep || text.is_empty() {
            self.text.extend(text);
            return;
        }
        for part in text.utf8_chunks() {
            for char in part.valid().chars() {
                let case = match std::mem::replace(&mut self.next, Case::Keep) {
                    Case::Keep => self.all,
                    next => next,
                };
                let mut buffer = [0; 4];
                match case {
                    Case::Upper | Case::NextUpper => {
                        for char in char.to_uppercase() {
                            self.text.extend(char.encode_utf8(&mut buffer).as_bytes());
                        }
                    }
                    Case::Lower | Case::NextLower => {
                        for char in char.to_lowercase() {
                            self.text.extend(char.encode_utf8(&mut buffer).as_bytes());
                        }
                    }
                    Case::Keep => self.text.extend(char.encode_utf8(&mut buffer).as_bytes()),
                }
            }
            self.text.extend(part.invalid());
        }
    }
}

fn run_command(command: &[u8]) -> io::Result<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let output = Process::new("sh")
        .arg("-c")
        .arg(std::ffi::OsStr::from_bytes(command))
        .stderr(Stdio::inherit())
        .output()?;
    Ok(output.stdout)
}

impl Sed {
    /// The regular expression, or the last one that was used if it is empty.
    fn regex(&mut self, regex: Option<&Rc<Regex>>) -> Result<Rc<Regex>, String> {
        if let Some(regex) = regex {
            self.last_regex = Some(Rc::clone(regex));
        }
        self.last_regex
            .clone()
            .ok_or_else(|| String::from("no previous regular expression"))
    }

    fn matches(&mut self, regex: Option<&Rc<Regex>>) -> Result<bool, String> {
        Ok(self.regex(regex)?.is_match(&self.line))
    }

    fn is_last(&mut self) -> bool {
        !self.input.look_ahead(self.config.is_separate)
    }

    fn is_at(&mut self, address: &Address) -> Result<bool, String> {
        Ok(match address {
            Address::Line(line) => *line == self.number,
            Address::Step(first, 0) => *first == self.number,
            Address::Step(first, step) => {
                self.number >= *first && (self.number - first).is_multiple_of(*step)
            }
            Address::Last => self.is_last(),
            Address::Pattern(regex) => self.matches(regex.as_ref())?,
        })
    }

    fn is_selected(&mut self, index: usize, command: &Command) -> Result<bool, String> {
        let Some(start) = &command.start else {
            return Ok(true);
        };
        let Some(end) = &command.end else {
            return self.is_at(start);
        };
        let number = self.number;
        match self.ranges[index] {
            Range::Before => {
                let is_zero = matches!(start, Address::Line(0));
                if is_zero && number == 1 {
                    self.ranges[index] = Range::UntilMatch;
                    return self.is_selected(index, command);
                }
                if !self.is_at(start)? {
                    return Ok(false);
                }
            }
            Range::After if matches!(start, Address::Line(_)) => return Ok(false),
            Range::After => {
                if !self.is_at(start)? {
                    return Ok(false);
                }
            }
            Range::Until(last) => {
                if number >= last {
                    self.ranges[index] = Range::After;
                }
                // Without a line inside, the range was over before.
                return match end {
                    _ if number <= last => Ok(true),
                    _ => self.is_selected(index, command),
                };
            }
            Range::UntilMatch => {
                let is_end = match end {
                    RangeEnd::Pattern(regex) => self.matches(regex.as_ref())?,
                    _ => self.is_last(),
                };
                if is_end {
                    self.ranges[index] = Range::After;
                }
                return Ok(true);
            }
        }
        let last = match end {
            RangeEnd::Line(line) => *line,
            RangeEnd::Count(count) => number.saturating_add(*count),
            RangeEnd::Multiple(0) => number,
            RangeEnd::Multiple(step) => (number - number % step).saturating_add(*step),
            RangeEnd::Last | RangeEnd::Pattern(_) => {
                let is_end = matches!(end, RangeEnd::Last) && self.is_last();
                self.ranges[index] = if is_end {
                    Range::After
                } else {
                    Range::UntilMatch
                };
                return Ok(true);
            }
        };
        self.ranges[index] = if last > number {
            Range::Until(last)
        } else {
            Range::After
        };
        Ok(true)
    }

    fn output(&mut self, file: Option<usize>) -> &mut Output {
        match file.and_then(|file| self.files[file].as_mut()) {
            Some(output) => output,
            None => &mut self.output,
        }
    }

    fn print(&mut self) -> io::Result<()> {
        self.output.line(&self.line, self.config.end, self.has_end)
    }

    /// Prints what commands such as `a` left for the end.
    fn finish_cycle(&mut self) -> io::Result<()> {
        for later in std::mem::take(&mut self.later) {
            match later {
                Later::Text(text) => self.output.text(&text, self.config.end)?,
                Later::File(name) => {
                    let mut text = Vec::new();
                    let result = match name.as_slice() {
                        b"/dev/stdin" => io::stdin().read_to_end(&mut text),
                        _ => {
                            File::open(path(&name)).and_then(|mut file| file.read_to_end(&mut text))
                        }
                    };
                    if result.is_ok() {
                        self.output.text(&text, self.config.end)?;
                    }
                }
            }
        }
        if self.config.is_unbuffered {
            self.output.writer.flush()?;
        }
        Ok(())
    }

    fn next_line(&mut self) -> bool {
        if !self.input.look_ahead(self.config.is_separate) {
            return false;
        }
        let Some((line, has_end)) = self.input.ahead.take() else {
            return false;
        };
        self.line = line;
        self.has_end = has_end;
        self.number += 1;
        true
    }

    fn list(&mut self, width: Option<usize>) -> io::Result<()> {
        let width = match width.unwrap_or(self.config.width) {
            0 => usize::MAX,
            1 if width.is_none() => usize::MAX,
            1 => 1,
            width => width - 1,
        };
        let mut text = Vec::new();
        let mut column = 0;
        for byte in &self.line {
            let shown = match byte {
                b'\\' => String::from("\\\\"),
                7 => String::from("\\a"),
                8 => String::from("\\b"),
                12 => String::from("\\f"),
                b'\n' => String::from("\\n"),
                b'\r' => String::from("\\r"),
                b'\t' => String::from("\\t"),
                11 => String::from("\\v"),
                b' '..=b'~' => String::from(char::from(*byte)),
                _ => format!("\\{byte:03o}"),
            };
            if column + shown.len() > width && (column > 0 || width == 1) {
                text.extend(b"\\\n");
                column = 0;
            }
            column += shown.len();
            text.extend(shown.as_bytes());
        }
        text.extend(b"$\n");
        self.output.text(&text, self.config.end)
    }

    fn substitute(&mut self, command: &Substitution) -> Result<(), String> {
        let regex = self.regex(command.regex.as_ref())?;
        let mut new = Cased {
            text: Vec::new(),
            all: Case::Keep,
            next: Case::Keep,
        };
        let mut done = 0;
        let mut is_changed = false;
        for (index, groups) in regex.matches(&self.line).enumerate() {
            let Some(Some((start, end))) = groups.first().copied() else {
                break;
            };
            if index + 1 < command.number {
                continue;
            }
            new.text.extend(&self.line[done..start]);
            new.set(Case::Keep);
            for part in &command.parts {
                match part {
                    Part::Text(text) => new.add(text),
                    Part::Case(case) => new.set(*case),
                    Part::Group(group) => {
                        if let Some(Some((start, end))) = groups.get(*group) {
                            new.add(&self.line[*start..*end]);
                        }
                    }
                }
            }
            done = end;
            is_changed = true;
            if !command.all {
                break;
            }
        }
        if !is_changed {
            return Ok(());
        }
        new.text.extend(&self.line[done..]);
        self.line = new.text;
        self.is_replaced = true;
        if command.runs {
            let output = run_command(&self.line).map_err(|err| describe(&err))?;
            self.line = output;
            if self.line.last() == Some(&self.config.end) {
                self.line.pop();
            }
        }
        if command.prints {
            self.print().map_err(|err| failed(&err))?;
        }
        if command.file.is_some() {
            self.write_line(command.file, self.line.len())
                .map_err(|err| failed(&err))?;
        }
        Ok(())
    }

    /// Writes the first bytes of the line to a file, so that others can read it at once.
    fn write_line(&mut self, file: Option<usize>, len: usize) -> io::Result<()> {
        let line = std::mem::take(&mut self.line);
        let has_end = self.has_end || len < line.len();
        let end = self.config.end;
        let output = self.output(file);
        let result = output
            .line(&line[..len], end, has_end)
            .and_then(|()| output.writer.flush());
        self.line = line;
        result
    }

    fn first_line_len(&self) -> Option<usize> {
        self.line.iter().position(|byte| *byte == self.config.end)
    }

    fn run_commands(&mut self) -> Result<Flow, String> {
        let script = Rc::clone(&self.script);
        let commands = &script.commands;
        let end = self.config.end;
        let error = |err: io::Error| failed(&err);
        let mut at = 0;
        while let Some(command) = commands.get(at) {
            let index = at;
            at += 1;
            if self.is_selected(index, command)? == command.is_negated {
                if let Action::Block(end) = command.action {
                    at = end;
                }
                continue;
            }
            match &command.action {
                Action::Block(_) | Action::Nothing => {}
                Action::PrintLineNumber => {
                    let number = format!("{}\n", self.number);
                    self.output.text(number.as_bytes(), end).map_err(error)?;
                }
                Action::Append(text) => self.later.push(Later::Text(text.clone())),
                Action::Insert(text) => self.output.text(text, end).map_err(error)?,
                Action::Change(text) => {
                    let is_inside =
                        matches!(self.ranges[index], Range::Until(_) | Range::UntilMatch);
                    if !is_inside || command.is_negated {
                        self.output.text(text, end).map_err(error)?;
                    }
                    return Ok(Flow::Skip);
                }
                Action::Branch(target) => at = *target,
                Action::BranchIfDone(target) => {
                    if std::mem::take(&mut self.is_replaced) {
                        at = *target;
                    }
                }
                Action::BranchIfNotDone(target) => {
                    if !std::mem::take(&mut self.is_replaced) {
                        at = *target;
                    }
                }
                Action::Delete => return Ok(Flow::Skip),
                Action::DeleteFirstLine => match self.first_line_len() {
                    Some(len) => {
                        self.line.drain(..=len);
                        return Ok(Flow::Again);
                    }
                    None => return Ok(Flow::Skip),
                },
                Action::Run(text) => {
                    self.output.writer.flush().map_err(error)?;
                    let command = if text.is_empty() { &self.line } else { text };
                    let output = run_command(command).map_err(|err| describe(&err))?;
                    if text.is_empty() {
                        self.line = output;
                        if self.line.last() == Some(&end) {
                            self.line.pop();
                        }
                    } else {
                        self.output.text(&output, end).map_err(error)?;
                    }
                }
                Action::PrintFileName => {
                    let name = self.input.name.clone();
                    self.output.line(&name, b'\n', true).map_err(error)?;
                }
                Action::CopyHold => self.line.clone_from(&self.hold),
                Action::AppendHold => {
                    self.line.push(end);
                    self.line.extend(&self.hold);
                }
                Action::KeepInHold => self.hold.clone_from(&self.line),
                Action::AppendToHold => {
                    self.hold.push(end);
                    self.hold.extend(&self.line);
                }
                Action::List(width) => self.list(*width).map_err(error)?,
                Action::Next => {
                    if self.is_last() {
                        return Ok(Flow::Quit(0, true));
                    }
                    if !self.config.is_quiet {
                        self.print().map_err(error)?;
                    }
                    self.finish_cycle().map_err(error)?;
                    self.next_line();
                }
                Action::AppendNext => {
                    if self.is_last() {
                        // Only GNU `sed` prints what it has so far.
                        return Ok(Flow::Quit(0, !self.config.is_posix));
                    }
                    self.finish_cycle().map_err(error)?;
                    let mut line = std::mem::take(&mut self.line);
                    line.push(end);
                    self.next_line();
                    line.append(&mut self.line);
                    self.line = line;
                }
                Action::Print => self.print().map_err(error)?,
                Action::PrintFirstLine => {
                    let len = self.first_line_len();
                    let line = &self.line[..len.unwrap_or(self.line.len())];
                    let has_end = len.is_some() || self.has_end;
                    self.output.line(line, end, has_end).map_err(error)?;
                }
                Action::Quit(status, prints) => return Ok(Flow::Quit(*status, *prints)),
                Action::ReadFile(name) => self.later.push(Later::File(name.clone())),
                Action::ReadLine(name) => {
                    let open = || File::open(path(name)).ok().map(BufReader::new);
                    let reader = self.readers.entry(name.clone()).or_insert_with(open);
                    let mut line = Vec::new();
                    let has_line = reader.as_mut().is_some_and(|reader| {
                        reader.read_until(end, &mut line).is_ok_and(|len| len > 0)
                    });
                    if has_line {
                        if line.last() != Some(&end) {
                            line.push(end);
                        }
                        self.later.push(Later::Text(line));
                    }
                }
                Action::Substitute(command) => self.substitute(command)?,
                Action::Write(file) => {
                    self.write_line(Some(*file), self.line.len())
                        .map_err(error)?;
                }
                Action::WriteFirstLine(file) => {
                    let len = self.first_line_len().unwrap_or(self.line.len());
                    self.write_line(Some(*file), len).map_err(error)?;
                }
                Action::Exchange => std::mem::swap(&mut self.line, &mut self.hold),
                Action::Translate(map) => {
                    let mut new = Vec::with_capacity(self.line.len());
                    let mut at = 0;
                    while at < self.line.len() {
                        let char = &self.line[at..at + regex::char_len(&self.line, at)];
                        new.extend(map.get(char).map_or(char, Vec::as_slice));
                        at += char.len();
                    }
                    self.line = new;
                }
                Action::Empty => self.line.clear(),
            }
        }
        Ok(Flow::Next)
    }

    /// Handles all lines. Gives the exit status if a command ended the program.
    fn run_lines(&mut self) -> Result<Option<u8>, String> {
        let mut is_again = false;
        while is_again || self.next_line() {
            if !is_again {
                self.is_replaced = false;
            }
            is_again = false;
            let flow = self.run_commands()?;
            let prints = matches!(flow, Flow::Next | Flow::Quit(_, true)) && !self.config.is_quiet;
            if prints {
                self.print().map_err(|err| failed(&err))?;
            }
            if !matches!(flow, Flow::Quit(_, false)) {
                self.finish_cycle().map_err(|err| failed(&err))?;
            }
            match flow {
                Flow::Next | Flow::Skip => {}
                Flow::Again => is_again = true,
                Flow::Quit(status, _) => {
                    self.input.give_back();
                    return Ok(Some(status));
                }
            }
        }
        Ok(None)
    }

    /// Writes the lines of the current file to a new one, which then takes its place.
    fn run_in_place(&mut self, suffix: &[u8]) -> Result<Option<u8>, String> {
        let name = self.input.name.clone();
        let place = path(&name);
        let shown = String::from_utf8_lossy(&name).into_owned();
        let info = fs::metadata(&place)
            .map_err(|err| format!("can't read {shown}: {}", describe(&err)))?;
        if !info.is_file() {
            self.input
                .complain(&format!("couldn't edit {shown}: not a regular file"));
            return Ok(None);
        }
        // Links stay, and what they lead to is changed only if they are followed.
        let folder = place.parent().map(PathBuf::from).unwrap_or_default();
        let new = folder.join(format!("sed{}", std::process::id()));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&new)
            .map_err(|err| {
                format!(
                    "couldn't open temporary file {}: {}",
                    new.display(),
                    describe(&err)
                )
            })?;
        let before = std::mem::replace(&mut self.output, Output::new(file));
        let result = self.run_lines();
        // After `q`, the rest of the file is gone, as with other versions.
        let rest = self.output.writer.flush();
        self.output = before;
        let replace = || -> io::Result<()> {
            rest?;
            fs::set_permissions(&new, info.permissions())?;
            let _ = std::os::unix::fs::chown(&new, Some(info.uid()), Some(info.gid()));
            if !suffix.is_empty() {
                let base = name.rsplit(|byte| *byte == b'/').next().unwrap_or(&name);
                let backup = if suffix.contains(&b'*') {
                    suffix
                        .split(|byte| *byte == b'*')
                        .collect::<Vec<_>>()
                        .join(base)
                } else {
                    [base, suffix].concat()
                };
                let backup = path(&backup);
                let is_path = backup.components().count() > 1;
                fs::rename(&place, if is_path { backup } else { folder.join(backup) })?;
            }
            fs::rename(&new, &place)
        };
        let status = match result {
            Ok(status) => status,
            Err(err) => {
                let _ = fs::remove_file(&new);
                return Err(err);
            }
        };
        replace().map_err(|err| {
            let _ = fs::remove_file(&new);
            format!("cannot rename {}: {}", new.display(), describe(&err))
        })?;
        Ok(status)
    }
}

fn usage(message: &str) -> String {
    format!("{message}\nUsage: sed [OPTION]... {{script-only-if-no-other-script}} [input-file]...")
}

fn run() -> Result<ExitCode, String> {
    let found = KNOWN.parse(args::all()).map_err(|err| usage(&err))?;
    let mut config = Config {
        is_quiet: false,
        is_separate: false,
        in_place: None,
        width: 70,
        end: b'\n',
        is_unbuffered: false,
        is_posix: std::env::var_os("POSIXLY_CORRECT").is_some(),
        follows_links: false,
    };
    let mut is_sandboxed = false;
    let mut syntax = Syntax::Basic;
    let mut text: Option<Vec<u8>> = None;
    // Where each part of the script begins, and the name of its file.
    let mut parts: Vec<(usize, Option<String>)> = Vec::new();
    let mut add = |more: Vec<u8>, name: Option<String>| {
        let text = match &mut text {
            Some(text) => {
                text.push(b'\n');
                text
            }
            None => text.insert(Vec::new()),
        };
        parts.push((text.len(), name));
        text.extend(more);
    };
    for (letter, value) in found.options {
        let value = value.unwrap_or_default();
        match letter {
            'n' => config.is_quiet = true,
            'r' | 'E' => syntax = Syntax::Extended,
            's' => config.is_separate = true,
            'i' => {
                config.is_separate = true;
                config.in_place = Some(value);
            }
            'z' => config.end = 0,
            'u' => config.is_unbuffered = true,
            'p' => config.is_posix = true,
            'L' => config.follows_links = true,
            'S' => is_sandboxed = true,
            'l' => {
                let number = String::from_utf8_lossy(&value).parse();
                config.width = number.map_err(|_| usage("invalid line length"))?;
            }
            'e' => {
                add(value, None);
            }
            'f' => {
                let mut script = Vec::new();
                let result = match value.as_slice() {
                    b"-" => io::stdin().read_to_end(&mut script),
                    _ => {
                        File::open(path(&value)).and_then(|mut file| file.read_to_end(&mut script))
                    }
                };
                let name = String::from_utf8_lossy(&value).into_owned();
                if let Err(err) = result {
                    eprintln!("sed: couldn't open file {name}: {}", describe(&err));
                    return Ok(ExitCode::from(4));
                }
                if script.last() == Some(&b'\n') {
                    script.pop();
                }
                add(script, Some(name));
            }
            'h' => {
                print!("{HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            'v' => {
                println!(
                    "sed (ristux) {}, compatible with GNU sed 4.9",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(ExitCode::SUCCESS);
            }
            _ => {}
        }
    }
    let mut files = found.rest;
    let text = match text {
        Some(text) => text,
        None if files.is_empty() => return Err(usage("no script given")),
        None => files.remove(0),
    };
    let script = match script::parse(&text, syntax, is_sandboxed) {
        Ok(script) => script,
        Err((None, err)) => {
            eprintln!("sed: {err}");
            let is_late = err.starts_with("character class") || err.starts_with("can't find");
            return Ok(ExitCode::from(if is_late { 4 } else { 1 }));
        }
        Err((Some(at), err)) => {
            let part = parts.iter().rposition(|(start, _)| *start <= at);
            let (start, name) = match part {
                Some(part) => parts[part].clone(),
                None => (0, None),
            };
            let at = at.min(text.len());
            let place = match name {
                Some(name) => {
                    let lines = text[start..at].iter().filter(|byte| **byte == b'\n');
                    format!("file {name} line {}", lines.count() + 1)
                }
                None => {
                    let number = parts[..part.unwrap_or(0)]
                        .iter()
                        .filter(|(_, name)| name.is_none())
                        .count();
                    format!("-e expression #{}, char {}", number + 1, at - start)
                }
            };
            return Err(format!("{place}: {err}"));
        }
    };
    if files.is_empty() && config.in_place.is_some() {
        eprintln!("sed: no input files");
        return Ok(ExitCode::from(4));
    }
    config.is_quiet |= script.is_quiet;
    let mut outputs = Vec::new();
    for name in &script.files {
        outputs.push(match name.as_slice() {
            b"/dev/stdout" if config.in_place.is_none() => None,
            b"/dev/stdout" => Some(Output::new(io::stdout())),
            b"/dev/stderr" => Some(Output::new(io::stderr())),
            _ => match File::create(path(name)) {
                Ok(file) => Some(Output::new(file)),
                Err(err) => {
                    let name = String::from_utf8_lossy(name);
                    eprintln!("sed: couldn't open file {name}: {}", describe(&err));
                    return Ok(ExitCode::from(4));
                }
            },
        });
    }
    if files.is_empty() {
        files.push(b"-".to_vec());
    }
    let mut sed = Sed {
        ranges: vec![Range::Before; script.commands.len()],
        input: Input {
            files: files.into_iter(),
            current: None,
            name: b"-".to_vec(),
            ahead: None,
            end: config.end,
            status: 0,
            is_unbuffered: config.is_unbuffered,
            follows_links: config.follows_links,
        },
        output: Output::new(io::stdout()),
        files: outputs,
        readers: HashMap::new(),
        line: Vec::new(),
        has_end: true,
        hold: Vec::new(),
        number: 0,
        is_replaced: false,
        later: Vec::new(),
        last_regex: None,
        script: Rc::new(script),
        config,
    };
    let in_place = sed.config.in_place.clone();
    let mut status = None;
    if sed.config.is_separate {
        while status.is_none() && sed.input.open_next() {
            // Line numbers begin again, and so do ranges.
            sed.number = 0;
            sed.ranges.fill(Range::Before);
            status = match &in_place {
                Some(_) if sed.input.name == b"-" => {
                    eprintln!("sed: can't read -: No such file or directory");
                    sed.input.status = sed.input.status.max(2);
                    None
                }
                Some(suffix) => sed.run_in_place(suffix)?,
                _ => sed.run_lines()?,
            };
        }
    } else {
        status = sed.run_lines()?;
    }
    let flushed = sed.output.writer.flush();
    flushed.map_err(|err| failed(&err))?;
    for output in sed.files.iter_mut().flatten() {
        output.writer.flush().map_err(|err| failed(&err))?;
    }
    if regex::gave_up() {
        eprintln!("sed: a search took too long, and lines may be wrong");
        return Ok(ExitCode::from(4));
    }
    Ok(match status {
        Some(status) if status != 0 => ExitCode::from(status),
        _ => ExitCode::from(sed.input.status),
    })
}

fn main() -> ExitCode {
    end_with_reader();
    regex::use_locale();
    run().unwrap_or_else(|err| {
        eprintln!("sed: {err}");
        ExitCode::FAILURE
    })
}
