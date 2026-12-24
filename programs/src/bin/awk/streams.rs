//! Files and commands that a program reads from and writes to.

use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{self, BufWriter, Read, Write},
    os::unix::{ffi::OsStrExt, process::ExitStatusExt},
    process::{Child, Command, ExitStatus, Stdio},
    rc::Rc,
};

use memchr::memchr;
use ristux_programs::{path, regex::Regex};

/// What records end with.
pub enum Separator {
    Byte(u8),
    /// One or more empty lines.
    Paragraph,
    Pattern(Rc<Regex>),
}

/// Reads one record after the other.
pub struct Reader {
    input: Box<dyn Read>,
    child: Option<Child>,
    buffer: Vec<u8>,
    start: usize,
    is_at_end: bool,
}

fn shell(command: &[u8]) -> Command {
    let mut shell = Command::new("sh");
    shell.arg("-c").arg(OsStr::from_bytes(command));
    shell
}

/// The number that `system` and `close` give.
pub fn status_number(status: ExitStatus) -> f64 {
    match (status.code(), status.signal()) {
        (Some(code), _) => f64::from(code),
        (_, Some(signal)) => 256.0 + f64::from(signal),
        _ => -1.0,
    }
}

pub fn system(command: &[u8]) -> io::Result<f64> {
    shell(command).status().map(status_number)
}

impl Reader {
    fn new(input: impl Read + 'static, child: Option<Child>) -> Self {
        Self {
            input: Box::new(input),
            child,
            buffer: Vec::new(),
            start: 0,
            is_at_end: false,
        }
    }

    pub fn open(name: &[u8]) -> io::Result<Self> {
        if matches!(name, b"-" | b"/dev/stdin") {
            return Ok(Self::new(io::stdin(), None));
        }
        let file = File::open(path(name))?;
        if file.metadata()?.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::EISDIR));
        }
        Ok(Self::new(file, None))
    }

    pub fn run(command: &[u8]) -> io::Result<Self> {
        let mut child = shell(command).stdout(Stdio::piped()).spawn()?;
        let output = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
        Ok(Self::new(output, Some(child)))
    }

    pub fn close(self) -> f64 {
        let Self { input, child, .. } = self;
        drop(input);
        let status = child.and_then(|mut child| child.wait().ok());
        status.map_or(0.0, status_number)
    }

    fn fill(&mut self) -> io::Result<()> {
        if self.start > 0 {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
        let before = self.buffer.len();
        self.buffer.resize(before + (1 << 16).max(before), 0);
        let result = loop {
            match self.input.read(&mut self.buffer[before..]) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                result => break result,
            }
        };
        let len = *result.as_ref().unwrap_or(&0);
        self.buffer.truncate(before + len);
        self.is_at_end = len == 0;
        result.map(drop)
    }

    /// The next record, and what ended it.
    pub fn record(&mut self, separator: &Separator) -> io::Result<Option<(Rc<[u8]>, Vec<u8>)>> {
        if matches!(separator, Separator::Paragraph) {
            loop {
                let text = &self.buffer[self.start..];
                let skipped = text.iter().take_while(|byte| **byte == b'\n').count();
                self.start += skipped;
                if self.start < self.buffer.len() || self.is_at_end {
                    break;
                }
                self.fill()?;
            }
        }
        let mut searched = 0;
        loop {
            let text = &self.buffer[self.start..];
            let found = match separator {
                Separator::Byte(byte) => {
                    let at = memchr(*byte, &text[searched..]).map(|at| searched + at);
                    searched = text.len();
                    at.map(|at| (at, at + 1))
                }
                Separator::Paragraph => {
                    let end = text.windows(2).position(|pair| pair == b"\n\n");
                    end.map(|at| {
                        let more = text[at..].iter().take_while(|byte| **byte == b'\n').count();
                        (at, at + more)
                    })
                }
                Separator::Pattern(regex) => {
                    regex.find_at(text, 0).filter(|(start, end)| end > start)
                }
            };
            // With more input, the end could be longer.
            let is_open =
                |end: usize| end == text.len() && !matches!(separator, Separator::Byte(_));
            if let Some((start, end)) = found.filter(|(_, end)| self.is_at_end || !is_open(*end)) {
                let record = (text[..start].into(), text[start..end].to_vec());
                self.start += end;
                return Ok(Some(record));
            }
            if self.is_at_end {
                if text.is_empty() {
                    return Ok(None);
                }
                let has_end = matches!(separator, Separator::Paragraph) && text.ends_with(b"\n");
                let end = text.len() - usize::from(has_end);
                let record = (text[..end].into(), text[end..].to_vec());
                self.start = self.buffer.len();
                return Ok(Some(record));
            }
            self.fill()?;
        }
    }
}

pub struct Writer {
    output: BufWriter<Box<dyn Write>>,
    child: Option<Child>,
    /// Whether everything should be seen at once.
    is_direct: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Target {
    File,
    Append,
    Command,
}

impl Writer {
    pub fn standard() -> Self {
        Self {
            output: BufWriter::with_capacity(1 << 16, Box::new(io::stdout())),
            child: None,
            is_direct: false,
        }
    }

    pub fn open(name: &[u8], target: &Target) -> io::Result<Self> {
        let mut child = None;
        let mut is_direct = false;
        let output: Box<dyn Write> = match target {
            Target::Command => {
                let mut process = shell(name).stdin(Stdio::piped()).spawn()?;
                let input = process.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
                child = Some(process);
                Box::new(input)
            }
            _ if name == b"/dev/stderr" => {
                is_direct = true;
                Box::new(io::stderr())
            }
            Target::File => Box::new(File::create(path(name))?),
            Target::Append => Box::new(
                OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(path(name))?,
            ),
        };
        Ok(Self {
            output: BufWriter::new(output),
            child,
            is_direct,
        })
    }

    pub fn write(&mut self, text: &[u8]) -> io::Result<()> {
        self.output.write_all(text)
    }

    /// Has to be called after each `print`.
    pub fn end_print(&mut self) -> io::Result<()> {
        if self.is_direct {
            self.output.flush()
        } else {
            Ok(())
        }
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }

    pub fn close(mut self) -> f64 {
        let result = self.output.flush();
        // The command ends only when its input does.
        drop(self.output);
        let status = self.child.and_then(|mut child| child.wait().ok());
        match (result, status) {
            (_, Some(status)) => status_number(status),
            (Ok(()), None) => 0.0,
            (Err(_), None) => -1.0,
        }
    }
}
