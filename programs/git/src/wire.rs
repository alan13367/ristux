//! Talking to other repositories, on this computer or on another one.
//!
//! Both sides send packets: four digits with the length, and then the content. Newer servers wait
//! for commands (version 2), older ones begin with the list of all references.

use std::{
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    net::TcpStream,
    process::{Child, Command, Stdio},
};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
};

use crate::{
    bundle::{Unpacked, is_bundle},
    settings::Settings,
    stop::{Result, Stop, fatal},
    web::Web,
};

/// The largest content of a packet.
pub const LARGEST: usize = 65516;

#[derive(Debug, PartialEq)]
pub enum Packet {
    Data(Vec<u8>),
    /// The end of a message.
    Flush,
    /// Between the parts of a message.
    Between,
    /// The end of an answer, for servers that do not keep the connection.
    End,
}

impl Packet {
    /// Reads a packet. There is none when the other side is gone.
    pub fn read(input: &mut dyn BufRead) -> io::Result<Option<Self>> {
        let mut digits = [0; 4];
        if input.fill_buf()?.is_empty() {
            return Ok(None);
        }
        input.read_exact(&mut digits)?;
        let len = std::str::from_utf8(&digits).ok();
        let len = len.and_then(|digits| usize::from_str_radix(digits, 16).ok());
        Ok(Some(match len {
            Some(0) => Self::Flush,
            Some(1) => Self::Between,
            Some(2) => Self::End,
            Some(len @ 4..) => {
                let mut data = vec![0; len - 4];
                input.read_exact(&mut data)?;
                Self::Data(data)
            }
            _ => {
                let start = digits.as_bstr();
                let message = format!("protocol error: bad line length character: {start}");
                return Err(io::Error::new(io::ErrorKind::InvalidData, message));
            }
        }))
    }
}

pub fn put(output: &mut dyn Write, data: &[u8]) -> io::Result<()> {
    write!(output, "{:04x}", data.len() + 4)?;
    output.write_all(data)
}

/// Whether what is said about progress makes sense: only for people who watch.
pub fn is_watched() -> bool {
    io::stderr().is_terminal()
}

/// Shows what the other side says, line by line.
#[derive(Default)]
pub struct Said {
    line: Vec<u8>,
}

impl Said {
    pub fn show(&mut self, data: &[u8]) {
        for byte in data {
            if matches!(byte, b'\n' | b'\r') {
                self.end(*byte);
            } else {
                self.line.push(*byte);
            }
        }
    }

    fn end(&mut self, end: u8) {
        // Something longer can be there from before.
        let clear = match (self.line.is_empty(), is_watched()) {
            (true, _) => "",
            (_, true) => "\x1b[K",
            (_, false) => "        ",
        };
        let mut text = b"remote: ".to_vec();
        text.append(&mut self.line);
        text.extend_from_slice(clear.as_bytes());
        text.push(end);
        // Nobody may be there to read it.
        let _ = io::stderr().write_all(&text);
    }
}

impl Drop for Said {
    fn drop(&mut self) {
        if !self.line.is_empty() {
            self.end(b'\n');
        }
    }
}

/// Takes the content out of packets that also carry messages.
pub struct Content<'a> {
    input: &'a mut dyn BufRead,
    data: Vec<u8>,
    at: usize,
    said: Said,
    is_over: bool,
}

impl<'a> Content<'a> {
    pub fn new(input: &'a mut dyn BufRead) -> Self {
        Self {
            input,
            data: Vec::new(),
            at: 0,
            said: Said::default(),
            is_over: false,
        }
    }
}

impl Read for Content<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let found = self.fill_buf()?;
        let len = found.len().min(buffer.len());
        buffer[..len].copy_from_slice(&found[..len]);
        self.consume(len);
        Ok(len)
    }
}

impl BufRead for Content<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.at == self.data.len() && !self.is_over {
            match Packet::read(self.input)? {
                Some(Packet::Data(data)) => match data.first() {
                    Some(1) => (self.data, self.at) = (data, 1),
                    Some(2) => self.said.show(&data[1..]),
                    Some(3) => {
                        let why = data[1..].trim().as_bstr();
                        return Err(io::Error::other(format!("remote error: {why}")));
                    }
                    _ => {}
                },
                Some(_) => self.is_over = true,
                None => return Err(io::ErrorKind::UnexpectedEof.into()),
            }
        }
        Ok(&self.data[self.at..])
    }

    fn consume(&mut self, count: usize) {
        self.at += count;
    }
}

/// What a repository is asked for.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Service {
    /// Giving objects away.
    Upload,
    /// Taking objects in.
    Receive,
}

impl Service {
    pub fn name(self) -> &'static str {
        match self {
            Self::Upload => "upload-pack",
            Self::Receive => "receive-pack",
        }
    }
}

/// Where a repository is.
#[derive(Debug, PartialEq)]
pub enum Place {
    Web,
    Shell {
        host: String,
        port: Option<String>,
        path: String,
    },
    /// The protocol of Git alone, without any security.
    Bare {
        host: String,
        path: String,
    },
    Here(String),
}

impl Place {
    pub fn of(address: &str) -> Self {
        let (scheme, rest) = address.split_once("://").unwrap_or(("", address));
        let parts = |rest: &str| {
            let at = rest.find('/').unwrap_or(rest.len());
            (rest[..at].to_owned(), rest[at..].to_owned())
        };
        match scheme {
            "http" | "https" => Self::Web,
            "ssh" | "git+ssh" | "ssh+git" => {
                let (place, path) = parts(rest);
                let start = place.rfind('@').map_or(0, |at| at + 1);
                let port = match place[start..].rsplit_once(':') {
                    Some((_, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => {
                        Some(port.to_owned())
                    }
                    _ => None,
                };
                let len = place.len() - port.as_ref().map_or(0, |port| port.len() + 1);
                // `/~user` is the home of someone there.
                let path = match path.strip_prefix("/~") {
                    Some(rest) => format!("~{rest}"),
                    None => path,
                };
                Self::Shell {
                    host: place[..len].replace(['[', ']'], ""),
                    port: port.filter(|port| !port.is_empty()),
                    path,
                }
            }
            "git" => {
                let (host, path) = parts(rest);
                Self::Bare { host, path }
            }
            "file" => Self::Here(rest.to_owned()),
            _ => match address.split_once(':') {
                // `host:path`, but not a file with a colon in its name.
                Some((host, path))
                    if !host.is_empty()
                        && !host.contains('/')
                        && !std::path::Path::new(address).exists() =>
                {
                    Self::Shell {
                        host: host.to_owned(),
                        port: None,
                        path: path.to_owned(),
                    }
                }
                _ => Self::Here(address.to_owned()),
            },
        }
    }
}

/// A reference of another repository.
#[derive(Debug, Clone, PartialEq)]
pub struct Far {
    pub name: String,
    pub id: ObjectId,
    /// What a tag leads to.
    pub peeled: Option<ObjectId>,
    /// The reference that this one leads to.
    pub leads_to: Option<String>,
}

struct Program {
    child: Option<Child>,
    input: BufReader<Box<dyn Read>>,
    output: Option<Box<dyn Write>>,
}

impl Drop for Program {
    fn drop(&mut self) {
        // The other side stops when nothing comes any more.
        self.output = None;
        if let Some(child) = &mut self.child {
            let _ = child.wait();
        }
    }
}

enum Line {
    Program(Program),
    Web(Box<Web>),
}

/// A connection to a repository.
pub struct Wire {
    line: Line,
    /// What a bundle holds, for as long as something is read from it.
    _unpacked: Option<Unpacked>,
    _steady: Steady,
    service: Service,
    pub version: u8,
    /// What the server can do, as in `side-band-64k` or `fetch=shallow`.
    pub abilities: Vec<String>,
    /// All references, from servers that begin with them.
    pub refs: Vec<Far>,
}

fn unreachable<T>() -> Result<T> {
    fatal(
        "Could not read from remote repository.\n\nPlease make sure you have the correct access \
         rights\nand the repository exists.",
    )
}

/// Puts a word in quotes for a shell.
pub fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''").replace('!', "'\\!'"))
}

/// The variables that belong to one repository, and must not reach another one.
pub const OWN_VARIABLES: [&str; 14] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_PREFIX",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_NAMESPACE",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_REPLACE_REF_BASE",
];

/// While this is there, writing to a program that has ended is an error and not the end.
pub struct Steady(libc::sighandler_t);

impl Steady {
    pub fn new() -> Self {
        // SAFETY: To ignore a signal needs no handler. Programs that are started get the usual
        // way back.
        Self(unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) })
    }
}

impl Drop for Steady {
    fn drop(&mut self) {
        // SAFETY: This is what was there before.
        unsafe { libc::signal(libc::SIGPIPE, self.0) };
    }
}

/// This program itself, to run another one of its commands.
pub fn own_command() -> Command {
    Command::new(std::env::current_exe().unwrap_or_else(|_| "git".into()))
}

/// Refuses a way to other repositories that the settings do not allow. Files of this computer are
/// only for addresses that the user gave, and not for those that came with a repository.
pub fn check_protocol(name: &str, settings: &Settings) -> Result {
    let is_from_user = std::env::var("GIT_PROTOCOL_FROM_USER").as_deref() != Ok("0");
    let is_allowed = match std::env::var("GIT_ALLOW_PROTOCOL") {
        Ok(list) => list.split(':').any(|one| one == name),
        Err(_) => {
            let own = settings.get(&format!("protocol.{name}.allow"));
            let way = own.or_else(|| settings.get("protocol.allow"));
            let usual = if name == "file" { "user" } else { "always" };
            match way.as_deref().unwrap_or(usual) {
                "always" => true,
                "user" => is_from_user,
                _ => false,
            }
        }
    };
    match is_allowed {
        true => Ok(()),
        false => fatal(format!("transport '{name}' not allowed")),
    }
}

impl Wire {
    /// Connects to a repository. `program` is what to run there, if it is not the usual one.
    pub fn open(
        address: &str,
        service: Service,
        settings: &Settings,
        program: Option<&str>,
    ) -> Result<Self> {
        let steady = Steady::new();
        let wants_newest = service == Service::Upload
            && settings
                .get("protocol.version")
                .is_none_or(|version| version == "2");
        let name = service.name();
        let run = |mut command: Command| -> Result<Line> {
            command.stdin(Stdio::piped()).stdout(Stdio::piped());
            if wants_newest {
                command.env("GIT_PROTOCOL", "version=2");
            } else {
                command.env_remove("GIT_PROTOCOL");
            }
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(err) => {
                    let program = command.get_program().to_string_lossy();
                    eprintln!(
                        "error: cannot run {program}: {}",
                        ristux_programs::describe(&err)
                    );
                    return fatal("unable to fork");
                }
            };
            let (Some(input), Some(output)) = (child.stdout.take(), child.stdin.take()) else {
                return fatal("unable to fork");
            };
            Ok(Line::Program(Program {
                child: Some(child),
                input: BufReader::with_capacity(1 << 16, Box::new(input)),
                output: Some(Box::new(output)),
            }))
        };
        let mut unpacked = None;
        let line = match Place::of(address) {
            Place::Web => Line::Web(Box::new(Web::new(address, settings.clone())?)),
            Place::Here(path) if is_bundle(path.as_ref()) => {
                let found = unpacked.insert(Unpacked::new(&path)?);
                let mut command = own_command();
                command.arg(name).arg(&found.place);
                for name in OWN_VARIABLES {
                    command.env_remove(name);
                }
                run(command)?
            }
            Place::Here(path) => {
                check_protocol("file", settings)?;
                let mut command = match program {
                    Some(program) => {
                        let mut command = Command::new("sh");
                        command.args(["-c", &format!("{program} {}", quoted(&path))]);
                        command
                    }
                    None => {
                        let mut command = own_command();
                        command.args([name, &path]);
                        command
                    }
                };
                for name in OWN_VARIABLES {
                    command.env_remove(name);
                }
                run(command)?
            }
            Place::Shell { host, port, path } => {
                if host.starts_with('-') {
                    return fatal(format!("strange hostname '{host}' blocked"));
                }
                if path.starts_with('-') {
                    return fatal(format!("strange pathname '{path}' blocked"));
                }
                let env = |name: &str| std::env::var(name).ok().filter(|text| !text.is_empty());
                let shell = env("GIT_SSH_COMMAND").or_else(|| settings.get("core.sshCommand"));
                let mut words = vec!["-o".to_owned(), "SendEnv=GIT_PROTOCOL".into()];
                if let Some(port) = port {
                    words.extend(["-p".into(), port]);
                }
                let program = program.map_or(format!("git-{name}"), str::to_owned);
                words.extend([host, format!("{program} {}", quoted(&path))]);
                let command = match shell {
                    Some(shell) => {
                        let mut command = Command::new("sh");
                        command
                            .args(["-c", &format!("{shell} \"$@\""), &shell])
                            .args(words);
                        command
                    }
                    None => {
                        let mut command = Command::new(env("GIT_SSH").unwrap_or("ssh".into()));
                        command.args(words);
                        command
                    }
                };
                run(command)?
            }
            Place::Bare { host, path } => {
                let place = if host.contains(':') {
                    host.clone()
                } else {
                    format!("{host}:9418")
                };
                let mut stream = match TcpStream::connect(&place) {
                    Ok(stream) => stream,
                    Err(err) => {
                        let why = ristux_programs::describe(&err);
                        return fatal(format!("unable to connect to {host}:\n{host}: {why}"));
                    }
                };
                let end = if wants_newest { "\0version=2\0" } else { "" };
                put(
                    &mut stream,
                    format!("git-{name} {path}\0host={host}\0{end}").as_bytes(),
                )?;
                Line::Program(Program {
                    child: None,
                    input: BufReader::new(Box::new(stream.try_clone()?)),
                    output: Some(Box::new(stream)),
                })
            }
        };
        let mut wire = Self {
            line,
            _unpacked: unpacked,
            _steady: steady,
            service,
            version: 0,
            abilities: Vec::new(),
            refs: Vec::new(),
        };
        wire.greet(wants_newest)?;
        Ok(wire)
    }

    /// Reads what the server begins with.
    fn greet(&mut self, wants_newest: bool) -> Result {
        let mut lines = Vec::new();
        {
            let mut answer;
            let input: &mut dyn BufRead = match &mut self.line {
                Line::Program(program) => &mut program.input,
                Line::Web(web) => {
                    let name = self.service.name();
                    let fields: &[(&str, &str)] = match wants_newest {
                        true => &[("Accept", "*/*"), ("Git-Protocol", "version=2")],
                        false => &[("Accept", "*/*")],
                    };
                    answer = web.send(&format!("/info/refs?service=git-{name}"), fields, None)?;
                    // It says which service this is, first.
                    if let Some(Packet::Data(line)) = Packet::read(&mut answer)? {
                        match line.starts_with(b"# service=") {
                            true => drop(Packet::read(&mut answer)?),
                            false => lines.push(line),
                        }
                    }
                    &mut answer
                }
            };
            loop {
                match Packet::read(input)? {
                    Some(Packet::Data(line)) => {
                        if let Some(why) = line.strip_prefix(b"ERR ") {
                            let why = why.trim().as_bstr();
                            return fatal(format!("remote error: {why}"));
                        }
                        lines.push(line);
                    }
                    Some(_) => break,
                    None if lines.is_empty() => return unreachable(),
                    None => break,
                }
            }
        }
        let mut lines = lines
            .iter()
            .map(|line| line.trim_end_with(|end| end == '\n'))
            .peekable();
        if lines.next_if(|line| *line == b"version 2").is_some() {
            self.version = 2;
            self.abilities = lines.map(|line| line.to_str_lossy().into_owned()).collect();
            return Ok(());
        }
        if lines.next_if(|line| *line == b"version 1").is_some() {
            self.version = 1;
        }
        for line in lines {
            let (line, abilities) = line.split_once_str("\0").unwrap_or((line, b""));
            if !abilities.is_empty() {
                let words = abilities.to_str_lossy();
                self.abilities
                    .extend(words.split_ascii_whitespace().map(str::to_owned));
            }
            let Some((id, name)) = line.split_once_str(" ") else {
                continue;
            };
            let (Ok(id), name) = (ObjectId::from_hex(id), name.to_str_lossy().into_owned()) else {
                continue;
            };
            if name == "capabilities^{}" || id.is_null() {
                continue;
            }
            match (name.strip_suffix("^{}"), self.refs.last_mut()) {
                (Some(tag), Some(last)) if last.name == tag => last.peeled = Some(id),
                (Some(_), _) => {}
                _ => self.refs.push(Far {
                    name,
                    id,
                    peeled: None,
                    leads_to: None,
                }),
            }
        }
        for ability in &self.abilities {
            if let Some((from, to)) = ability
                .strip_prefix("symref=")
                .and_then(|pair| pair.split_once(':'))
                && let Some(found) = self.refs.iter_mut().find(|found| found.name == from)
            {
                found.leads_to = Some(to.to_owned());
            }
        }
        Ok(())
    }

    pub fn can(&self, ability: &str) -> bool {
        self.abilities.iter().any(|known| {
            known == ability
                || known
                    .split_once('=')
                    .is_some_and(|(name, _)| name == ability)
        })
    }

    /// Whether a command of version 2 knows a feature.
    pub fn can_with(&self, command: &str, feature: &str) -> bool {
        self.abilities.iter().any(|known| {
            let features = known
                .strip_prefix(command)
                .and_then(|rest| rest.strip_prefix('='));
            features.is_some_and(|features| features.split(' ').any(|one| one == feature))
        })
    }

    /// Sends a message, and gives the answer to read.
    pub fn ask(
        &mut self,
        write: impl FnOnce(&mut dyn Write) -> Result,
    ) -> Result<Box<dyn BufRead + '_>> {
        match &mut self.line {
            Line::Program(program) => {
                if let Some(output) = &mut program.output {
                    let mut output = io::BufWriter::with_capacity(1 << 16, output);
                    write(&mut output)?;
                    if output.flush().is_err() {
                        // Why it is gone comes with the answer.
                        let _ = output.into_parts();
                    }
                }
                Ok(Box::new(&mut program.input))
            }
            Line::Web(web) => {
                let mut content = Vec::new();
                write(&mut content)?;
                let name = self.service.name();
                let kind = format!("application/x-git-{name}-request");
                let accept = format!("application/x-git-{name}-result");
                let mut fields = vec![("Content-Type", kind.as_str()), ("Accept", accept.as_str())];
                if self.version == 2 {
                    fields.push(("Git-Protocol", "version=2"));
                }
                Ok(Box::new(web.send(
                    &format!("/git-{name}"),
                    &fields,
                    Some(&content),
                )?))
            }
        }
    }

    /// Says goodbye, so that the other side does not wait for more.
    pub fn close(mut self) {
        if let Line::Program(program) = &mut self.line
            && let Some(output) = &mut program.output
        {
            // It may be gone already.
            let _ = output.write_all(b"0000");
        }
    }

    pub fn is_web(&self) -> bool {
        matches!(self.line, Line::Web(_))
    }

    /// The references that begin with one of the given names, or all if there are none.
    pub fn list(&mut self, starts: &[String]) -> Result<Vec<Far>> {
        if self.version < 2 {
            return Ok(self.refs.clone());
        }
        let can_be_unborn = self.can_with("ls-refs", "unborn");
        let mut input = self.ask(|output| {
            put(output, b"command=ls-refs\n")?;
            put(output, format!("agent=git/{}", crate::VERSION).as_bytes())?;
            put(output, b"object-format=sha1")?;
            output.write_all(b"0001")?;
            put(output, b"peel\n")?;
            put(output, b"symrefs\n")?;
            if can_be_unborn {
                put(output, b"unborn\n")?;
            }
            for start in starts {
                put(output, format!("ref-prefix {start}\n").as_bytes())?;
            }
            Ok(output.write_all(b"0000")?)
        })?;
        let mut found = Vec::new();
        loop {
            let line = match Packet::read(&mut input)? {
                Some(Packet::Data(line)) => line,
                Some(_) => return Ok(found),
                None => return unreachable(),
            };
            let line = line.trim_end().to_str_lossy().into_owned();
            if let Some(why) = line.strip_prefix("ERR ") {
                return fatal(format!("remote error: {why}"));
            }
            let mut words = line.split(' ');
            let (Some(id), Some(name)) = (words.next(), words.next()) else {
                continue;
            };
            let mut far = Far {
                name: name.to_owned(),
                // A branch without commits has none.
                id: ObjectId::from_hex(id.as_bytes())
                    .unwrap_or(ObjectId::null(gix::hash::Kind::Sha1)),
                peeled: None,
                leads_to: None,
            };
            for word in words {
                if let Some(target) = word.strip_prefix("symref-target:") {
                    far.leads_to = Some(target.to_owned());
                } else if let Some(id) = word.strip_prefix("peeled:") {
                    far.peeled = ObjectId::from_hex(id.as_bytes()).ok();
                }
            }
            found.push(far);
        }
    }
}

/// How an address is shown: without a password, and for fetching also without `.git`.
pub fn shown(address: &str, is_short: bool) -> String {
    let mut text = address.to_owned();
    if let Some((scheme, rest)) = address.split_once("://") {
        let end = rest.find('/').unwrap_or(rest.len());
        if let Some(at) = rest[..end]
            .rfind('@')
            .filter(|_| scheme.starts_with("http"))
        {
            text = format!("{scheme}://{}", &rest[at + 1..]);
        }
    }
    if is_short {
        let plain = text.trim_end_matches('/');
        return plain.strip_suffix(".git").unwrap_or(plain).to_owned();
    }
    text
}

impl From<BString> for Stop {
    fn from(message: BString) -> Self {
        Self::Fatal(message.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_are_read() {
        let mut data = Vec::new();
        put(&mut data, b"hello\n").unwrap();
        data.extend_from_slice(b"00010000");
        let mut input = &data[..];
        let mut next = || Packet::read(&mut input).unwrap();
        assert_eq!(next(), Some(Packet::Data(b"hello\n".to_vec())));
        assert_eq!(next(), Some(Packet::Between));
        assert_eq!(next(), Some(Packet::Flush));
        assert_eq!(next(), None);
        assert!(Packet::read(&mut &b"0003"[..]).is_err());
        assert!(Packet::read(&mut &b"<htm"[..]).is_err());
        assert!(Packet::read(&mut &b"0009a"[..]).is_err());
    }

    #[test]
    fn places_are_read() {
        let shell = |host: &str, port: Option<&str>, path: &str| Place::Shell {
            host: host.into(),
            port: port.map(str::to_owned),
            path: path.into(),
        };
        assert_eq!(Place::of("https://a.b/c"), Place::Web);
        assert_eq!(
            Place::of("git@a.b:c/d.git"),
            shell("git@a.b", None, "c/d.git")
        );
        assert_eq!(
            Place::of("ssh://u@a.b:22/c"),
            shell("u@a.b", Some("22"), "/c")
        );
        assert_eq!(Place::of("ssh://a.b/~u/c"), shell("a.b", None, "~u/c"));
        assert_eq!(Place::of("../o.git"), Place::Here("../o.git".into()));
        assert_eq!(Place::of("./a:b"), Place::Here("./a:b".into()));
        assert_eq!(Place::of("file:///a/b"), Place::Here("/a/b".into()));
    }

    #[test]
    fn addresses_are_shown_without_secrets() {
        assert_eq!(shown("https://u:p@a.b/c.git", false), "https://a.b/c.git");
        assert_eq!(shown("https://u:p@a.b/c.git/", true), "https://a.b/c");
        assert_eq!(shown("git@a.b:c.git", true), "git@a.b:c");
        assert_eq!(shown("../o.git", true), "../o");
    }
}
